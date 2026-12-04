//! Exercise real sampler errors with every tracing level enabled. Downstream
//! consumers may log events with Debug, so sanitized DTOs must already be safe.
use std::sync::{Arc, Mutex};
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
    fn record_debug(&mut self, _field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        writeln!(self.0.lock().unwrap(), "{value:?}").unwrap();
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
        event.record(&mut self.clone());
    }
    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

#[tokio::test]
async fn provider_errors_are_safe_with_trace_logging() {
    let capture = Capture(Arc::default());
    tracing::subscriber::set_global_default(capture.clone()).unwrap();
    let server = MockServer::start().await;
    let secrets = [
        "trace-key-secret-937",
        "trace-header-secret-928",
        "trace-query-secret-109",
    ];
    let config = SamplerConfig {
        base_url: server.uri(),
        api_key: Some(secrets[0].into()),
        model: "test".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![("x-private".into(), secrets[1].into())],
        header_values: Default::default(),
        query_params: vec![("private".into(), secrets[2].into())],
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
    for secret in secrets {
        assert!(
            !logs.contains(secret),
            "trace logs exposed a request credential"
        );
    }
}
