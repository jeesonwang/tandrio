//! Exercise real sampler errors with every tracing level enabled. Downstream
//! consumers may log events with Debug, so sanitized DTOs must already be safe.
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use protocol::{ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ProviderScope};
use sampler::{derive_provider_scope, SamplerConfig, SamplerHandle, SamplingEvent};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Clone)]
struct Capture(Arc<Mutex<String>>);
impl Visit for Capture {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        write!(self.0.lock().unwrap(), " {}={value:?}", field.name()).unwrap();
    }
}
impl Subscriber for Capture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        attrs.record(&mut self.clone());
        Id::from_u64(1)
    }
    fn record(&self, _span: &Id, values: &Record<'_>) {
        values.record(&mut self.clone());
    }
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    fn event(&self, event: &Event<'_>) {
        use std::fmt::Write;
        let mut event_fields = Capture(Arc::default());
        event.record(&mut event_fields);
        writeln!(self.0.lock().unwrap(), "{}", event_fields.0.lock().unwrap()).unwrap();
    }
    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

fn global_capture() -> &'static Capture {
    static CAPTURE: OnceLock<Capture> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture = Capture(Arc::default());
        tracing::subscriber::set_global_default(capture.clone()).unwrap();
        capture
    })
}

const SECRETS: [&str; 3] = [
    "trace-key-secret-937",
    "trace-header-secret-928",
    "trace-query-secret-109",
];

fn trace_config(server: &MockServer) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: Some(SECRETS[0].into()),
        model: "test".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![("x-private".into(), SECRETS[1].into())],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![("private".into(), SECRETS[2].into())],
        context_window: 8000,
        context_window_overridden: true,
        max_completion_tokens: 256,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "test",
            &server.uri(),
        )
        .unwrap(),
    }
}

#[tokio::test]
async fn provider_errors_are_safe_with_trace_logging() {
    let capture = global_capture();
    let server = MockServer::start().await;
    let secrets = SECRETS;
    let config = trace_config(&server);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_string(secrets.join(" ")))
        .expect(1)
        .mount(&server)
        .await;
    tracing::trace!(?config, "config diagnostic");
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit(
        "trace-check".into(),
        ConversationRequest::new(
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "test"),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, SamplingEvent::Error { .. }));
    tracing::trace!(?event, "provider error diagnostic");
    let logs = capture.0.lock().unwrap();
    assert!(logs.contains("provider error diagnostic"));
    let failures: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("trace-check") && line.contains("request_failed"))
        .collect();
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("status=401"));
    assert!(failures[0].contains("attempt=1"));
    for secret in secrets {
        assert!(
            !logs.contains(secret),
            "trace logs exposed a request credential"
        );
    }
}

#[tokio::test]
async fn retry_429_logs_safe_reason_without_provider_raw_body() {
    let capture = global_capture();
    let server = MockServer::start().await;
    let api_key = "retry-429-secret-key";
    let sentinel = "RETRY_RAW_BODY_SENTINEL_429";
    let config = SamplerConfig {
        base_url: server.uri(),
        api_key: Some(api_key.into()),
        model: "test".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 8000,
        context_window_overridden: true,
        max_completion_tokens: 256,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "test",
            &server.uri(),
        )
        .unwrap(),
    };

    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after-ms", "10")
                .set_body_string(format!(
                    r#"{{"error":{{"message":"{sentinel} {api_key}"}}}}"#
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
                .set_body_string(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                ),
        )
        .expect(1)
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit(
        "trace-429-retry".into(),
        ConversationRequest::new(
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "test"),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );

    let mut saw_retrying = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event, SamplingEvent::Retrying { .. }) {
            saw_retrying = true;
        }
        if matches!(
            event,
            SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
        ) {
            break;
        }
    }
    assert!(saw_retrying, "expected a Retrying event");

    let logs = capture.0.lock().unwrap();
    let final_events: Vec<_> = logs
        .lines()
        .filter(|l| l.contains("trace-429-retry") && l.contains("request_completed"))
        .collect();
    assert_eq!(final_events.len(), 1);
    for key in [
        "attempt=2",
        "retries=1",
        "response_headers_ms=",
        "first_token_ms=",
        "first_text_ms=",
        "stream_ms=",
        "total_ms=",
    ] {
        assert!(final_events[0].contains(key), "missing {key}");
    }
    assert!(
        logs.contains("scheduling request retry"),
        "expected retry info log entry: {logs}"
    );
    assert!(
        logs.contains("RateLimited") && logs.contains("Rate limited"),
        "expected safe retry reason fields in logs: {logs}"
    );
    assert!(
        !logs.contains(sentinel),
        "retry logs must not contain provider raw body: {logs}"
    );
    assert!(
        !logs.contains(api_key),
        "retry logs must not expose api_key: {logs}"
    );
}

