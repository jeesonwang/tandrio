use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use protocol::{
    ApiBackend, AuthScheme, ContentBudget, ConversationItem, ConversationRequest, ProviderScope,
    RequestBuilder, Temperature,
};
use sampler::{
    complete_once, derive_provider_scope, shared_sampling_client, OneShotSampler,
    OneShotSamplingError, SamplerConfig, SamplingAccess, SamplingAccessError, SamplingAuthority,
    SamplingEndpointIdentity, SamplingError, SamplingOwner, SamplingPermit,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn start_mock_server() -> MockServer {
    // Use fresh addresses so the shared HTTP client cannot reuse connections
    // from another test's Tokio runtime when Wiremock recycles a server.
    MockServer::builder().start().await
}

struct Source {
    authority: SamplingAuthority,
    state: Mutex<Option<(u64, SamplerConfig)>>,
}

impl Source {
    fn new(config: SamplerConfig) -> Arc<Self> {
        Arc::new(Self {
            authority: SamplingAuthority::new(),
            state: Mutex::new(Some((1, config))),
        })
    }

    fn revoke(&self) {
        *self.state.lock().unwrap() = None;
    }
}

impl SamplingAccess for Source {
    fn owner(&self) -> SamplingOwner {
        self.authority.owner()
    }

    fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
        let state = self.state.lock().unwrap();
        let (generation, config) = state.as_ref().ok_or(SamplingAccessError::AuthRequired)?;
        if &config.provider_scope != scope {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        self.authority.issue(*generation, config.clone())
    }

    fn is_current(&self, permit: &SamplingPermit) -> bool {
        self.state
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(generation, config)| {
                *generation == permit.auth_generation() && &config.provider_scope == permit.scope()
            })
    }
}

fn config_for(server: &MockServer, backend: ApiBackend, auth: AuthScheme) -> SamplerConfig {
    let api_key = match auth {
        AuthScheme::None => None,
        AuthScheme::Bearer | AuthScheme::XApiKey => Some("isolated-secret-key".into()),
    };
    SamplerConfig {
        base_url: server.uri(),
        api_key,
        model: "small-model".into(),
        api_backend: backend,
        auth_scheme: auth,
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
        include_stream_options: false,
        accepts_images: false,
        generation: 0,
        provider_scope: derive_provider_scope(
            backend,
            Some("test-provider"),
            "small-model",
            &server.uri(),
        )
        .unwrap(),
    }
}

