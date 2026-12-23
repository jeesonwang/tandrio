use protocol::{ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ProviderScope};
use sampler::{
    SamplerConfig, SamplerHandle, SamplingAccess, SamplingAccessError, SamplingAuthority,
    SamplingEvent, SamplingOwner, SamplingPermit,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
fn config(server: &MockServer) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: Some("isolated-test-key".into()),
        model: "m".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![],
        context_window: 256000,
        context_window_overridden: true,
        max_completion_tokens: 8192,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "configured-provider", "m"),
    }
}
fn request(scope: ProviderScope) -> ConversationRequest {
    ConversationRequest::new(scope, vec![ConversationItem::user("hi")], vec![])
}
async fn completed(handle: &SamplerHandle, permit: &SamplingPermit, id: &str) {
    let mut events = handle.subscribe();
    handle
        .submit_with_permit(id.into(), request(permit.scope().clone()), permit)
        .unwrap();
    loop {
        match timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Completed { .. } => return,
            SamplingEvent::Error { error, .. } => panic!("sampling failed: {error}"),
            _ => {}
        }
    }
}
async fn mock_generation(server: &MockServer, key: &str, count: u64) {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", format!("Bearer {key}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(count)
        .mount(server)
        .await;
}
async fn seen(server: &MockServer, count: usize) {
    timeout(Duration::from_secs(3), async {
        loop {
            if server.received_requests().await.unwrap().len() >= count {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn revoked_spawn_and_untyped_submit_cannot_send_http() {
    let server = MockServer::start().await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.context_window_overridden = false;
    let source = Source::new(cfg.clone());
    source.revoke();
    let handle = SamplerHandle::spawn_with_access(cfg.clone(), source.clone());
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    let mut events = handle.subscribe();
    handle.submit("bypass".into(), request(cfg.provider_scope));
    loop {
        match timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Error { .. } => break,
            SamplingEvent::Completed { .. } => panic!("unguarded request completed"),
            _ => {}
        }
    }
    sleep(Duration::from_millis(80)).await;
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn old_turn_keeps_real_credential_snapshot_after_revoke_and_rotation() {
    let old_server = MockServer::start().await;
    let new_server = MockServer::start().await;
    mock_generation(&old_server, "isolated-test-key", 2).await;
    let cfg = config(&old_server);
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let permit = handle.begin_turn().unwrap();
    completed(&handle, &permit, "first").await;
    let mut replacement = config(&new_server);
    replacement.api_key = Some("rotated-test-key".into());
    *source.state.lock().unwrap() = Some((2, replacement));
    source.revoke();
    completed(&handle, &permit, "tool-followup").await;
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert!(new_server.received_requests().await.unwrap().is_empty());
    old_server.verify().await;
    assert!(!format!("{permit:?}").contains("isolated-test-key"));
}

#[tokio::test]
async fn permit_is_bound_to_connection_provider_and_individual_handle() {
    let server = MockServer::start().await;
    let cfg = config(&server);
    let source = Source::new(cfg.clone());
    let root = SamplerHandle::spawn_with_access(cfg.clone(), source.clone());
    let child = SamplerHandle::spawn_with_access(cfg.clone(), source.clone());
    let other = SamplerHandle::spawn_with_access(cfg.clone(), Source::new(cfg.clone()));
    let permit = root.begin_turn().unwrap();
    for target in [&child, &other] {
        assert!(target
            .submit_with_permit(
                "wrong-owner".into(),
                request(cfg.provider_scope.clone()),
                &permit
            )
            .is_err());
    }
    let mut wrong = cfg.provider_scope.clone();
    wrong.provider_id = "another-provider".into();
    assert!(root
        .submit_with_permit("wrong-scope".into(), request(wrong), &permit)
        .is_err());
    // A source-issued unbound token cannot be used as an arbitrary child/root turn.
    let unbound = source.begin_turn(&cfg.provider_scope).unwrap();
    assert!(root
        .submit_with_permit("unbound".into(), request(cfg.provider_scope), &unbound)
        .is_err());
    sleep(Duration::from_millis(50)).await;
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_discovery_result_and_endpoint_refresh_do_not_publish_or_send() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(250))
                .set_body_json(serde_json::json!({"data":[{"id":"m", "context_window":64000}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.context_window_overridden = false;
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    seen(&server, 1).await;
    source.revoke();
    sleep(Duration::from_millis(350)).await;
    // No endpoint generation change: only auth revocation can reject this reply.
    assert_eq!(handle.context_window(), 256000);
    let endpoint = handle.current_endpoint();
    handle.update_endpoint(endpoint).unwrap();
    sleep(Duration::from_millis(80)).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn new_turn_uses_reloaded_endpoint_without_changing_existing_turn() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mock_generation(&first, "isolated-test-key", 1).await;
    mock_generation(&second, "rotated-test-key", 1).await;
    let cfg = config(&first);
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let old = handle.begin_turn().unwrap();
    let mut replacement = config(&second);
    replacement.api_key = Some("rotated-test-key".into());
    *source.state.lock().unwrap() = Some((2, replacement));
    let new = handle.begin_turn().unwrap();
    assert_eq!(old.auth_generation(), 1);
    assert_eq!(new.auth_generation(), 2);
    completed(&handle, &old, "old").await;
    completed(&handle, &new, "new").await;
    first.verify().await;
    second.verify().await;
}

#[tokio::test]
async fn request_model_cannot_escape_permit_scope() {
    let server = MockServer::start().await;
    let cfg = config(&server);
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source);
    let permit = handle.begin_turn().unwrap();
    let mut forged = request(permit.scope().clone());
    forged.model = "another-model".into();
    assert_eq!(
        handle.submit_with_permit("forged-model".into(), forged, &permit),
        Err(SamplingAccessError::ScopeMismatch)
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn native_submit_retains_unguarded_behavior() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let cfg = config(&server);
    let scope = cfg.provider_scope.clone();
    let handle = SamplerHandle::spawn(cfg);
    let mut events = handle.subscribe();
    handle.submit("native".into(), request(scope));
    loop {
        match timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Completed { .. } => break,
            SamplingEvent::Error { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
    server.verify().await;
}

#[tokio::test]
async fn already_started_turn_may_retry_after_revoke() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let cfg = config(&server);
    let source = Source::new(cfg.clone());
    let revoker = source.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                revoker.revoke();
                ResponseTemplate::new(503).set_body_string("temporarily unavailable")
            } else {
                ResponseTemplate::new(200).set_body_string("data: [DONE]\n\n")
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let permit = handle.begin_turn().unwrap();
    completed(&handle, &permit, "retry").await;
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_provider_switch_keeps_new_identity_and_old_turn_snapshot() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mock_generation(&first, "isolated-test-key", 1).await;
    mock_generation(&second, "rotated-test-key", 1).await;
    let cfg = config(&first);
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let old = handle.begin_turn().unwrap();
    let mut replacement = config(&second);
    replacement.api_key = Some("rotated-test-key".into());
    replacement.provider_scope.provider_id = "new-configured-provider".into();
    let native = SamplerHandle::spawn(replacement.clone());
    handle
        .update_endpoint_scoped(
            native.current_endpoint(),
            replacement.provider_scope.clone(),
        )
        .unwrap();
    *source.state.lock().unwrap() = Some((2, replacement));
    let new = handle.begin_turn().unwrap();
    assert_eq!(new.scope().provider_id, "new-configured-provider");
    completed(&handle, &old, "old-provider").await;
    completed(&handle, &new, "new-provider").await;
    first.verify().await;
    second.verify().await;
}

#[tokio::test]
async fn authorized_discovery_uses_source_snapshot_instead_of_cached_handle_secrets() {
    let stale = MockServer::start().await;
    let actual = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer reloaded-discovery-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data":[{"id":"m", "context_window":64000, "max_completion_tokens":2048}]})),
        )
        .expect(1)
        .mount(&actual)
        .await;
    let mut cached = config(&stale);
    cached.model_discovery = true;
    cached.context_window_overridden = false;
    let mut real = config(&actual);
    real.model_discovery = true;
    real.context_window_overridden = false;
    real.max_completion_tokens_overridden = false;
    real.api_key = Some("reloaded-discovery-key".into());
    let source = Source::new(real);
    let handle = SamplerHandle::spawn_with_access(cached, source);
    timeout(Duration::from_secs(2), async {
        loop {
            if handle.context_window() == 64000 {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(stale.received_requests().await.unwrap().is_empty());
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"max_completion_tokens":2048}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string("data: [DONE]\n\n"))
        .expect(1)
        .mount(&actual)
        .await;
    let permit = handle.begin_turn().unwrap();
    completed(&handle, &permit, "discovered-window").await;
    actual.verify().await;
}

async fn gated_models(
    body: serde_json::Value,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/models", listener.local_addr().unwrap());
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0; 1024];
        while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            bytes.extend_from_slice(&chunk[..n]);
            assert!(bytes.len() < 16384);
        }
        let _ = entered_tx.send(());
        let _ = release_rx.await;
        let json = body.to_string();
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", json.len(), json);
        let _ = stream.write_all(response.as_bytes()).await;
    });
    (url, entered, release, task)
}
async fn cached_then_gated_models(
    first_body: serde_json::Value,
    second_body: serde_json::Value,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/models", listener.local_addr().unwrap());
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut entered_tx = Some(entered_tx);
        let mut release_rx = Some(release_rx);
        for (idx, body) in [first_body, second_body].into_iter().enumerate() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 1024];
            while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    return;
                }
                bytes.extend_from_slice(&chunk[..n]);
                assert!(bytes.len() < 16384);
            }
            if idx == 1 {
                if let Some(tx) = entered_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.take() {
                    let _ = rx.await;
                }
            }
            let json = body.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                json.len(),
                json
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (url, entered, release, task)
}
async fn gated_models_with_eof(
    body: serde_json::Value,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/models", listener.local_addr().unwrap());
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (eof_tx, eof) = tokio::sync::oneshot::channel();
    let (release, mut release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0; 1024];
        while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                let _ = eof_tx.send(());
                return;
            }
            bytes.extend_from_slice(&chunk[..n]);
            assert!(bytes.len() < 16384);
        }
        let _ = entered_tx.send(());
        tokio::select! {
            _ = &mut release_rx => {
                let json = body.to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", json.len(), json);
                let _ = stream.write_all(response.as_bytes()).await;
            }
            read = stream.read(&mut chunk) => {
                if matches!(read, Ok(0) | Err(_)) {
                    let _ = eof_tx.send(());
                }
            }
        }
    });
    (url, entered, eof, release, task)
}
async fn terminal(events: &mut tokio::sync::broadcast::Receiver<SamplingEvent>) {
    loop {
        match timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Completed { .. } => return,
            SamplingEvent::Error { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
}
fn post_limits(requests: &[wiremock::Request]) -> Vec<u64> {
    requests
        .iter()
        .filter(|r| r.method == "POST")
        .map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["max_completion_tokens"]
                .as_u64()
                .unwrap()
        })
        .collect()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix1_immediate_turn_waits_for_gated_discovery_and_reuses_resolved_budget() {
    for cached_first in [false, true] {
        let server = MockServer::start().await;
        mock_generation(&server, "isolated-test-key", 2).await;
        let second_body = serde_json::json!({"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]});
        let (url, entered, release, gate) = if cached_first {
            cached_then_gated_models(
                serde_json::json!({"data":[{"id":"m","context_window":128000}]}),
                second_body,
            )
            .await
        } else {
            gated_models(second_body).await
        };
        let mut cfg = config(&server);
        cfg.model_discovery = true;
        cfg.models_url = Some(url);
        cfg.context_window_overridden = false;
        cfg.max_completion_tokens_overridden = false;
        let initial_cap = cfg.max_completion_tokens;
        let handle = SamplerHandle::spawn_with_access(cfg.clone(), Source::new(cfg));
        let mut events = handle.subscribe();
        let mut windows = handle.model_windows();
        let permit = handle.begin_turn().unwrap();
        let expected_before = if cached_first {
            timeout(
                Duration::from_secs(2),
                windows.wait_for(|w| w.known() == Some(128000)),
            )
            .await
            .unwrap()
            .unwrap();
            handle.apply_prompt_cache_switch(false).await.unwrap();
            Some(128000)
        } else {
            None
        };
        timeout(Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        let first = handle.bind_guarded_attempt(&permit).await.unwrap();
        assert_eq!(first.known(), expected_before);
        assert_eq!(first.max_output, initial_cap);
        release.send(()).unwrap();
        gate.await.unwrap();
        timeout(
            Duration::from_secs(2),
            windows.wait_for(|w| w.known() == Some(64000) && w.max_completion_tokens == 2048),
        )
        .await
        .unwrap()
        .unwrap();
        let next = handle.bind_guarded_attempt(&permit).await.unwrap();
        assert_eq!(next.known(), Some(64000));
        assert_eq!(next.max_output, 2048);
        handle
            .submit_guarded_attempt(
                &permit,
                &first,
                "before-ready".into(),
                request(permit.replay_scope().clone()).into(),
                None,
            )
            .unwrap();
        terminal(&mut events).await;
        handle
            .submit_guarded_attempt(
                &permit,
                &next,
                "after-ready-same-turn".into(),
                request(permit.replay_scope().clone()).into(),
                None,
            )
            .unwrap();
        terminal(&mut events).await;
        assert_eq!(
            post_limits(&server.received_requests().await.unwrap()),
            vec![u64::from(initial_cap), 2048]
        );
        assert_eq!(handle.known_context_window(), Some(64000));
        server.verify().await;
    }
}
#[tokio::test]
async fn fix1_explicit_source_windows_match_runtime_watch_and_post_symmetrically() {
    for explicit_context in [false, true] {
        let server = MockServer::start().await;
        mock_generation(&server, "isolated-test-key", 1).await;
        Mock::given(method("GET")).and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":"m","context_window":64000,"max_completion_tokens":4096}]})))
            .expect(1).mount(&server).await;
        let mut cached = config(&server);
        cached.model_discovery = true;
        cached.context_window_overridden = explicit_context;
        cached.max_completion_tokens_overridden = !explicit_context;
        let mut actual = cached.clone();
        actual.context_window = 96000;
        actual.max_completion_tokens = 2048;
        let handle = SamplerHandle::spawn_with_access(cached, Source::new(actual));
        let mut windows = handle.model_windows();
        timeout(Duration::from_secs(2), windows.changed())
            .await
            .unwrap()
            .unwrap();
        let expected = if explicit_context {
            (96000, 4096)
        } else {
            (64000, 2048)
        };
        let permit = handle.begin_turn().unwrap();
        completed(&handle, &permit, "explicit-source").await;
        assert_eq!(
            (handle.context_window(), handle.max_completion_tokens()),
            expected
        );
        assert_eq!(
            (
                windows.borrow().context_window,
                windows.borrow().max_completion_tokens
            ),
            expected
        );
        assert!(windows.borrow().context_window_known);
        assert_eq!(windows.borrow().known(), Some(expected.0));
        assert_eq!(
            post_limits(&server.received_requests().await.unwrap()),
            vec![expected.1 as u64]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix1_native_immediate_submit_uses_same_gated_budget() {
    for cached_first in [false, true] {
        let server = MockServer::start().await;
        mock_generation(&server, "isolated-test-key", 2).await;
        let second_body = serde_json::json!({"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]});
        let (url, entered, release, gate) = if cached_first {
            cached_then_gated_models(
                serde_json::json!({"data":[{"id":"m","context_window":128000}]}),
                second_body,
            )
            .await
        } else {
            gated_models(second_body).await
        };
        let mut cfg = config(&server);
        cfg.model_discovery = true;
        cfg.models_url = Some(url);
        cfg.context_window_overridden = false;
        cfg.max_completion_tokens_overridden = false;
        let initial_cap = cfg.max_completion_tokens;
        let scope = cfg.provider_scope.clone();
        let handle = SamplerHandle::spawn(cfg);
        let mut events = handle.subscribe();
        let mut windows = handle.model_windows();
        let expected_before = if cached_first {
            timeout(
                Duration::from_secs(2),
                windows.wait_for(|w| w.known() == Some(128000)),
            )
            .await
            .unwrap()
            .unwrap();
            handle.apply_prompt_cache_switch(false).await.unwrap();
            Some(128000)
        } else {
            None
        };
        timeout(Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        let first = handle.bind_native_turn().await.unwrap();
        assert_eq!(first.attempt().known(), expected_before);
        assert_eq!(first.attempt().max_output, initial_cap);
        release.send(()).unwrap();
        gate.await.unwrap();
        timeout(
            Duration::from_secs(2),
            windows.wait_for(|w| w.known() == Some(64000) && w.max_completion_tokens == 2048),
        )
        .await
        .unwrap()
        .unwrap();
        let next = handle.bind_native_turn().await.unwrap();
        assert_eq!(next.attempt().known(), Some(64000));
        assert_eq!(next.attempt().max_output, 2048);
        handle
            .submit_bound_turn(
                first,
                "native-gated".into(),
                request(scope.clone()).into(),
                None,
            )
            .unwrap();
        terminal(&mut events).await;
        handle
            .submit_bound_turn(
                next,
                "native-after-discovery".into(),
                request(scope).into(),
                None,
            )
            .unwrap();
        terminal(&mut events).await;
        assert_eq!(
            post_limits(&server.received_requests().await.unwrap()),
            vec![u64::from(initial_cap), 2048]
        );
        assert_eq!(handle.known_context_window(), Some(64000));
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix1_waiting_old_turn_survives_rotation_logout_without_new_discovery_or_runtime_pollution()
{
    let old_server = MockServer::start().await;
    let new_server = MockServer::start().await;
    mock_generation(&old_server, "isolated-test-key", 2).await;
    mock_generation(&new_server, "rotated-test-key", 1).await;
    let (url,entered,release,gate)=gated_models(serde_json::json!({"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]})).await;
    let mut cfg = config(&old_server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    let initial_cap = cfg.max_completion_tokens;
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let old = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    let mut windows = handle.model_windows();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    handle
        .submit_with_permit("old-waiting".into(), request(old.scope().clone()), &old)
        .unwrap();
    // Old turn finishes immediately without waiting for the blocked background GET.
    loop {
        match timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Completed { request_id, .. } if request_id == "old-waiting" => break,
            SamplingEvent::Error { request_id, error } if request_id == "old-waiting" => {
                panic!("{error}")
            }
            _ => {}
        }
    }
    let mut rotated = config(&new_server);
    rotated.api_key = Some("rotated-test-key".into());
    rotated.context_window = 96000;
    rotated.max_completion_tokens = 3072;
    *source.state.lock().unwrap() = Some((2, rotated.clone()));
    let native = SamplerHandle::spawn(rotated.clone());
    handle
        .update_endpoint_scoped(native.current_endpoint(), rotated.provider_scope.clone())
        .unwrap();
    let new = handle.begin_turn().unwrap();
    completed(&handle, &new, "new-generation").await;
    assert_eq!(
        (handle.context_window(), handle.max_completion_tokens()),
        (96000, 3072)
    );
    source.revoke();
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    let _ = windows.borrow_and_update();
    release.send(()).unwrap();
    gate.await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), windows.changed())
            .await
            .is_err(),
        "stale background discovery must not publish after rotation/revoke"
    );
    completed(&handle, &old, "old-tool-followup").await;
    assert_eq!(
        post_limits(&old_server.received_requests().await.unwrap()),
        vec![u64::from(initial_cap), u64::from(initial_cap)]
    );
    assert_eq!(
        post_limits(&new_server.received_requests().await.unwrap()),
        vec![3072]
    );
    assert_eq!(
        (handle.context_window(), handle.max_completion_tokens()),
        (96000, 3072)
    );
    old_server.verify().await;
    new_server.verify().await;
}

#[tokio::test]
async fn fix1_window_wait_has_bounded_fallback_and_drops_source_tasks() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let (url, entered, eof, release, gate) =
        gated_models_with_eof(serde_json::json!({"data":[]})).await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    let source = Source::new(cfg.clone());
    let weak = Arc::downgrade(&source);
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let permit = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    handle
        .submit_with_permit(
            "bounded-fallback".into(),
            request(permit.scope().clone()),
            &permit,
        )
        .unwrap();
    timeout(Duration::from_secs(2), terminal(&mut events))
        .await
        .unwrap();
    assert_eq!(
        post_limits(&server.received_requests().await.unwrap()),
        vec![8192]
    );
    // The background catalog GET still times out cleanly without holding requests.
    timeout(Duration::from_secs(4), eof).await.unwrap().unwrap();
    assert_eq!(handle.known_context_window(), None);
    drop(permit);
    drop(handle);
    drop(source);
    timeout(Duration::from_secs(1), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(release);
    gate.await.unwrap();
}

#[tokio::test]
async fn fix1_cancel_waiting_sample_then_drop_handle_retires_resolver() {
    let server = MockServer::start().await;
    let (url, entered, release, gate) = gated_models(serde_json::json!({"data":[]})).await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    let source = Source::new(cfg.clone());
    let weak = Arc::downgrade(&source);
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let permit = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    handle.cancel("cancel-window");
    handle
        .submit_with_permit(
            "cancel-window".into(),
            request(permit.scope().clone()),
            &permit,
        )
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SamplingEvent::Error {
            error: sampler::SamplingError::Cancelled,
            ..
        }
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(permit);
    drop(handle);
    drop(source);
    timeout(Duration::from_secs(1), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(release);
    gate.await.unwrap();
}

#[tokio::test]
async fn fix1_revoke_before_resolver_start_does_not_start_discovery_but_old_turn_finishes() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg.clone(), source.clone());
    let old = handle.begin_turn().unwrap();
    source.revoke(); // before any spawned resolver has run
    let child = SamplerHandle::spawn_with_access(cfg, source.clone());
    assert!(matches!(
        child.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert_eq!(
        child.submit_with_permit("child-borrow".into(), request(old.scope().clone()), &old),
        Err(SamplingAccessError::ExecutorMismatch)
    );
    completed(&handle, &old, "old-authorized-turn").await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
}

#[tokio::test]
async fn fix2_cancelled_leader_preserves_next_turn_and_wakes_existing_waiter() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let cached = config(&server);
    let mut initial = cached.clone();
    initial.max_completion_tokens = 4096;
    let source = Source::new(initial);
    let weak = Arc::downgrade(&source);
    let handle = SamplerHandle::spawn_with_access(cached, source.clone());
    let mut windows = handle.model_windows();
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.max_completion_tokens == 4096),
    )
    .await
    .unwrap()
    .unwrap();
    let (url, entered, release, gate) = gated_models(serde_json::json!({
        "data": [{"id": "m", "context_window": 64000, "max_completion_tokens": 2048}]
    }))
    .await;
    let mut rotated = config(&server);
    rotated.model_discovery = true;
    rotated.models_url = Some(url);
    rotated.context_window_overridden = false;
    rotated.max_completion_tokens_overridden = false;
    *source.state.lock().unwrap() = Some((2, rotated));
    let first = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    handle.cancel("cancel-leader");
    handle
        .submit_with_permit(
            "cancel-leader".into(),
            request(first.scope().clone()),
            &first,
        )
        .unwrap();
    // Cancelling the sample does not stall background discovery or pollute gen 2.
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SamplingEvent::Error {
            request_id,
            error: sampler::SamplingError::Cancelled,
        } if request_id == "cancel-leader"
    ));
    drop(first);
    let next = handle.begin_turn().unwrap();
    let before_ready = handle.bind_guarded_attempt(&next).await.unwrap();
    assert_eq!(before_ready.known(), None);
    assert_eq!(before_ready.max_output, 8192);
    release.send(()).unwrap();
    gate.await.unwrap();
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(64000) && w.max_completion_tokens == 2048),
    )
    .await
    .unwrap()
    .unwrap();
    let after_ready = handle.bind_guarded_attempt(&next).await.unwrap();
    assert_eq!(after_ready.known(), Some(64000));
    assert_eq!(after_ready.max_output, 2048);
    handle
        .submit_guarded_attempt(
            &next,
            &after_ready,
            "next-turn".into(),
            request(next.replay_scope().clone()).into(),
            None,
        )
        .unwrap();
    terminal(&mut events).await;
    assert_eq!(
        post_limits(&server.received_requests().await.unwrap()),
        vec![2048],
        "cancelled sample must not cache fallback or block next turn"
    );
    drop(next);
    drop(handle);
    drop(source);
    timeout(Duration::from_secs(1), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn fallback_config(server: &MockServer) -> SamplerConfig {
    let mut cfg = config(server);
    cfg.api_backend = ApiBackend::Messages;
    cfg.provider_scope.backend = ApiBackend::Messages;
    cfg
}

async fn fallback_endpoint(reject_first: bool) -> MockServer {
    let server = MockServer::start().await;
    let reject = std::sync::atomic::AtomicBool::new(reject_first);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            if reject.swap(false, std::sync::atomic::Ordering::Relaxed) {
                ResponseTemplate::new(400).set_body_string("cache_control unsupported")
            } else {
                ResponseTemplate::new(200).set_body_string("event: message_stop\ndata: {}\n\n")
            }
        })
        .mount(&server)
        .await;
    server
}

async fn fallback_sent(server: &MockServer) -> Vec<bool> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| {
            r.body_json::<serde_json::Value>()
                .unwrap()
                .pointer("/messages/0/content/0/cache_control")
                .is_some()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_fallback_guarded_delayed_ready_keeps_submission_epoch() {
    let server = fallback_endpoint(true).await;
    let (url, entered, release, gate) = gated_models(serde_json::json!({"data":[]})).await;
    let mut cfg = fallback_config(&server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    let handle = SamplerHandle::spawn_with_access(cfg.clone(), Source::new(cfg));
    let permit = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    handle
        .submit_with_permit("waiting".into(), request(permit.scope().clone()), &permit)
        .unwrap();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    let mut endpoint = handle.current_endpoint();
    endpoint.model_discovery = false;
    handle
        .update_endpoint_scoped(endpoint, permit.scope().clone())
        .unwrap();
    release.send(()).unwrap();
    gate.await.unwrap();
    terminal(&mut events).await;
    completed(&handle, &permit, "after-update").await;
    assert_eq!(fallback_sent(&server).await, [true, false, true]);
}

struct EndpointSource(Arc<Source>);
impl SamplingAccess for EndpointSource {
    fn owner(&self) -> SamplingOwner {
        self.0.owner()
    }
    fn is_current(&self, permit: &SamplingPermit) -> bool {
        self.0.is_current(permit)
    }
    fn begin_turn(&self, _: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
        let state = self.0.state.lock().unwrap();
        let (generation, cfg) = state.as_ref().unwrap();
        self.0
            .authority
            .issue_for_endpoint(*generation, cfg.clone())
    }
}

#[tokio::test]
async fn pc_fallback_guarded_auth_and_replay_scope() {
    let first = fallback_endpoint(true).await;
    let second = fallback_endpoint(true).await;
    let cfg = fallback_config(&first);
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, Arc::new(EndpointSource(source.clone())));
    let mut events = handle.subscribe();
    for (i, (generation, server)) in [
        (1, &first),
        (1, &first),
        (1, &second),
        (1, &second),
        (2, &second),
    ]
    .into_iter()
    .enumerate()
    {
        *source.state.lock().unwrap() = Some((generation, fallback_config(server)));
        let permit = handle.begin_turn().unwrap();
        handle
            .submit_with_permit(
                format!("guard-{i}"),
                request(permit.replay_scope().clone()),
                &permit,
            )
            .unwrap();
        terminal(&mut events).await;
    }
    assert_eq!(fallback_sent(&first).await, [true, false, false]);
    assert_eq!(fallback_sent(&second).await, [true, false, false, true]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_handle_tracks_discovered_window_provenance_and_resets_on_endpoint_switch() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{
                "id": "m",
                "context_window": 256_000,
                "max_output_tokens": 4_096
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.context_window = 256_000;
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens = 8_192;
    cfg.max_completion_tokens_overridden = false;

    let handle = SamplerHandle::spawn_with_access(cfg.clone(), Source::new(cfg));
    timeout(Duration::from_secs(2), async {
        while handle.discovered_windows() != (Some(256_000), Some(4_096)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "guarded discovery must populate discovered_windows even when context_window == 256_000",
    );

    let mut switched = handle.current_endpoint();
    switched.base_url = "https://other.invalid/v1".into();
    switched.model = "other-model".into();
    switched.model_discovery = false;
    switched.context_window = 256_000;
    switched.context_window_overridden = false;
    switched.max_completion_tokens = 8_192;
    switched.max_completion_tokens_overridden = false;
    let reset_handle = handle.clone();
    tokio::task::spawn_blocking(move || reset_handle.update_endpoint(switched))
        .await
        .unwrap()
        .expect("endpoint switch");
    assert_eq!(handle.discovered_windows(), (None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_directory_never_renews_ttl_and_revoked_refresh_does_not_writeback() {
    struct SeededSource {
        authority: SamplingAuthority,
        state: Mutex<Option<(u64, SamplerConfig, sampler::DirectorySeed)>>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        refreshes: std::sync::atomic::AtomicUsize,
    }
    impl SamplingAccess for SeededSource {
        fn owner(&self) -> SamplingOwner {
            self.authority.owner()
        }
        fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
            let guard = self.state.lock().unwrap();
            let (gen, cfg, _) = guard.as_ref().ok_or(SamplingAccessError::AuthRequired)?;
            if &cfg.provider_scope != scope {
                return Err(SamplingAccessError::ScopeMismatch);
            }
            self.authority.issue(*gen, cfg.clone())
        }
        fn is_current(&self, permit: &SamplingPermit) -> bool {
            self.state
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(gen, cfg, _)| {
                    *gen == permit.auth_generation() && &cfg.provider_scope == permit.scope()
                })
        }
        fn directory_seed(&self, _scope: &ProviderScope) -> Option<sampler::DirectorySeed> {
            self.state
                .lock()
                .unwrap()
                .as_ref()
                .map(|(_, _, seed)| seed.clone())
        }
        fn refresh_directory<'a>(
            &'a self,
            _permit: &'a SamplingPermit,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<sampler::DiscoveredModel>, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.refreshes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.entered.notify_one();
                self.release.notified().await;
                Ok(vec![sampler::DiscoveredModel {
                    id: "m".into(),
                    context_window: Some(64_000),
                    max_completion_tokens: None,
                    card: sampler::WindowCard {
                        catalog: Some(64_000),
                        ..Default::default()
                    },
                }])
            })
        }
    }

    let server = MockServer::start().await;
    let mut cfg = config(&server);
    cfg.context_window = sampler::DEFAULT_CONTEXT_WINDOW;
    cfg.context_window_overridden = false;
    cfg.model_discovery = false;
    let observed_at = tokio::time::Instant::now()
        .checked_sub(Duration::from_millis(299_500))
        .expect("monotonic clock past 300s");
    let seed = sampler::DirectorySeed {
        auth_generation: 1,
        observed_at,
        cards: std::collections::BTreeMap::from([(
            "m".into(),
            sampler::WindowCard {
                catalog: Some(32_000),
                ..Default::default()
            },
        )]),
        refresh_allowed: true,
    };
    let source = Arc::new(SeededSource {
        authority: SamplingAuthority::new(),
        state: Mutex::new(Some((1, cfg.clone(), seed))),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        refreshes: std::sync::atomic::AtomicUsize::new(0),
    });
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    assert_eq!(handle.known_context_window(), Some(32_000));
    assert_eq!(handle.known_context_window(), Some(32_000));
    assert_eq!(
        source.refreshes.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    // Wait past the original 300s TTL; repeated reads must not have renewed it.
    sleep(Duration::from_millis(600)).await;
    assert_eq!(handle.known_context_window(), None);

    // Trigger refresh via a turn, revoke while refresh_directory is pending, and ensure no writeback.
    let permit = handle.begin_turn().unwrap();
    handle
        .submit_with_permit(
            "stale-refresh".into(),
            request(permit.scope().clone()),
            &permit,
        )
        .unwrap();
    timeout(Duration::from_secs(2), source.entered.notified())
        .await
        .unwrap();
    *source.state.lock().unwrap() = None;
    source.release.notify_one();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(handle.known_context_window(), None);
    assert_eq!(handle.context_window(), sampler::DEFAULT_CONTEXT_WINDOW);
    assert_eq!(
        source.refreshes.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn unknown_window_large_request_and_transport_retry_keep_cap() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503).set_body_string("temporarily unavailable")
            } else {
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                )
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let mut cfg = config(&server);
    cfg.model_discovery = false;
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens = 777;
    cfg.max_completion_tokens_overridden = true;
    let scope = cfg.provider_scope.clone();
    let handle = SamplerHandle::spawn(cfg);
    assert_eq!(handle.known_context_window(), None);
    let mut events = handle.subscribe();
    let binding = handle.bind_native_turn().await.unwrap();
    assert_eq!(binding.attempt().known(), None);
    assert_eq!(binding.attempt().max_output, 777);
    let large = ConversationRequest::new(
        scope,
        vec![ConversationItem::user("x".repeat(1_040_000))],
        vec![],
    );
    handle
        .submit_bound_turn(binding, "large-unknown".into(), large.into(), None)
        .unwrap();
    terminal(&mut events).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        post_limits(&server.received_requests().await.unwrap()),
        vec![777, 777]
    );
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_revoked_late_batch_dropped_and_window_only_writeback() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_clone = gets.clone();
    let (second_entered_tx, second_entered) = tokio::sync::oneshot::channel();
    let second_entered_tx = Arc::new(Mutex::new(Some(second_entered_tx)));
    let second_release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let second_release_clone = second_release.clone();

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = gets_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{
                        "id": "m",
                        "state": "not-loaded",
                        "loaded_context_length": null,
                        "context_window": 262144,
                        "max_completion_tokens": 2048,
                        "supports_parallel_tool_calls": true
                    }]
                }))
            } else {
                let tx = second_entered_tx.lock().unwrap().take();
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                let (lock, cv) = &*second_release_clone;
                let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                let _ = cv.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [
                        {
                            "id": "m",
                            "state": "loaded",
                            "loaded_context_length": 81920,
                            "context_window": 262144,
                            "max_completion_tokens": 4096,
                            "supports_parallel_tool_calls": false
                        },
                        {
                            "id": "B",
                            "context_window": 32000
                        }
                    ]
                }))
            }
        })
        .mount(&server)
        .await;

    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    cfg.parallel_tool_calls_overridden = false;
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    handle.enable_primary_recheck();

    let mut windows = handle.model_windows();
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(262144) && w.max_completion_tokens == 2048),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(handle.parallel_tool_calls(), Some(true));

    let permit = handle.begin_turn().unwrap();
    let attempt = handle.bind_guarded_attempt(&permit).await.unwrap();
    completed(&handle, &permit, "trigger-recheck").await;
    handle.note_primary_success(&attempt);

    timeout(Duration::from_secs(2), second_entered)
        .await
        .unwrap()
        .unwrap();
    // Revoke while the recheck batch is in flight; entire batch (including sibling B) must be dropped.
    source.revoke();
    {
        let (lock, cv) = &*second_release;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        *guard = true;
        cv.notify_all();
    }
    sleep(Duration::from_millis(120)).await;
    assert_eq!(handle.known_context_window(), Some(262144));
    assert_eq!(handle.max_completion_tokens(), 2048);
    assert_eq!(handle.parallel_tool_calls(), Some(true));
    let mut sibling_b = handle.current_endpoint();
    sibling_b.model = "B".into();
    assert!(
        !handle
            .preview_model_windows("configured-provider", &sibling_b)
            .context_window_known,
        "revoked recheck batch must drop sibling B as well"
    );
    assert_eq!(gets.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_cancelled_on_handle_drop() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = MockServer::start().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/models", listener.local_addr().unwrap());
    let (recheck_entered_tx, recheck_entered) = tokio::sync::oneshot::channel();
    let (recheck_eof_tx, recheck_eof) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        // Request 1: regular GET returns lazy catalog immediately.
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s1.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = r#"{"data":[{"id":"m","state":"not-loaded","loaded_context_length":null,"context_window":262144}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s1.write_all(resp.as_bytes()).await;

        // Request 2: recheck GET stalls until client drops the connection on handle drop.
        let (mut s2, _) = listener.accept().await.unwrap();
        buf.clear();
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s2.read(&mut chunk).await.unwrap();
            if n == 0 {
                let _ = recheck_eof_tx.send(());
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let _ = recheck_entered_tx.send(());
        loop {
            match s2.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    let _ = recheck_eof_tx.send(());
                    break;
                }
                Ok(_) => {}
            }
        }
    });

    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    let handle = SamplerHandle::spawn(cfg);
    handle.enable_primary_recheck();

    let mut windows = handle.model_windows();
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(262144)),
    )
    .await
    .unwrap()
    .unwrap();
    let binding = handle.bind_native_turn().await.unwrap();
    handle.note_primary_success(binding.attempt());

    timeout(Duration::from_secs(2), recheck_entered)
        .await
        .unwrap()
        .unwrap();
    drop(handle);
    timeout(Duration::from_secs(2), recheck_eof)
        .await
        .expect("dropping handle must cancel in-flight recheck GET")
        .unwrap();
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_valid_preserves_output_cap_and_parallel_and_bypasses_overlay_ready() {
    struct OverlaySource {
        authority: SamplingAuthority,
        state: Mutex<Option<(u64, SamplerConfig, sampler::DirectorySeed)>>,
        refreshes: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SamplingAccess for OverlaySource {
        fn owner(&self) -> SamplingOwner {
            self.authority.owner()
        }
        fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
            let guard = self.state.lock().unwrap();
            let (gen, cfg, _) = guard.as_ref().ok_or(SamplingAccessError::AuthRequired)?;
            if &cfg.provider_scope != scope {
                return Err(SamplingAccessError::ScopeMismatch);
            }
            self.authority.issue(*gen, cfg.clone())
        }
        fn is_current(&self, permit: &SamplingPermit) -> bool {
            self.state
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(gen, cfg, _)| {
                    *gen == permit.auth_generation() && &cfg.provider_scope == permit.scope()
                })
        }
        fn directory_seed(&self, _scope: &ProviderScope) -> Option<sampler::DirectorySeed> {
            self.state
                .lock()
                .unwrap()
                .as_ref()
                .map(|(_, _, seed)| seed.clone())
        }
        fn refresh_directory<'a>(
            &'a self,
            _permit: &'a SamplingPermit,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<sampler::DiscoveredModel>, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.refreshes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![sampler::DiscoveredModel {
                    id: "m".into(),
                    context_window: Some(81920),
                    max_completion_tokens: Some(4096),
                    card: sampler::WindowCard {
                        catalog: Some(262144),
                        runtime: Some(81920),
                        lazy: true,
                        unloaded: false,
                    },
                }])
            })
        }
    }

    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let mut cfg = config(&server);
    cfg.context_window = sampler::DEFAULT_CONTEXT_WINDOW;
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens = 2048;
    cfg.max_completion_tokens_overridden = false;
    cfg.parallel_tool_calls = Some(true);
    cfg.parallel_tool_calls_overridden = false;
    cfg.model_discovery = false;
    let seed = sampler::DirectorySeed {
        auth_generation: 1,
        observed_at: tokio::time::Instant::now(),
        cards: std::collections::BTreeMap::from([(
            "m".into(),
            sampler::WindowCard {
                catalog: Some(262144),
                runtime: None,
                lazy: true,
                unloaded: true,
            },
        )]),
        refresh_allowed: true,
    };
    let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let source = Arc::new(OverlaySource {
        authority: SamplingAuthority::new(),
        state: Mutex::new(Some((1, cfg.clone(), seed))),
        refreshes: refreshes.clone(),
    });
    let handle = SamplerHandle::spawn_with_access(cfg, source);
    handle.enable_primary_recheck();

    // Fresh overlay seed initially serves catalog 262144 without refreshing directory.
    assert_eq!(handle.known_context_window(), Some(262144));
    assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 0);

    let mut windows = handle.model_windows();
    let permit = handle.begin_turn().unwrap();
    let attempt = handle.bind_guarded_attempt(&permit).await.unwrap();
    completed(&handle, &permit, "overlay-first").await;
    handle.note_primary_success(&attempt);

    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(81920)),
    )
    .await
    .unwrap()
    .unwrap();
    // Recheck bypassed WindowResolution.ready via refresh_directory and left max_output / parallel untouched.
    assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(handle.max_completion_tokens(), 2048);
    assert_eq!(handle.parallel_tool_calls(), Some(true));

    // Repeated success does not re-recheck.
    handle.note_primary_success(&attempt);
    sleep(Duration::from_millis(80)).await;
    assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_unauthorized_startup_does_not_consume_slot() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_clone = gets.clone();
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = gets_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{
                        "id": "m",
                        "state": "not-loaded",
                        "loaded_context_length": null,
                        "context_window": 262144
                    }]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{
                        "id": "m",
                        "state": "loaded",
                        "loaded_context_length": 81920,
                        "context_window": 262144
                    }]
                }))
            }
        })
        .mount(&server)
        .await;

    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.context_window_overridden = false;
    let source = Source::new(cfg.clone());
    source.revoke();

    let handle = SamplerHandle::spawn_with_access(cfg.clone(), source.clone());
    handle.enable_primary_recheck();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(gets.load(Ordering::SeqCst), 0);

    // First valid auth arrives -> regular GET #1 runs on first turn, then primary success triggers GET #2.
    *source.state.lock().unwrap() = Some((1, cfg));
    let mut windows = handle.model_windows();
    let permit = handle.begin_turn().unwrap();
    let attempt = handle.bind_guarded_attempt(&permit).await.unwrap();
    completed(&handle, &permit, "after-auth").await;
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(262144)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gets.load(Ordering::SeqCst), 1);

    handle.note_primary_success(&attempt);
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(81920)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gets.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_sibling_b_keeps_quota_and_unknown_c_rechecks_independently() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_clone = gets.clone();
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = gets_clone.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{
                        "id": "A",
                        "state": "not-loaded",
                        "loaded_context_length": null,
                        "context_window": 262144
                    }]
                })),
                1 => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [
                        {
                            "id": "A",
                            "state": "loaded",
                            "loaded_context_length": 81920,
                            "context_window": 262144
                        },
                        {
                            "id": "B",
                            "state": "not-loaded",
                            "loaded_context_length": null,
                            "context_window": 32000
                        }
                    ]
                })),
                2 => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [
                        {
                            "id": "B",
                            "state": "not-loaded",
                            "loaded_context_length": null,
                            "context_window": 32000
                        }
                    ]
                })),
                3 => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [
                        {
                            "id": "B",
                            "state": "loaded",
                            "loaded_context_length": 16384,
                            "context_window": 32000
                        }
                    ]
                })),
                4 => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{
                        "id": "A",
                        "state": "loaded",
                        "loaded_context_length": 81920,
                        "context_window": 262144
                    }]
                })),
                5 => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": []
                })),
                _ => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{
                        "id": "C",
                        "context_window": 65536
                    }]
                })),
            }
        })
        .mount(&server)
        .await;

    let mut cfg = config(&server);
    cfg.model = "A".into();
    cfg.provider_scope.model = "A".into();
    cfg.model_discovery = true;
    cfg.context_window_overridden = false;
    let handle = SamplerHandle::spawn_named(cfg, "local".into());
    handle.enable_primary_recheck();

    let mut windows = handle.model_windows();
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(262144)),
    )
    .await
    .unwrap()
    .unwrap();
    let attempt_a = handle.bind_native_turn().await.unwrap();
    handle.note_primary_success(attempt_a.attempt());
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(81920)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gets.load(Ordering::SeqCst), 2);

    // Switch to B (present in A's recheck batch as lazy catalog 32000): B still keeps its quota.
    let mut ep_b = handle.current_endpoint();
    ep_b.model = "B".into();
    handle.update_endpoint_for_route(ep_b, "local").unwrap();
    timeout(Duration::from_secs(2), async {
        while gets.load(Ordering::SeqCst) < 3 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let attempt_b = handle.bind_native_turn().await.unwrap();
    handle.note_primary_success(attempt_b.attempt());
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(16384)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gets.load(Ordering::SeqCst), 4);

    // Switch back to A -> A must NOT re-recheck!
    let mut ep_a = handle.current_endpoint();
    ep_a.model = "A".into();
    handle.update_endpoint_for_route(ep_a, "local").unwrap();
    timeout(Duration::from_secs(2), async {
        while gets.load(Ordering::SeqCst) < 5 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let attempt_a2 = handle.bind_native_turn().await.unwrap();
    handle.note_primary_success(attempt_a2.attempt());
    // Also replay the stale old attempt_b key: must not consume anything.
    handle.note_primary_success(attempt_b.attempt());
    sleep(Duration::from_millis(80)).await;
    assert_eq!(gets.load(Ordering::SeqCst), 5);

    // Switch to unknown C -> C rechecks independently.
    let mut ep_c = handle.current_endpoint();
    ep_c.model = "C".into();
    handle.update_endpoint_for_route(ep_c, "local").unwrap();
    timeout(Duration::from_secs(2), async {
        while gets.load(Ordering::SeqCst) < 6 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Wait until regular GET for C finishes before noting primary success.
    sleep(Duration::from_millis(50)).await;
    let gets_before_c_recheck = gets.load(Ordering::SeqCst);
    let attempt_c = handle.bind_native_turn().await.unwrap();
    handle.note_primary_success(attempt_c.attempt());
    timeout(
        Duration::from_secs(2),
        windows.wait_for(|w| w.known() == Some(65536)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gets.load(Ordering::SeqCst), gets_before_c_recheck + 1);
}