#[tokio::test]
async fn prefix_drift_warns_once_without_rewriting_or_retrying_the_request() {
    let capture = global_capture();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                ),
        )
        .expect(3)
        .mount(&server)
        .await;
    let config = trace_config(&server);
    let scope = config.provider_scope.clone();
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    let guard = protocol::PrefixEpochGuard::default();
    let prompts = ["private-prefix-A", "private-prefix-B", "private-prefix-B"];
    for (i, prompt) in prompts.iter().enumerate() {
        let req = ConversationRequest::new(
            scope.clone(),
            vec![
                ConversationItem::system(*prompt),
                ConversationItem::user("hello"),
            ],
            vec![],
        );
        let estimate = sampler::estimate_request_token_budget(&req);
        let payload = protocol::RequestPayload::from(req)
            .with_prefix_guard(&guard, 0)
            .with_trace_context(protocol::RequestTraceContext {
                session_id: "session-probe".into(),
                turn_id: Some("turn-probe".into()),
                request_kind: "main",
                ..Default::default()
            });
        handle.submit_with_token_estimate(format!("prefix-check-{i}"), payload, estimate);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await.unwrap() {
                    SamplingEvent::Completed { .. } => break,
                    SamplingEvent::Error { error, .. } => panic!("sampling failed: {error:?}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
    }
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), prompts.len());
    for (request, prompt) in sent.iter().zip(prompts) {
        let body: serde_json::Value = request.body_json().unwrap();
        assert_eq!(body["messages"][0]["content"], prompt);
    }
    let logs = capture.0.lock().unwrap();
    assert_eq!(logs.matches("prefix_drift").count(), 1);
    let drift = logs.lines().find(|l| l.contains("prefix_drift")).unwrap();
    for key in [
        "prefix-check-1",
        "session-probe",
        "turn-probe",
        "previous_bytes=",
        "current_bytes=",
    ] {
        assert!(drift.contains(key), "missing {key}");
    }
    assert!(logs.contains(r#""system""#));
    assert!(!logs.contains("private-prefix-"));
}

#[tokio::test]
async fn history_prefix_retries_compare_to_the_previous_completed_main() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let capture = global_capture();
    let server = MockServer::start().await;
    let sequence = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if sequence.fetch_add(1, Ordering::SeqCst) == 1 {
                ": keepalive\n\n"
            } else {
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body)
        })
        .expect(4)
        .mount(&server)
        .await;
    let config = trace_config(&server);
    let scope = config.provider_scope.clone();
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    let guard = protocol::PrefixEpochGuard::default();
    for (index, text) in [
        "private-history-A",
        "private-history-B",
        "private-history-B",
    ]
    .iter()
    .enumerate()
    {
        let req = ConversationRequest::new(
            scope.clone(),
            vec![
                ConversationItem::system("stable"),
                ConversationItem::user(*text),
            ],
            vec![],
        );
        let estimate = sampler::estimate_request_token_budget(&req);
        let completed_attempt = Arc::new(std::sync::atomic::AtomicU32::default());
        let payload = protocol::RequestPayload::from(req)
            .with_prefix_guard(&guard, 0)
            .with_trace_context(protocol::RequestTraceContext {
                successful_attempt: Some(completed_attempt.clone()),
                request_kind: "main",
                ..Default::default()
            });
        handle.submit_with_token_estimate(format!("history-retry-{index}"), payload, estimate);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match rx.recv().await.unwrap() {
                    SamplingEvent::Completed { .. } => break,
                    SamplingEvent::Error { error, .. } => panic!("{error:?}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            completed_attempt.load(Ordering::Acquire),
            if index == 1 { 2 } else { 1 }
        );
    }
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent[1].body, sent[2].body);
    let logs = capture.0.lock().unwrap();
    let rows: Vec<_> = logs
        .lines()
        .filter(|l| l.contains("history_prefix") && l.contains("history-retry-"))
        .collect();
    assert_eq!(rows.len(), 3);
    for (i, line) in rows[..2].iter().enumerate() {
        assert!(line.contains("history-retry-1") && line.contains("matched_items=0"));
        assert!(line.contains(&format!("attempt={}", i + 1)));
    }
    assert!(rows[2].contains("history-retry-2") && rows[2].contains("matched_items=1"));
    assert!(!logs.contains("private-history-"));
}

#[tokio::test]
async fn one_shot_failure_and_cancel_keep_separate_identifiers() {
    let capture = global_capture();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_string("private-service-body"))
        .expect(1)
        .mount(&server)
        .await;
    let config = trace_config(&server);
    let mut req = ConversationRequest::new(
        config.provider_scope.clone(),
        vec![ConversationItem::user("private-question")],
        vec![],
    );
    req.model = "actual-wire-model".into();
    for (session, cancelled) in [("one-shot-failed", false), ("one-shot-cancelled", true)] {
        let cancel = tokio_util::sync::CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let result = sampler::with_request_trace(
            protocol::RequestTraceContext {
                session_id: session.into(),
                request_kind: "session_title",
                ..Default::default()
            },
            sampler::complete_once(
                sampler::shared_sampling_client(),
                &config,
                &req,
                256,
                Duration::from_secs(5),
                &cancel,
            ),
        )
        .await;
        assert!(result.is_err());
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests[0].body_json::<serde_json::Value>().unwrap()["model"],
        "actual-wire-model"
    );
    let logs = capture.0.lock().unwrap();
    let mut ids = std::collections::HashSet::new();
    for (session, outcome) in [
        ("one-shot-failed", "request_failed"),
        ("one-shot-cancelled", "request_cancelled"),
    ] {
        let records: Vec<_> = logs.lines().filter(|l| l.contains(session)).collect();
        assert_eq!(records.len(), 2);
        assert!(records[1].contains(outcome));
        let id = records[0]
            .split_whitespace()
            .find(|s| s.starts_with("request_id="))
            .unwrap();
        assert!(ids.insert(id) && records[1].contains(id));
        for record in records {
            assert!(record.contains("session_title") && record.contains("actual-wire-model"));
            assert!(
                !record.contains("private-service-body") && !record.contains("private-question")
            );
        }
    }
}