fn request_for(
    scope: ProviderScope,
    content: impl Into<String>,
    temperature: Temperature,
) -> ConversationRequest {
    ConversationRequest::new(scope, vec![ConversationItem::user(content)], vec![])
        .with_temperature(temperature)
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

#[tokio::test]
async fn complete_once_supports_chat_responses_messages_and_ollama_none_auth() {
    let client = shared_sampling_client();
    let cancel = CancellationToken::new();

    // 1. ChatCompletions with Bearer auth & Temperature::ZERO
    let chat_server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer isolated-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"allow\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&chat_server)
        .await;
    let chat_cfg = config_for(
        &chat_server,
        ApiBackend::ChatCompletions,
        AuthScheme::Bearer,
    );
    let chat_req = request_for(
        chat_cfg.provider_scope.clone(),
        "classify",
        Temperature::ZERO,
    );
    let chat_resp = complete_once(
        &client,
        &chat_cfg,
        &chat_req,
        128,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(chat_resp.response.text(), "allow");
    let chat_body: serde_json::Value =
        serde_json::from_slice(&chat_server.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(chat_body["temperature"], serde_json::json!(0.0));
    assert_eq!(chat_body["max_completion_tokens"], serde_json::json!(128));

    // 2. Responses with Bearer auth & Temperature(0.5)
    let responses_server = start_mock_server().await;
    let responses_sse = sse_events(&[
        (
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"de"}"#,
        ),
        (
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"ny"}"#,
        ),
        (
            "response.completed",
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ),
    ]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer isolated-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_string(responses_sse))
        .expect(1)
        .mount(&responses_server)
        .await;
    let responses_cfg = config_for(&responses_server, ApiBackend::Responses, AuthScheme::Bearer);
    let responses_req = request_for(
        responses_cfg.provider_scope.clone(),
        "classify",
        Temperature::new(0.5).unwrap(),
    );
    let responses_resp = complete_once(
        &client,
        &responses_cfg,
        &responses_req,
        64,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(responses_resp.response.text(), "deny");
    let responses_body: serde_json::Value =
        serde_json::from_slice(&responses_server.received_requests().await.unwrap()[0].body)
            .unwrap();
    assert_eq!(responses_body["temperature"], serde_json::json!(0.5));
    assert_eq!(responses_body["max_output_tokens"], serde_json::json!(64));

    // 3. Messages with XApiKey auth & Temperature::ZERO
    let messages_server = start_mock_server().await;
    let messages_sse = sse_events(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":10}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ask"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .and(header("x-api-key", "isolated-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_string(messages_sse))
        .expect(1)
        .mount(&messages_server)
        .await;
    let messages_cfg = config_for(&messages_server, ApiBackend::Messages, AuthScheme::XApiKey);
    let messages_req = request_for(
        messages_cfg.provider_scope.clone(),
        "classify",
        Temperature::ZERO,
    );
    let messages_resp = complete_once(
        &client,
        &messages_cfg,
        &messages_req,
        128,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(messages_resp.response.text(), "ask");
    let messages_body: serde_json::Value =
        serde_json::from_slice(&messages_server.received_requests().await.unwrap()[0].body)
            .unwrap();
    assert_eq!(messages_body["temperature"], serde_json::json!(0.0));
    assert_eq!(messages_body["max_tokens"], serde_json::json!(128));

    // 4. ChatCompletions with AuthScheme::None (local Ollama shape: no auth headers)
    let ollama_server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"local-ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&ollama_server)
        .await;
    let ollama_cfg = config_for(
        &ollama_server,
        ApiBackend::ChatCompletions,
        AuthScheme::None,
    );
    let ollama_req = request_for(
        ollama_cfg.provider_scope.clone(),
        "classify",
        Temperature::ZERO,
    );
    let ollama_resp = complete_once(
        &client,
        &ollama_cfg,
        &ollama_req,
        128,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(ollama_resp.response.text(), "local-ok");
    let ollama_received = &ollama_server.received_requests().await.unwrap()[0];
    assert!(
        ollama_received.headers.get("authorization").is_none(),
        "AuthScheme::None must not send Authorization header"
    );
    assert!(
        ollama_received.headers.get("x-api-key").is_none(),
        "AuthScheme::None must not send x-api-key header"
    );
}

#[tokio::test]
async fn one_shot_sampler_binds_permit_to_executor_handle_and_validates_owner_scope_budget() {
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer isolated-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let source = Source::new(cfg.clone());
    let budget = ContentBudget::new(256, 1024 * 1024);
    let other_budget = ContentBudget::new(256, 1024 * 1024);
    let client = shared_sampling_client();
    let cancel = CancellationToken::new();

    let root = OneShotSampler::guarded(client.clone(), source.clone(), Some(budget.clone()));
    let child = OneShotSampler::guarded(client.clone(), source.clone(), Some(budget.clone()));
    let other_owner = OneShotSampler::guarded(
        client.clone(),
        Source::new(cfg.clone()),
        Some(budget.clone()),
    );
    let native = OneShotSampler::native(client);

    let permit = root.begin_turn(&cfg.provider_scope).unwrap();
    assert!(matches!(
        native.begin_turn(&cfg.provider_scope),
        Err(SamplingAccessError::Unavailable)
    ));

    let valid_payload = RequestBuilder::adopt(
        request_for(permit.replay_scope().clone(), "hi", Temperature::ZERO),
        Some(&budget),
    )
    .unwrap()
    .freeze();

    // (a) sibling child & foreign owner fail pre-HTTP
    assert_eq!(
        child
            .complete_once_with_permit(
                &permit,
                valid_payload.clone(),
                64,
                Duration::from_secs(5),
                &cancel
            )
            .await
            .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::ExecutorMismatch
        ))
    );
    assert_eq!(
        other_owner
            .complete_once_with_permit(
                &permit,
                valid_payload.clone(),
                64,
                Duration::from_secs(5),
                &cancel
            )
            .await
            .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::OwnerMismatch
        ))
    );
    assert_eq!(
        native
            .complete_once_with_permit(
                &permit,
                valid_payload.clone(),
                64,
                Duration::from_secs(5),
                &cancel
            )
            .await
            .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::OwnerMismatch
        ))
    );

    // (b) unbound permit from source.begin_turn(&scope) fails pre-HTTP
    let unbound = source.begin_turn(&cfg.provider_scope).unwrap();
    assert_eq!(
        root.complete_once_with_permit(
            &unbound,
            valid_payload.clone(),
            64,
            Duration::from_secs(5),
            &cancel
        )
        .await
        .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::ExecutorMismatch
        ))
    );

    // (c) wrong provider_scope fails pre-HTTP
    let mut wrong_scope = permit.replay_scope().clone();
    wrong_scope.provider_id = "another-provider".into();
    let wrong_scope_payload = RequestBuilder::adopt(
        request_for(wrong_scope, "hi", Temperature::ZERO),
        Some(&budget),
    )
    .unwrap()
    .freeze();
    assert_eq!(
        root.complete_once_with_permit(
            &permit,
            wrong_scope_payload,
            64,
            Duration::from_secs(5),
            &cancel
        )
        .await
        .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::ScopeMismatch
        ))
    );

    // (d) wrong model fails pre-HTTP
    let mut wrong_model_req = request_for(permit.replay_scope().clone(), "hi", Temperature::ZERO);
    wrong_model_req.model = "another-model".into();
    let wrong_model_payload = RequestBuilder::adopt(wrong_model_req, Some(&budget))
        .unwrap()
        .freeze();
    assert_eq!(
        root.complete_once_with_permit(
            &permit,
            wrong_model_payload,
            64,
            Duration::from_secs(5),
            &cancel
        )
        .await
        .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::ScopeMismatch
        ))
    );

    // (f) wrong ContentBudget (and unbound ConversationRequest) fails pre-HTTP
    let wrong_budget_payload = RequestBuilder::adopt(
        request_for(permit.replay_scope().clone(), "hi", Temperature::ZERO),
        Some(&other_budget),
    )
    .unwrap()
    .freeze();
    assert_eq!(
        root.complete_once_with_permit(
            &permit,
            wrong_budget_payload,
            64,
            Duration::from_secs(5),
            &cancel
        )
        .await
        .map_err(|failure| failure.error),
        Err(OneShotSamplingError::ContentBudget { bytes: 0 })
    );
    assert_eq!(
        root.complete_once_with_permit(
            &permit,
            request_for(permit.replay_scope().clone(), "hi", Temperature::ZERO),
            64,
            Duration::from_secs(5),
            &cancel
        )
        .await
        .map_err(|failure| failure.error),
        Err(OneShotSamplingError::ContentBudget { bytes: 0 })
    );

    // All invalid submissions must have issued 0 HTTP requests
    assert!(server.received_requests().await.unwrap().is_empty());

    // Matching budget, replay_scope, and model succeed
    let response = root
        .complete_once_with_permit(
            &permit,
            valid_payload.clone(),
            64,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(response.response.text(), "ok");
    server.verify().await;

    // (e) stale is_current == false fails pre-HTTP with 0 additional HTTP requests
    source.revoke();
    assert_eq!(
        root.complete_once_with_permit(&permit, valid_payload, 64, Duration::from_secs(5), &cancel)
            .await
            .map_err(|failure| failure.error),
        Err(OneShotSamplingError::Access(
            SamplingAccessError::AuthRequired
        ))
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn complete_once_enforces_end_to_end_and_connect_timeout_plus_cancellation() {
    let client = shared_sampling_client();

    // 1. End-to-end deadline exceeded (stalled SSE server, 0 retries)
    let stalled_server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(400))
                .set_body_string("data: [DONE]\n\n"),
        )
        .expect(1)
        .mount(&stalled_server)
        .await;
    let cfg = config_for(
        &stalled_server,
        ApiBackend::ChatCompletions,
        AuthScheme::Bearer,
    );
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let cancel = CancellationToken::new();
    let err = complete_once(&client, &cfg, &req, 64, Duration::from_millis(60), &cancel)
        .await
        .unwrap_err()
        .error;
    assert_eq!(err, OneShotSamplingError::Timeout);
    assert_eq!(stalled_server.received_requests().await.unwrap().len(), 1);

    // 2. Underlying reqwest::Error::is_timeout() (client timeout shorter than outer deadline)
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        sleep(Duration::from_millis(400)).await;
        let _ = socket.shutdown().await;
    });
    let short_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(50))
        .timeout(Duration::from_millis(50))
        .build()
        .unwrap();
    let mut timeout_cfg = cfg.clone();
    timeout_cfg.base_url = format!("http://{addr}");
    let err = complete_once(
        &short_client,
        &timeout_cfg,
        &req,
        64,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap_err()
    .error;
    assert_eq!(err, OneShotSamplingError::Timeout);
    accept_task.abort();

    // 3. CancellationToken aborts immediately with Cancelled
    let cancel_server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(500))
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&cancel_server)
        .await;
    let cancel_cfg = config_for(
        &cancel_server,
        ApiBackend::ChatCompletions,
        AuthScheme::Bearer,
    );
    let cancel_req = request_for(cancel_cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let token = CancellationToken::new();
    let trigger = token.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(30)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = complete_once(
        &client,
        &cancel_cfg,
        &cancel_req,
        64,
        Duration::from_secs(5),
        &token,
    )
    .await
    .unwrap_err()
    .error;
    assert_eq!(err, OneShotSamplingError::Cancelled);
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "cancellation should abort promptly, elapsed={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn complete_once_fails_pre_http_on_context_exhaustion_for_all_three_backends() {
    let client = shared_sampling_client();
    let cancel = CancellationToken::new();

    // 1. HTTP 401 and HTTP 500 redact secrets and perform 0 retries
    for (status, is_auth) in [(401u16, true), (500u16, false)] {
        let server = start_mock_server().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_string(
                r#"{"error":{"message":"rejected key isolated-secret-key on backend"}}"#,
            ))
            .expect(1)
            .mount(&server)
            .await;
        let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
        let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
        let err = complete_once(&client, &cfg, &req, 64, Duration::from_secs(5), &cancel)
            .await
            .unwrap_err()
            .error;
        let rendered = format!("{err} {err:?}");
        assert!(!rendered.contains("isolated-secret-key"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        match err {
            OneShotSamplingError::Sampling(SamplingError::Auth { status: s, .. }) if is_auth => {
                assert_eq!(s, 401);
            }
            OneShotSamplingError::Sampling(SamplingError::Api { status: s, .. }) if !is_auth => {
                assert_eq!(s, 500);
            }
            other => panic!("unexpected error for status {status}: {other:?}"),
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    // 2. Responses configured max below minimum_output_tokens(Responses) = 16 fails pre-HTTP
    let responses_server = start_mock_server().await;
    let mut responses_cfg =
        config_for(&responses_server, ApiBackend::Responses, AuthScheme::Bearer);
    let responses_req = request_for(
        responses_cfg.provider_scope.clone(),
        "hi",
        Temperature::ZERO,
    );
    let err = complete_once(
        &client,
        &responses_cfg,
        &responses_req,
        8,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap_err()
    .error;
    assert_eq!(
        err,
        OneShotSamplingError::OutputLimit {
            available: 8,
            minimum: 16,
        }
    );
    responses_cfg.max_completion_tokens = 12;
    responses_cfg.context_window = 1; // The configured output rejection takes precedence.
    let err = complete_once(
        &client,
        &responses_cfg,
        &responses_req,
        128,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap_err()
    .error;
    assert_eq!(
        err,
        OneShotSamplingError::OutputLimit {
            available: 12,
            minimum: 16,
        }
    );
    assert!(responses_server
        .received_requests()
        .await
        .unwrap()
        .is_empty());

    // 3. Input filling context_window fails pre-HTTP with BudgetShortfall (0 requests) for ALL 3 backends
    for backend in [
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
        ApiBackend::Messages,
    ] {
        let server = start_mock_server().await;
        let mut cfg = config_for(&server, backend, AuthScheme::Bearer);
        cfg.context_window = 4_096;
        let req = request_for(
            cfg.provider_scope.clone(),
            "x".repeat(16_384),
            Temperature::ZERO,
        );
        let err = complete_once(&client, &cfg, &req, 128, Duration::from_secs(5), &cancel)
            .await
            .unwrap_err()
            .error;
        assert_eq!(
            err,
            OneShotSamplingError::ContextHeadroom {
                available: 0,
                minimum: sampler::minimum_output_tokens(backend),
            },
            "expected pre-HTTP BudgetShortfall for {backend:?}"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "context exhaustion must issue 0 HTTP requests for {backend:?}"
        );
    }
}

#[tokio::test]
async fn http_401_and_403_with_stalled_body_returns_auth_not_timeout() {
    let client = shared_sampling_client();
    let cancel = CancellationToken::new();

    for status_line in [
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 4096\r\n\r\n{\"error\":",
        "HTTP/1.1 403 Forbidden\r\ncontent-length: 4096\r\n\r\n{\"error\":",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hold_tx, mut hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut req_buf).await;
            stream.write_all(status_line.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let _ = (&mut hold_rx).await;
        });

        let expected_status = if status_line.contains("401") {
            401
        } else {
            403
        };
        let scope = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "small-model",
            &format!("http://{addr}"),
        )
        .unwrap();
        let cfg = SamplerConfig {
            base_url: format!("http://{addr}"),
            api_key: Some("isolated-secret-key".into()),
            model: "small-model".into(),
            api_backend: ApiBackend::ChatCompletions,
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
            parallel_tool_calls_overridden: true,
            auto_compact_threshold_percent: 80,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: true,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            generation: 1,
            provider_scope: scope,
        };
        let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
        let err = complete_once(&client, &cfg, &req, 64, Duration::from_millis(80), &cancel)
            .await
            .unwrap_err()
            .error;
        let _ = hold_tx.send(());
        let _ = server.await;
        match err {
            OneShotSamplingError::Sampling(SamplingError::Auth { status, .. }) => {
                assert_eq!(status, expected_status);
            }
            other => panic!("expected Auth({expected_status}), got {other:?}"),
        }
    }
}

struct SlowRecheckSource {
    authority: SamplingAuthority,
    config: SamplerConfig,
    delay: Duration,
}

impl SamplingAccess for SlowRecheckSource {
    fn owner(&self) -> SamplingOwner {
        self.authority.owner()
    }

    fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
        if &self.config.provider_scope != scope {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        self.authority.issue(1, self.config.clone())
    }

    fn is_current(&self, _permit: &SamplingPermit) -> bool {
        std::thread::sleep(self.delay);
        true
    }
}

#[tokio::test]
async fn slow_is_current_respects_call_deadline_and_does_not_issue_http() {
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let source = Arc::new(SlowRecheckSource {
        authority: SamplingAuthority::new(),
        config: cfg.clone(),
        delay: Duration::from_millis(400),
    });
    let budget = ContentBudget::new(64, 64 * 1024);
    let sampler =
        OneShotSampler::guarded(shared_sampling_client(), source, Some(Arc::clone(&budget)));
    let permit = sampler.begin_turn(&cfg.provider_scope).unwrap();
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let payload = RequestBuilder::adopt(req, Some(&budget)).unwrap().freeze();

    let started = Instant::now();
    let cancel = CancellationToken::new();
    let err = sampler
        .complete_once_with_permit(&permit, payload, 64, Duration::from_millis(80), &cancel)
        .await
        .unwrap_err()
        .error;
    assert_eq!(err, OneShotSamplingError::Timeout);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "slow blocking recheck must not overshoot timeout: {:?}",
        started.elapsed()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cumulative_sse_events_exceeding_content_budget_abort_stream() {
    let server = start_mock_server().await;
    let mut sse_body = String::new();
    let chunk_text = "a".repeat(80);
    for _ in 0..25 {
        sse_body.push_str(&format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{chunk_text}\"}}}}]}}\n\n"
        ));
    }
    sse_body.push_str("data: [DONE]\n\n");

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&server)
        .await;

    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let source = Source::new(cfg.clone());
    // 1024-byte budget allows the tiny initial request and individual SSE events (~130 bytes each),
    // but 25 cumulative 80-byte text chunks (= 2000 bytes retained) MUST exceed the budget.
    let budget = ContentBudget::new(32, 1024);
    let sampler =
        OneShotSampler::guarded(shared_sampling_client(), source, Some(Arc::clone(&budget)));
    let permit = sampler.begin_turn(&cfg.provider_scope).unwrap();
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let payload = RequestBuilder::adopt(req, Some(&budget)).unwrap().freeze();
    let cancel = CancellationToken::new();
    let err = sampler
        .complete_once_with_permit(&permit, payload, 128, Duration::from_secs(5), &cancel)
        .await
        .unwrap_err()
        .error;
    match err {
        OneShotSamplingError::ContentBudget { .. } => {}
        other => panic!("expected BudgetExceeded, got {other:?}"),
    }
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn stalled_4xx_5xx_error_bodies_do_not_turn_into_timeout_and_401_ignores_retry_headers() {
    let client = reqwest::Client::new();
    let cancel = CancellationToken::new();

    for (status_line, expected_status) in [
        (
            "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4096\r\n\r\n{\"error\":",
            500u16,
        ),
        (
            "HTTP/1.1 400 Bad Request\r\ncontent-length: 4096\r\n\r\n{\"error\":",
            400u16,
        ),
        (
            "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 4096\r\n\r\n{\"error\":",
            429u16,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hold_tx, mut hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut req_buf).await;
            stream.write_all(status_line.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let _ = (&mut hold_rx).await;
        });
        let scope = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "small-model",
            &format!("http://{addr}"),
        )
        .unwrap();
        let cfg = SamplerConfig {
            base_url: format!("http://{addr}"),
            api_key: Some("isolated-secret-key".into()),
            model: "small-model".into(),
            api_backend: ApiBackend::ChatCompletions,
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
            parallel_tool_calls_overridden: true,
            auto_compact_threshold_percent: 80,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: true,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            generation: 1,
            provider_scope: scope,
        };
        let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
        let err = complete_once(&client, &cfg, &req, 64, Duration::from_millis(80), &cancel)
            .await
            .unwrap_err()
            .error;
        let _ = hold_tx.send(());
        let _ = server.await;
        assert!(
            matches!(
                err,
                OneShotSamplingError::Sampling(SamplingError::Api { status, .. })
                if status == expected_status
            ),
            "stalled HTTP {expected_status} must return Api error, got {err:?}"
        );
    }

    // 401/403 with x-should-retry: true and insufficient_quota must remain Auth.
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("x-should-retry", "true")
                .set_body_json(serde_json::json!({"error": {"message": "insufficient_quota", "code": "insufficient_quota"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let err = complete_once(&client, &cfg, &req, 64, Duration::from_secs(5), &cancel)
        .await
        .unwrap_err()
        .error;
    assert!(
        matches!(
            err,
            OneShotSamplingError::Sampling(SamplingError::Auth { status: 401, .. })
        ),
        "401 with x-should-retry must stay SamplingError::Auth, got {err:?}"
    );
}

#[tokio::test]
async fn unterminated_chunk_and_responses_output_item_ids_enforce_content_budget() {
    // 1. Unterminated non-SSE line buffer exceeding ContentBudget fails with BudgetExceeded.
    let server = start_mock_server().await;
    let oversized_line = "x".repeat(2048);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(oversized_line),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let source = Source::new(cfg.clone());
    let budget = ContentBudget::new(32, 1024);
    let sampler =
        OneShotSampler::guarded(shared_sampling_client(), source, Some(Arc::clone(&budget)));
    let permit = sampler.begin_turn(&cfg.provider_scope).unwrap();
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let payload = RequestBuilder::adopt(req, Some(&budget)).unwrap().freeze();
    let cancel = CancellationToken::new();
    let err = sampler
        .complete_once_with_permit(&permit, payload, 64, Duration::from_secs(5), &cancel)
        .await
        .unwrap_err()
        .error;
    assert!(matches!(err, OneShotSamplingError::ContentBudget { .. }));
    assert_eq!(budget.snapshot().bytes, 0);

    // 2. Repeated Responses `response.output_item.added` with large IDs charge retained_bytes.
    let resp_server = start_mock_server().await;
    let mut sse = String::new();
    let big_id = "id_".to_string() + &"a".repeat(240);
    for idx in 0..8 {
        sse.push_str(&format!(
            "event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":{idx},\"item\":{{\"type\":\"reasoning\",\"id\":\"{big_id}_{idx}\"}}}}\n\n"
        ));
    }
    sse.push_str("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n");
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&resp_server)
        .await;
    let resp_cfg = config_for(&resp_server, ApiBackend::Responses, AuthScheme::Bearer);
    let resp_source = Source::new(resp_cfg.clone());
    let resp_budget = ContentBudget::new(32, 1024);
    let resp_sampler = OneShotSampler::guarded(
        shared_sampling_client(),
        resp_source,
        Some(Arc::clone(&resp_budget)),
    );
    let resp_permit = resp_sampler.begin_turn(&resp_cfg.provider_scope).unwrap();
    let resp_req = request_for(resp_cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let resp_payload = RequestBuilder::adopt(resp_req, Some(&resp_budget))
        .unwrap()
        .freeze();
    let resp_err = resp_sampler
        .complete_once_with_permit(
            &resp_permit,
            resp_payload,
            64,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap_err()
        .error;
    assert!(matches!(
        resp_err,
        OneShotSamplingError::ContentBudget { .. }
    ));
    assert_eq!(resp_budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn sparse_chat_tool_index_and_repeated_messages_tool_use_stay_budgeted() {
    // 1. P1-9: Sparse `tool_calls[].index = 50_000_000` allocates only 1 entry and stays budgeted.
    let sparse_server = start_mock_server().await;
    let sparse_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":50000000,\"id\":\"call_sparse\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sparse_sse),
        )
        .expect(1)
        .mount(&sparse_server)
        .await;
    let cfg = config_for(
        &sparse_server,
        ApiBackend::ChatCompletions,
        AuthScheme::Bearer,
    );
    let budget = ContentBudget::new(64, 64 * 1024);
    let sampler = OneShotSampler::guarded(
        shared_sampling_client(),
        Source::new(cfg.clone()),
        Some(Arc::clone(&budget)),
    );
    let permit = sampler.begin_turn(&cfg.provider_scope).unwrap();
    let payload = RequestBuilder::adopt(
        request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO),
        Some(&budget),
    )
    .unwrap()
    .freeze();
    let resp = sampler
        .complete_once_with_permit(
            &permit,
            payload,
            64,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .expect("sparse tool index must not OOM");
    assert_eq!(resp.response.tool_calls().len(), 1);
    assert_eq!(resp.response.tool_calls()[0].id, "call_sparse");

    // 2. P1-9 + P2-4: Huge SSE event name + repeated Messages `content_block_start` stays within budget.
    let msg_server = start_mock_server().await;
    let huge_event = "e".repeat(900);
    let msg_sse = format!(
        "event: {huge_event}\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\"}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(msg_sse),
        )
        .expect(1)
        .mount(&msg_server)
        .await;
    let msg_cfg = config_for(&msg_server, ApiBackend::Messages, AuthScheme::Bearer);
    let tiny_budget = ContentBudget::new(32, 950);
    let msg_sampler = OneShotSampler::guarded(
        shared_sampling_client(),
        Source::new(msg_cfg.clone()),
        Some(Arc::clone(&tiny_budget)),
    );
    let msg_permit = msg_sampler.begin_turn(&msg_cfg.provider_scope).unwrap();
    let msg_payload = RequestBuilder::adopt(
        request_for(msg_cfg.provider_scope.clone(), "hi", Temperature::ZERO),
        Some(&tiny_budget),
    )
    .unwrap()
    .freeze();
    let msg_err = msg_sampler
        .complete_once_with_permit(
            &msg_permit,
            msg_payload,
            64,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err()
        .error;
    assert!(
        matches!(msg_err, OneShotSamplingError::ContentBudget { .. }),
        "event name + retained bytes must be rejected by tiny ContentBudget: {msg_err:?}"
    );
    assert_eq!(tiny_budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn keyed_one_shot_redirects_only_to_the_same_origin() {
    let origin = start_mock_server().await;
    let other = start_mock_server().await;
    let config = config_for(&origin, ApiBackend::ChatCompletions, AuthScheme::None);
    let mut request = request_for(config.provider_scope.clone(), "classify", Temperature::ZERO);
    request.prompt_cache_key = Some("fixture-key".into());
    request.prompt_cache_options = Some(protocol::PromptCacheWireOptions {
        enabled: true,
        send_prompt_cache_key: true,
        apply_messages_cache_control: false,
        openai_breakpoints: None,
    });
    let cancel = CancellationToken::new();
    let timeout = Duration::from_secs(5);
    let error = complete_once(
        &reqwest::Client::new(),
        &config,
        &request,
        128,
        timeout,
        &cancel,
    )
    .await
    .unwrap_err()
    .error;
    assert!(matches!(
        error,
        OneShotSamplingError::Sampling(SamplingError::Config { .. })
    ));
    assert!(origin.received_requests().await.unwrap().is_empty());

    for status in [303, 307, 308] {
        let redirect = ResponseTemplate::new(status)
            .insert_header("location", format!("{}/redirected", other.uri()).as_str());
        Mock::given(path("/chat/completions"))
            .respond_with(redirect)
            .up_to_n_times(1)
            .expect(1)
            .mount(&origin)
            .await;
        let result = if status == 308 {
            let sampler = OneShotSampler::guarded(
                shared_sampling_client(),
                Source::new(config.clone()),
                None,
            );
            let permit = sampler.begin_turn(&config.provider_scope).unwrap();
            sampler
                .complete_once_with_permit(&permit, request.clone(), 128, timeout, &cancel)
                .await
        } else {
            complete_once(
                shared_sampling_client(),
                &config,
                &request,
                128,
                timeout,
                &cancel,
            )
            .await
        };
        let error = result.unwrap_err().error;
        assert!(
            matches!(error, OneShotSamplingError::Sampling(SamplingError::Api {status: code, ..}) if code == status)
        );
    }
    assert!(other.received_requests().await.unwrap().is_empty());

    Mock::given(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/redirected"))
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(method("POST"))
        .and(path("/redirected"))
        .and(header("x-transport", "custom"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&origin)
        .await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-transport",
        reqwest::header::HeaderValue::from_static("custom"),
    );
    let client = sampler::SamplingHttpClient::from_builder(
        reqwest::Client::builder().default_headers(headers),
    )
    .unwrap();
    assert_eq!(
        OneShotSampler::native(client)
            .complete_once_native(&config, &request, 128, timeout, &cancel)
            .await
            .unwrap()
            .response
            .text(),
        "ok"
    );
    let requests = origin.received_requests().await.unwrap();
    assert_eq!(
        requests
            .last()
            .unwrap()
            .body_json::<serde_json::Value>()
            .unwrap()["prompt_cache_key"],
        "fixture-key"
    );
}

struct TestEnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    entries: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl TestEnvGuard {
    async fn apply(ops: &[(&'static str, Option<&str>)]) -> Self {
        let lock = crate::ENV_LOCK.lock().await;
        let mut entries = Vec::with_capacity(ops.len());
        for &(key, value) in ops {
            entries.push((key, std::env::var_os(key)));
            match value {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
        Self {
            _lock: lock,
            entries,
        }
    }

    async fn set(key: &'static str, value: &str) -> Self {
        Self::apply(&[(key, Some(value))]).await
    }
}

impl Drop for TestEnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.entries.drain(..).rev() {
            match previous {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[tokio::test]
async fn headers_one_shot_sends_default_user_agent() {
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", sampler::DEFAULT_USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let resp = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(resp.response.text(), "ok");
}

#[tokio::test]
async fn headers_one_shot_configured_user_agent_wins() {
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", "custom/1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    cfg.headers = vec![("user-agent".into(), "custom/1".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let resp = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(resp.response.text(), "ok");
}

#[tokio::test]
async fn headers_regression_preserves_supplied_client_user_agent() {
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(3)
        .mount(&server)
        .await;

    let builder = || reqwest::Client::builder().user_agent("supplied-client/1");
    let plain = builder().build().unwrap();
    let tracked = sampler::SamplingHttpClient::from_builder(builder()).unwrap();
    let mut config = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    let request = request_for(config.provider_scope.clone(), "hi", Temperature::ZERO);
    let cancel = CancellationToken::new();
    let timeout = Duration::from_secs(5);
    complete_once(&plain, &config, &request, 64, timeout, &cancel)
        .await
        .unwrap();
    complete_once(&tracked, &config, &request, 64, timeout, &cancel)
        .await
        .unwrap();
    config.headers = vec![("UsEr-AgEnT".into(), "explicit-request/1".into())];
    complete_once(&tracked, &config, &request, 64, timeout, &cancel)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].headers["user-agent"], "supplied-client/1");
    assert_eq!(requests[1].headers["user-agent"], "supplied-client/1");
    assert_eq!(requests[2].headers["user-agent"], "explicit-request/1");
}

#[tokio::test]
async fn headers_one_shot_config_mode_resolves_env_and_redacts_errors() {
    let _env = TestEnvGuard::set("TANDRIO_HV_ONESHOT", "dyn-secret-value").await;
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-secret", "dyn-secret-value"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string(r#"{"error":{"message":"rejected credential dyn-secret-value"}}"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    cfg.header_values = sampler::HeaderValues::Config;
    cfg.headers = vec![("X-Secret".into(), "${TANDRIO_HV_ONESHOT}".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let err = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .error;
    let rendered = format!("{err:?}");
    assert!(!rendered.contains("dyn-secret-value"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
}

#[tokio::test]
async fn headers_one_shot_literal_mode_does_not_expand_env() {
    let _env = TestEnvGuard::set("TANDRIO_HV_ONESHOT_LITERAL", "dyn-secret-value").await;
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-secret", "TANDRIO_HV_ONESHOT_LITERAL"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
    cfg.headers = vec![("X-Secret".into(), "TANDRIO_HV_ONESHOT_LITERAL".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let resp = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(resp.response.text(), "ok");
}

#[tokio::test]
async fn headers_one_shot_invalid_dynamic_value_is_config_error() {
    let _env = TestEnvGuard::set("TANDRIO_HV_ONESHOT_INVALID", "a\nb").await;
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
    cfg.header_values = sampler::HeaderValues::Config;
    cfg.headers = vec![("X-Bad".into(), "$TANDRIO_HV_ONESHOT_INVALID".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let err = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .error;
    assert!(
        matches!(
            err,
            OneShotSamplingError::Sampling(SamplingError::Config { .. })
        ),
        "expected Config error, got {err:?}"
    );

    #[cfg(unix)]
    {
        cfg.headers = vec![("X-Bad".into(), "!printf 'a\\nb'".into())];
        let err = complete_once(
            shared_sampling_client(),
            &cfg,
            &req,
            64,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err()
        .error;
        assert!(
            matches!(
                err,
                OneShotSamplingError::Sampling(SamplingError::Config { .. })
            ),
            "expected Config error for command output, got {err:?}"
        );
    }

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn headers_one_shot_authorization_fallback_and_omission() {
    let _env = TestEnvGuard::apply(&[
        ("TANDRIO_HV_OS_AUTH_MISSING", None),
        ("TANDRIO_HV_OS_AUTH_EMPTY", Some("")),
    ])
    .await;

    let mut cases: Vec<(&str, &str)> = vec![
        (
            "Bearer $TANDRIO_HV_OS_AUTH_MISSING",
            "Bearer isolated-secret-key",
        ),
        ("${TANDRIO_HV_OS_AUTH_EMPTY}", "Bearer isolated-secret-key"),
        ("TANDRIO_HV_OS_AUTH_MISSING", "TANDRIO_HV_OS_AUTH_MISSING"),
        ("", "Bearer isolated-secret-key"),
    ];
    #[cfg(unix)]
    cases.push(("!true", "Bearer isolated-secret-key"));

    for (configured_value, expected_auth) in cases {
        let server = start_mock_server().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("authorization", expected_auth))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::Bearer);
        cfg.header_values = sampler::HeaderValues::Config;
        cfg.headers = vec![("Authorization".into(), configured_value.into())];
        let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
        let resp = complete_once(
            shared_sampling_client(),
            &cfg,
            &req,
            64,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(resp.response.text(), "ok");
    }
}

#[tokio::test]
async fn headers_one_shot_dynamic_redirect_stays_on_origin() {
    let _env = TestEnvGuard::set("TANDRIO_HV_ONESHOT_REDIRECT", "dyn-redirect-secret").await;
    let origin = start_mock_server().await;
    let other = start_mock_server().await;

    let mut cfg = config_for(&origin, ApiBackend::ChatCompletions, AuthScheme::None);
    cfg.header_values = sampler::HeaderValues::Config;
    cfg.headers = vec![("X-Secret".into(), "$TANDRIO_HV_ONESHOT_REDIRECT".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let cancel = CancellationToken::new();
    let timeout = Duration::from_secs(5);

    // 1. Bare reqwest::Client must be rejected before issuing any HTTP request.
    let bare_err = complete_once(&reqwest::Client::new(), &cfg, &req, 64, timeout, &cancel)
        .await
        .unwrap_err()
        .error;
    assert!(
        matches!(
            bare_err,
            OneShotSamplingError::Sampling(SamplingError::Config { .. })
        ),
        "bare reqwest::Client must be rejected: {bare_err:?}"
    );
    assert!(origin.received_requests().await.unwrap().is_empty());
    assert!(other.received_requests().await.unwrap().is_empty());

    // 2. Cross-origin redirect stops at origin and sends 0 requests to other.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-secret", "dyn-redirect-secret"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/redirected", other.uri()).as_str()),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&origin)
        .await;
    let cross_err = complete_once(shared_sampling_client(), &cfg, &req, 64, timeout, &cancel)
        .await
        .unwrap_err()
        .error;
    assert!(
        matches!(
            cross_err,
            OneShotSamplingError::Sampling(SamplingError::Api { status: 307, .. })
        ),
        "cross-origin redirect must fail at origin: {cross_err:?}"
    );
    assert!(!format!("{cross_err:?}").contains("dyn-redirect-secret"));
    assert!(other.received_requests().await.unwrap().is_empty());

    // 3. Same-origin redirect carries dynamic header and completes.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/redirected"))
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(method("POST"))
        .and(path("/redirected"))
        .and(header("x-secret", "dyn-redirect-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&origin)
        .await;
    let resp = complete_once(shared_sampling_client(), &cfg, &req, 64, timeout, &cancel)
        .await
        .unwrap();
    assert_eq!(resp.response.text(), "ok");
    assert!(other.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn headers_one_shot_protected_header_is_config_error() {
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
    cfg.header_values = sampler::HeaderValues::Config;
    cfg.headers = vec![("Content-Type".into(), "text/plain".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let err = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .error;
    assert!(matches!(
        err,
        OneShotSamplingError::Sampling(SamplingError::Config { .. })
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn headers_one_shot_literal_sensitive_header_stays_on_origin_and_non_sensitive_not_redacted()
{
    let origin = start_mock_server().await;
    let other = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-token", "sk-literal-secret"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/redirected", other.uri()).as_str()),
        )
        .expect(1)
        .mount(&origin)
        .await;

    let mut cfg = config_for(&origin, ApiBackend::ChatCompletions, AuthScheme::None);
    cfg.header_values = sampler::HeaderValues::Literal;
    cfg.headers = vec![("X-Token".into(), "sk-literal-secret".into())];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let err = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .error;
    assert!(matches!(
        err,
        OneShotSamplingError::Sampling(SamplingError::Api { status: 307, .. })
    ));
    assert!(!format!("{err:?}").contains("sk-literal-secret"));
    assert!(other.received_requests().await.unwrap().is_empty());

    // Non-sensitive literal header (X-Tenant = "acme") must not redact "acme" in error messages.
    let err_server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-tenant", "acme"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string(r#"{"error":{"message":"acme quota exceeded"}}"#),
        )
        .expect(1)
        .mount(&err_server)
        .await;
    let mut cfg2 = config_for(&err_server, ApiBackend::ChatCompletions, AuthScheme::None);
    cfg2.header_values = sampler::HeaderValues::Config;
    cfg2.headers = vec![("X-Tenant".into(), "acme".into())];
    let req2 = request_for(cfg2.provider_scope.clone(), "hi", Temperature::ZERO);
    let err2 = complete_once(
        shared_sampling_client(),
        &cfg2,
        &req2,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .error;
    let rendered = format!("{err2:?}");
    assert!(rendered.contains("acme quota exceeded"), "{rendered}");
}

#[cfg(unix)]
#[tokio::test]
async fn headers_one_shot_401_invalidates_command_and_retries_once() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer tok-1"))
        .respond_with(ResponseTemplate::new(401).set_body_string("expired"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer tok-2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"refreshed\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
    cfg.header_values = sampler::HeaderValues::Config;
    cfg.command_cwd = Some(dir.path().to_path_buf());
    cfg.headers = vec![(
        "Authorization".into(),
        "!if [ -f bumped ]; then echo Bearer tok-2; else touch bumped; echo Bearer tok-1; fi"
            .into(),
    )];
    let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let resp = complete_once(
        shared_sampling_client(),
        &cfg,
        &req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(resp.response.text(), "refreshed");

    // A second 401 after refresh stops without infinite looping.
    let fail_server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string("still-unauthorized"))
        .expect(2)
        .mount(&fail_server)
        .await;
    let mut fail_cfg = config_for(&fail_server, ApiBackend::ChatCompletions, AuthScheme::None);
    fail_cfg.header_values = sampler::HeaderValues::Config;
    fail_cfg.command_cwd = Some(dir.path().to_path_buf());
    fail_cfg.headers = vec![("Authorization".into(), "!echo Bearer always-bad".into())];
    let fail_req = request_for(fail_cfg.provider_scope.clone(), "hi", Temperature::ZERO);
    let fail_err = complete_once(
        shared_sampling_client(),
        &fail_cfg,
        &fail_req,
        64,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .error;
    assert!(matches!(
        fail_err,
        OneShotSamplingError::Sampling(SamplingError::Auth { status: 401, .. })
    ));
}

fn named_request(cfg: &SamplerConfig) -> ConversationRequest {
    let mut request = ConversationRequest::new(
        cfg.provider_scope.clone(),
        vec![ConversationItem::user("Review")],
        vec![protocol::ToolSpec {
            name: "decision".into(),
            description: "Return the result".into(),
            parameters: serde_json::json!({"type":"object"}),
        }],
    );
    request.tool_choice = protocol::ToolChoice::Named("decision".into());
    request
}

#[tokio::test]
async fn named_one_shot_keeps_the_original_request_endpoint() {
    let server = start_mock_server().await;
    let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
    Mock::given(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/alternate"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/alternate"))
        .respond_with(ResponseTemplate::new(404))
        .expect(0)
        .mount(&server)
        .await;

    let error = complete_once(
        reqwest::Client::new(),
        &cfg,
        &named_request(&cfg),
        64,
        Duration::from_secs(2),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.error,
        OneShotSamplingError::Sampling(SamplingError::Config { .. })
    ));
    assert!(server.received_requests().await.unwrap().is_empty());

    let error = complete_once(
        shared_sampling_client(),
        &cfg,
        &named_request(&cfg),
        64,
        Duration::from_secs(2),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.error,
        OneShotSamplingError::Sampling(SamplingError::Api {
            status: 307,
            should_retry: Some(false),
            ..
        })
    ));
    let initial_url = format!("{}/chat/completions", server.uri());
    assert_eq!(
        error.endpoint,
        Some(SamplingEndpointIdentity::from_url(&cfg, &initial_url).unwrap())
    );
}

#[tokio::test]
async fn named_one_shot_requires_consistent_protocol_completion() {
    let messages = sse_events(&[
        (
            "content_block_start",
            r#"{"index":0,"content_block":{"type":"tool_use","id":"c","name":"decision","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"index":0,"delta":{"type":"input_json_delta","partial_json":"}"}}"#,
        ),
        ("content_block_stop", r#"{"index":0}"#),
        ("message_delta", r#"{"delta":{"stop_reason":"tool_use"}}"#),
        ("message_stop", "{}"),
    ]);
    let responses = sse_events(&[
        (
            "response.created",
            r#"{"response":{"id":"r","status":"in_progress"}}"#,
        ),
        (
            "response.output_item.added",
            r#"{"output_index":0,"item":{"type":"function_call","id":"i","call_id":"c","name":"decision","arguments":""}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"output_index":0,"item_id":"i","delta":"{"}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"output_index":0,"item_id":"i","delta":"}"}"#,
        ),
        (
            "response.function_call_arguments.done",
            r#"{"output_index":0,"item_id":"i","arguments":"{}"}"#,
        ),
        (
            "response.output_item.done",
            r#"{"output_index":0,"item":{"type":"function_call","id":"i","call_id":"c","name":"decision","arguments":"{}"}}"#,
        ),
        (
            "response.completed",
            r#"{"response":{"id":"r","status":"completed","end_turn":false}}"#,
        ),
    ]);
    let chat = sse_events(&[
        (
            "message",
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"decision","arguments":"{"}}]}}]}"#,
        ),
        (
            "message",
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ),
        ("message", "[DONE]"),
    ]);
    for (backend, stream, changes) in [
        (
            ApiBackend::Messages,
            messages,
            vec![
                ("stop_reason\":\"tool_use", "stop_reason\":\"pause_turn"),
                ("stop_reason\":\"tool_use", "stop_reason\":\"end_turn"),
                ("content_block_stop", "ping"),
                ("stop_reason", "missing"),
                ("\"input\":{}", "\"input\":{\"x\":1,\"x\":2}"),
                ("event: message_stop", "event: ping"),
            ],
        ),
        (
            ApiBackend::Responses,
            responses,
            vec![
                ("event: response.completed", "event: response.incomplete"),
                ("event: response.completed", "event: response.failed"),
                ("event: response.completed", "event: ping"),
                ("event: response.output_item.done", "event: ping"),
                (
                    "event: response.function_call_arguments.done",
                    "event: ping",
                ),
                ("item_id\":\"i", "item_id\":\"wrong"),
                (
                    r#""id":"r","status":"in_progress""#,
                    r#""id":"other","status":"in_progress""#,
                ),
                (
                    r#""id":"r","status":"in_progress""#,
                    r#""status":"in_progress""#,
                ),
                ("status\":\"completed", "status\":\"incomplete"),
                (
                    "item_id\":\"i\",\"arguments\":\"{}",
                    "item_id\":\"i\",\"arguments\":\"{ }",
                ),
            ],
        ),
        (
            ApiBackend::ChatCompletions,
            chat,
            vec![
                ("finish_reason", "missing"),
                ("finish_reason\":\"tool_calls", "finish_reason\":\"length"),
                ("finish_reason\":\"tool_calls", "finish_reason\":\"refusal"),
                ("\"index\":0,\"function\"", "\"index\":1,\"function\""),
                (
                    "\"name\":\"decision\"",
                    "\"name\":\"wrong\",\"name\":\"decision\"",
                ),
            ],
        ),
    ] {
        for change in std::iter::once(None).chain(changes.into_iter().map(Some)) {
            let server = start_mock_server().await;
            let cfg = config_for(&server, backend, AuthScheme::None);
            let body = change.map_or_else(
                || stream.clone(),
                |(from, to)| {
                    assert!(stream.contains(from));
                    stream.replace(from, to)
                },
            );
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
                .expect(1)
                .mount(&server)
                .await;
            let result = complete_once(
                shared_sampling_client(),
                &cfg,
                &named_request(&cfg),
                64,
                Duration::from_secs(2),
                &CancellationToken::new(),
            )
            .await;
            assert_eq!(
                result.is_ok(),
                change.is_none(),
                "{backend:?} {change:?}: {result:?}"
            );
        }
    }
}

#[tokio::test]
async fn named_budget_failures_use_actual_admission_without_http() {
    let server = start_mock_server().await;
    for (configured_max, context_window, occupy_budget, expected) in [
        (8, 1, false, "output"),
        (256, 1, true, "memory"),
        (256, 1, false, "context"),
    ] {
        let mut cfg = config_for(&server, ApiBackend::Responses, AuthScheme::None);
        cfg.max_completion_tokens = configured_max;
        cfg.context_window = context_window;
        let budget = ContentBudget::new(128, 1024 * 1024);
        let sampler = OneShotSampler::guarded(
            shared_sampling_client(),
            Source::new(cfg.clone()),
            Some(budget.clone()),
        );
        let permit = sampler.begin_turn(&cfg.provider_scope).unwrap();
        let paid = RequestBuilder::adopt(named_request(&cfg), Some(&budget))
            .unwrap()
            .freeze();
        let _full = occupy_budget.then(|| {
            let snapshot = budget.snapshot();
            budget
                .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
                .unwrap()
        });
        let failure = sampler
            .complete_once_with_permit(
                &permit,
                paid,
                256,
                Duration::from_secs(2),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(failure.endpoint.as_ref().unwrap().origin, server.uri());
        match expected {
            "context" => {
                assert!(matches!(
                    failure.error,
                    OneShotSamplingError::ContextHeadroom {
                        available: 0,
                        minimum: 16
                    }
                ));
                assert_eq!(
                    failure.context_headroom,
                    sampler::ContextHeadroomEvidence::Insufficient
                );
            }
            "memory" => assert!(matches!(
                failure.error,
                OneShotSamplingError::ContentBudget { .. }
            )),
            "output" => {
                assert!(matches!(
                    failure.error,
                    OneShotSamplingError::OutputLimit {
                        available: 8,
                        minimum: 16
                    }
                ));
                assert_eq!(
                    failure.context_headroom,
                    sampler::ContextHeadroomEvidence::Unknown
                );
            }
            _ => unreachable!(),
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn named_diagnostics_redact_identifiers_and_reject_model_mismatch() {
    let server = start_mock_server().await;
    let mut cfg = config_for(&server, ApiBackend::Responses, AuthScheme::Bearer);
    cfg.base_url = server.uri().replace("://", "://user-secret:pass-secret@");
    cfg.query_params.push(("key".into(), "query-secret".into()));
    cfg.headers
        .push(("x-credential".into(), "header-secret".into()));
    cfg.provider_scope.provider_id = "user-secret/query-secret".into();
    cfg.model = "header-secret/pass-secret/isolated-secret-key".into();
    cfg.provider_scope.model = cfg.model.clone();

    let mut request = named_request(&cfg);
    request.model = "different-model".into();
    let failure = complete_once(
        shared_sampling_client(),
        &cfg,
        &request,
        256,
        Duration::from_secs(1),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        failure.error,
        OneShotSamplingError::Access(SamplingAccessError::ScopeMismatch)
    ));
    assert!(server.received_requests().await.unwrap().is_empty());

    let failure = complete_once(
        shared_sampling_client(),
        &cfg,
        &named_request(&cfg),
        1,
        Duration::from_secs(1),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        failure.error,
        OneShotSamplingError::OutputLimit { .. }
    ));
    let endpoint = failure.endpoint.as_ref().unwrap();
    assert_eq!(endpoint.origin, server.uri());
    for marker in [
        "isolated-secret-key",
        "user-secret",
        "pass-secret",
        "query-secret",
        "header-secret",
    ] {
        assert!(!format!("{failure:?} {failure}").contains(marker));
    }
}

#[tokio::test]
async fn named_responses_error_events_use_provider_codes() {
    for (packet, expected) in [
        (
            r#"{"type":"error","code":"unsupported_parameter","param":"tool_choice"}"#,
            "unsupported",
        ),
        (
            r#"{"type":"error","code":"authentication_error","message":"prompt too long"}"#,
            "auth",
        ),
        (
            r#"{"type":"error","code":"context_window_exceeded"}"#,
            "overflow",
        ),
        (
            r#"{"type":"error","code":"request_too_large","message":"request too large"}"#,
            "ordinary",
        ),
        (
            r#"{"type":"error","code":"request_too_large","message":"prompt too long: request body exceeds 32 MiB"}"#,
            "ordinary",
        ),
        (
            r#"{"type":"error","code":"request_too_large","message":"prompt is too long: 12000 tokens > 8192 maximum"}"#,
            "overflow",
        ),
        (
            r#"{"type":"error","code":"invalid_request_error","message":"input exceeds the context window of 8192 tokens"}"#,
            "overflow",
        ),
        (
            r#"{"type":"error","code":"invalid_request_error","message":"the model has a context window of 8192 tokens"}"#,
            "ordinary",
        ),
        (
            r#"{"type":"error","code":"invalid_request_error","message":"maximum context length is documented"}"#,
            "ordinary",
        ),
    ] {
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::Responses, AuthScheme::None);
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(sse_events(&[("error", packet)])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let err = complete_once(
            shared_sampling_client(),
            &cfg,
            &named_request(&cfg),
            256,
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        match expected {
            "unsupported" => assert!(matches!(
                err.error,
                OneShotSamplingError::StructuredResponse {
                    failure: sampler::StructuredResponseFailure::ExplicitUnsupported
                }
            )),
            "auth" => assert!(
                matches!(err.error,OneShotSamplingError::Sampling(SamplingError::Stream{error_code:Some(ref code),..}) if code=="authentication_error")
            ),
            "overflow" => assert!(matches!(
                err.error,
                OneShotSamplingError::Sampling(SamplingError::ContextOverflow(_))
            )),
            "ordinary" => assert!(matches!(
                err.error,
                OneShotSamplingError::Sampling(SamplingError::Stream { .. })
            )),
            _ => unreachable!(),
        }
        assert_eq!(
            err.context_headroom,
            if expected == "overflow" {
                sampler::ContextHeadroomEvidence::Insufficient
            } else {
                sampler::ContextHeadroomEvidence::Sufficient
            }
        );
    }
}

#[tokio::test]
async fn named_http_context_evidence_requires_an_explicit_model_overflow() {
    for (status, code, message, exceeded) in [
        (400, "exceed_context_size_error", "too many tokens", true),
        (413, "request_too_large", "request body too large", false),
        (413, "request_too_large", "prompt too long: request body exceeds 32 MiB", false),
        (413, "invalid_request_error", "prompt too long", false),
        (400, "request_too_large", "prompt is too long", false),
        (400, "invalid_request_error", "prompt is too long: 40 MiB request exceeds the 32 MiB limit", false),
        (413, "request_too_large", "prompt is too long: 12000 tokens > 8192 maximum", true),
        (413, "request_too_large", "request body exceeds 32 MiB; requested output: 12000 tokens > 8192 maximum", false),
        (413, "context_window_exceeded", "request body exceeds 32 MiB", true),
        (400, "invalid_request_error", "maximum context length is 8192", false),
        (400, "invalid_request_error", "prompt exceeds the context window", true),
        (400, "invalid_request_error", "input exceeds the context window of 8192 tokens", true),
        (400, "invalid_request_error", "Prompt exceeds the context window of 8,192 tokens.", true),
        (400, "invalid_request_error", "input exceeds the context window of 8192 bytes", false),
        (400, "invalid_request_error", "input exceeds the context window of 8192 tokens only in the documented example", false),
        (400, "invalid_request_error", "input exceeds the context window of 8,,192 tokens", false),
        (400, "prompt_too_long", "invalid request", true),
        (400, "invalid_request_error", "This model's maximum context length is 8192 tokens. However, your messages resulted in 12000 tokens.", true),
    ] {
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::Responses, AuthScheme::None);
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!({"error":{"code":code,"message":message}}))).expect(1).mount(&server).await;
        let err = complete_once(shared_sampling_client(),&cfg,&named_request(&cfg),256,Duration::from_secs(2),&CancellationToken::new()).await.unwrap_err();
        assert_eq!(err.context_headroom == sampler::ContextHeadroomEvidence::Insufficient, exceeded, "{code}: {message}");
        let OneShotSamplingError::Sampling(source) = err.error else {panic!("{err:?}")};
        assert_eq!(source.is_context_overflow_hint(), exceeded);
        if !exceeded {
            assert!(matches!(source, SamplingError::Api {status: actual,..} if actual==status));
            assert_eq!(err.context_headroom, sampler::ContextHeadroomEvidence::Sufficient);
        }
    }
}

#[tokio::test]
async fn named_completed_response_without_prior_id_must_echo_the_closed_item() {
    let added = r#"{"output_index":0,"item":{"type":"function_call","id":"i","call_id":"c","name":"decision","arguments":""}}"#;
    let args = r#"{"output_index":0,"item_id":"i","arguments":"{}"}"#;
    let item = serde_json::json!({"type":"function_call","id":"i","call_id":"c","name":"decision","arguments":"{}"});
    let done = serde_json::json!({"output_index":0,"item":item}).to_string();
    for case in ["match", "missing", "different"] {
        let mut response = serde_json::json!({"id":"r","status":"completed","end_turn":false});
        if case != "missing" {
            response["output"] = serde_json::json!([item]);
            if case == "different" {
                response["output"][0]["id"] = "other".into();
            }
        }
        let terminal = serde_json::json!({"response":response}).to_string();
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::Responses, AuthScheme::None);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_events(&[
                ("response.output_item.added", added),
                ("response.function_call_arguments.done", args),
                ("response.output_item.done", &done),
                ("response.completed", &terminal),
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let result = complete_once(
            shared_sampling_client(),
            &cfg,
            &named_request(&cfg),
            256,
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.is_ok(), case == "match", "{case}: {result:?}");
    }
}

#[tokio::test]
async fn named_http_auth_codes_precede_context_text() {
    for (status, code) in [
        (400, "authentication_error"),
        (400, "invalid_api_key"),
        (422, "permission_denied"),
    ] {
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({
                    "error": {"code": code, "message": "prompt too long"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let failure = complete_once(
            shared_sampling_client(),
            &cfg,
            &named_request(&cfg),
            256,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(failure.error, OneShotSamplingError::Sampling(SamplingError::Auth { status: actual, .. }) if actual == status),
            "{failure:?}"
        );
        assert_eq!(
            failure.context_headroom,
            sampler::ContextHeadroomEvidence::Sufficient
        );
        assert_eq!(failure.endpoint.unwrap().origin, server.uri());
    }
}

#[tokio::test]
async fn named_sse_validates_wire_utf8_before_decoding_json() {
    let call = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{
        "name":"decision","arguments":r#"{"thinking":"WIRE_CHAR"}"#}}]},"finish_reason":"tool_calls"}]});
    let text =
        serde_json::json!({"choices":[{"delta":{"content":"WIRE_CHAR"},"finish_reason":"stop"}]});
    for (named, valid, eof) in [
        (true, false, false),
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
        let packet = if named { &call } else { &text };
        let mut bytes = format!("data: {packet}").into_bytes();
        let position = bytes
            .windows(9)
            .position(|word| word == b"WIRE_CHAR")
            .unwrap();
        let replacement: &[u8] = if valid { "�".as_bytes() } else { &[0xff] };
        bytes.splice(position..position + 9, replacement.iter().copied());
        if !eof {
            bytes.extend_from_slice(b"\n\ndata: [DONE]\n\n");
        }
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(bytes, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let request = if named {
            named_request(&cfg)
        } else {
            request_for(cfg.provider_scope.clone(), "title", Temperature::ZERO)
        };
        let result = complete_once(
            shared_sampling_client(),
            &cfg,
            &request,
            256,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        if named && !valid {
            let failure = result.unwrap_err();
            assert!(
                matches!(
                    failure.error,
                    OneShotSamplingError::StructuredResponse {
                        failure: sampler::StructuredResponseFailure::ContractViolation
                    }
                ),
                "{failure:?}"
            );
            assert_eq!(failure.endpoint.unwrap().origin, server.uri());
        } else if named {
            assert_eq!(
                result.unwrap().response.tool_calls()[0].arguments,
                r#"{"thinking":"�"}"#
            );
        } else {
            assert_eq!(result.unwrap().response.text(), "�");
        }
    }
}

#[tokio::test]
async fn named_chat_allows_empty_tool_deltas_around_one_call() {
    let call = serde_json::json!({"index":0,"id":"c","type":"function","function":{"name":"decision","arguments":"{}"}});
    for (calls, succeeds) in [
        (serde_json::json!([call]), true),
        (serde_json::json!([]), false),
        (serde_json::json!([call, call]), false),
    ] {
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
        let start = serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[]},"finish_reason":null}]});
        let middle = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":null}]});
        let end = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[]},"finish_reason":"tool_calls"}]});
        let body = format!("data: {start}\n\ndata: {middle}\n\ndata: {end}\n\ndata: [DONE]\n\n");
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let result = complete_once(
            shared_sampling_client(),
            &cfg,
            &named_request(&cfg),
            256,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.is_ok(), succeeds, "{result:?}");
        if let Ok(completion) = result {
            assert_eq!(completion.response.tool_calls().len(), 1);
            assert_eq!(completion.response.tool_calls()[0].arguments, "{}");
        }
    }
}

#[tokio::test]
async fn one_shot_preserves_gateway_diagnostics_and_ignores_echo_only_overflow() {
    for (status, body, overflow) in [
        (400, r#"{"msg":"prompt too long"}"#, true),
        (400, r#"{"request":{"input":"prompt too long"}}"#, false),
        (
            400,
            r#"{"error":{"message":"invalid argument"},"request":{"input":"context window\u0020exceeded"}}"#,
            false,
        ),
        (
            400,
            r#"{"error":{"message":"context window\u0020exceeded"}}"#,
            true,
        ),
        (413, "payload too large", false),
    ] {
        let server = start_mock_server().await;
        let cfg = config_for(&server, ApiBackend::ChatCompletions, AuthScheme::None);
        let req = request_for(cfg.provider_scope.clone(), "hi", Temperature::ZERO);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let err = complete_once(
            shared_sampling_client(),
            &cfg,
            &req,
            64,
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        let OneShotSamplingError::Sampling(source) = err.error else {
            panic!("{err:?}")
        };
        assert_eq!(source.is_context_overflow_hint(), overflow, "{source:?}");
        assert!(
            matches!(source,SamplingError::Api{status:actual,ref message,..} if actual==status && !message.trim().is_empty()),
            "{source:?}"
        );
    }
}