#[tokio::test]
async fn truncated_stream_after_output_is_reported_once_without_retry() {
    verify_interruption(
        ApiBackend::ChatCompletions,
        "truncated-log-test",
        "data: {\"choices\":[{\"delta\":{\"content\":\"PRIVATE-TRUNCATED-OUTPUT\"}}]}\n\n",
    )
    .await;
    // A server-side tool counts as output for retries even without a visible delta.
    verify_interruption(
        ApiBackend::Responses,
        "truncated-tool-test",
        "event: response.web_search_call.completed\ndata: {}\n\n",
    )
    .await;
}

async fn verify_interruption(backend: ApiBackend, id: &str, event: &str) {
    let capture = global_capture();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(event))
        .expect(1)
        .mount(&server)
        .await;
    let mut config = trace_config(&server);
    config.api_backend = backend;
    config.provider_scope = derive_provider_scope(backend, None, "test", &server.uri()).unwrap();
    let request = ConversationRequest::new(
        config.provider_scope.clone(),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit(id.into(), request);
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Error { .. } => break,
            SamplingEvent::Completed { .. } | SamplingEvent::Retrying { .. } => {
                panic!("unexpected retry or completion")
            }
            _ => {}
        }
    }
    let logs = capture.0.lock().unwrap();
    let records: Vec<_> = logs.lines().filter(|l| l.contains(id)).collect();
    let interruptions: Vec<_> = records
        .iter()
        .filter(|l| l.contains("stream_interrupted"))
        .collect();
    assert_eq!(interruptions.len(), 1);
    assert!(interruptions[0].contains("will_retry=false"));
    assert!(interruptions[0].contains("had_output=true"));
    assert_eq!(
        records
            .iter()
            .filter(|l| l.contains("request_failed"))
            .count(),
        1
    );
    assert!(!logs.contains("PRIVATE-TRUNCATED-OUTPUT"));
}

#[tokio::test]
async fn messages_cache_fallback_preserves_the_logical_request() {
    let capture = global_capture();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string("UNKNOWN CACHE_CONTROL PRIVATE-FALLBACK-MESSAGE"),
        )
        .expect(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("event: message_stop\ndata: {}\n\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut config = trace_config(&server);
    config.api_backend = ApiBackend::Messages;
    config.auth_scheme = AuthScheme::XApiKey;
    config.provider_scope =
        derive_provider_scope(ApiBackend::Messages, None, "test", &server.uri()).unwrap();
    let request = ConversationRequest::new(
        config.provider_scope.clone(),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit("fallback-log-test".into(), request);
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Completed { .. } => break,
            SamplingEvent::Error { .. } | SamplingEvent::Retrying { .. } => {
                panic!("unexpected retry or failure")
            }
            _ => {}
        }
    }
    let logs = capture.0.lock().unwrap();
    let records: Vec<_> = logs
        .lines()
        .filter(|l| l.contains("fallback-log-test"))
        .collect();
    assert!(records.iter().any(|l| l.contains("provider_fallback")
        && l.contains("attempt=1")
        && l.contains("status=400")));
    assert!(records.iter().any(|l| l.contains("request_completed")
        && l.contains("attempt=2")
        && l.contains("status=200")));
    assert!(!logs.contains("PRIVATE-FALLBACK-MESSAGE"));
}

#[tokio::test]
async fn http_context_overflow_is_classified_like_the_compaction_trigger() {
    let capture = global_capture();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error":{"code":"context_length_exceeded","message":"PRIVATE-OVERFLOW-DETAIL"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mut config = trace_config(&server);
    config.headers.push(("X-Version".into(), "7".into()));
    let request = ConversationRequest::new(
        config.provider_scope.clone(),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    let id = uuid::Uuid::now_v7().to_string();
    handle.submit(id.clone(), request);
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event, SamplingEvent::Error { error, .. } if error.is_context_overflow_hint())
    );
    let logs = capture.0.lock().unwrap();
    assert!(logs.lines().any(|line| line.contains(&id)
        && line.contains("request_failed")
        && line.contains("context_overflow")));
    assert!(!logs.contains("PRIVATE-OVERFLOW-DETAIL"));
}
