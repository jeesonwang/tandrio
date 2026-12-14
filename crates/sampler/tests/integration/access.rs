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
#[tokio::test]
async fn fix1_immediate_turn_waits_for_gated_discovery_and_reuses_resolved_budget() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 2).await;
    let (url, entered, release, gate) = gated_models(serde_json::json!({"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]})).await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    let handle = SamplerHandle::spawn_with_access(cfg.clone(), Source::new(cfg));
    let permit = handle.begin_turn().unwrap(); // no yield since spawn
    let mut events = handle.subscribe();
    handle
        .submit_with_permit(
            "before-ready".into(),
            request(permit.scope().clone()),
            &permit,
        )
        .unwrap();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    sleep(Duration::from_millis(25)).await;
    let early_posts = server.received_requests().await.unwrap().len();
    release.send(()).unwrap();
    gate.await.unwrap();
    terminal(&mut events).await;
    completed(&handle, &permit, "after-ready-same-turn").await;
    assert_eq!(
        early_posts, 0,
        "first POST must wait for matching discovery"
    );
    assert_eq!(
        post_limits(&server.received_requests().await.unwrap()),
        vec![2048, 2048]
    );
    assert_eq!(handle.max_completion_tokens(), 2048);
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
        assert_eq!(*windows.borrow(), expected);
        assert_eq!(
            post_limits(&server.received_requests().await.unwrap()),
            vec![expected.1 as u64]
        );
    }
}

#[tokio::test]
async fn fix1_native_immediate_submit_uses_same_gated_budget() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
    let (url,entered,release,gate) = gated_models(serde_json::json!({"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]})).await;
    let mut cfg = config(&server);
    cfg.model_discovery = true;
    cfg.models_url = Some(url);
    cfg.context_window_overridden = false;
    cfg.max_completion_tokens_overridden = false;
    let scope = cfg.provider_scope.clone();
    let handle = SamplerHandle::spawn(cfg);
    let mut events = handle.subscribe();
    handle.submit("native-gated".into(), request(scope));
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    sleep(Duration::from_millis(25)).await;
    let early = server.received_requests().await.unwrap().len();
    release.send(()).unwrap();
    gate.await.unwrap();
    terminal(&mut events).await;
    assert_eq!(early, 0);
    assert_eq!(
        post_limits(&server.received_requests().await.unwrap()),
        vec![2048]
    );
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
    let source = Source::new(cfg.clone());
    let handle = SamplerHandle::spawn_with_access(cfg, source.clone());
    let old = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    handle
        .submit_with_permit("old-waiting".into(), request(old.scope().clone()), &old)
        .unwrap();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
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
    release.send(()).unwrap();
    gate.await.unwrap();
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
    completed(&handle, &old, "old-tool-followup").await;
    assert_eq!(
        post_limits(&old_server.received_requests().await.unwrap()),
        vec![2048, 2048]
    );
    assert_eq!(
        post_limits(&new_server.received_requests().await.unwrap()),
        vec![3072]
    );
    assert_eq!(
        (handle.context_window(), handle.max_completion_tokens()),
        (96000, 3072)
    );
}

#[tokio::test]
async fn fix1_window_wait_has_bounded_fallback_and_drops_source_tasks() {
    let server = MockServer::start().await;
    mock_generation(&server, "isolated-test-key", 1).await;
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
    handle
        .submit_with_permit(
            "bounded-fallback".into(),
            request(permit.scope().clone()),
            &permit,
        )
        .unwrap();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(4), terminal(&mut events))
        .await
        .unwrap();
    assert_eq!(
        post_limits(&server.received_requests().await.unwrap()),
        vec![8192]
    );
    drop(permit);
    drop(handle);
    drop(source);
    timeout(Duration::from_secs(1), async {
        while weak.upgrade().is_some() {
            sleep(Duration::from_millis(5)).await;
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
    handle
        .submit_with_permit(
            "cancel-window".into(),
            request(permit.scope().clone()),
            &permit,
        )
        .unwrap();
    timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    handle.cancel("cancel-window");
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
            sleep(Duration::from_millis(5)).await;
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

async fn twice_gated_models() -> (
    String,
    tokio::sync::mpsc::Receiver<usize>,
    Arc<tokio::sync::Semaphore>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/models", listener.local_addr().unwrap());
    let (entered_tx, entered) = tokio::sync::mpsc::channel(2);
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let signal = release.clone();
    let task = tokio::spawn(async move {
        let mut handlers = Vec::new();
        for ordinal in 1..=2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let entered = entered_tx.clone();
            let signal = signal.clone();
            handlers.push(tokio::spawn(async move {
                let mut bytes=Vec::new(); let mut chunk=[0;1024];
                while !bytes.windows(4).any(|w|w==b"\r\n\r\n") {
                    let n=stream.read(&mut chunk).await.unwrap(); if n==0{return;}
                    bytes.extend_from_slice(&chunk[..n]); assert!(bytes.len()<16384);
                }
                assert!(bytes.starts_with(b"GET /models "));
                entered.send(ordinal).await.unwrap();
                signal.acquire().await.unwrap().forget();
                let body=r#"{"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]}"#;
                let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
                let _=stream.write_all(response.as_bytes()).await;
            }));
        }
        for task in handlers {
            task.await.unwrap();
        }
    });
    (url, entered, release, task)
}

#[tokio::test]
async fn fix2_cancelled_leader_preserves_next_turn_and_wakes_existing_waiter() {
    for existing_waiter in [false, true] {
        let server = MockServer::start().await;
        mock_generation(&server, "isolated-test-key", 1).await;
        let cached = config(&server);
        let mut initial = cached.clone();
        initial.max_completion_tokens = 4096;
        let source = Source::new(initial);
        let weak = Arc::downgrade(&source);
        let handle = SamplerHandle::spawn_with_access(cached, source.clone());
        timeout(Duration::from_secs(2), async {
            while handle.max_completion_tokens() != 4096 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let (url, mut entered, release, gate) = twice_gated_models().await;
        let mut rotated = config(&server);
        rotated.model_discovery = true;
        rotated.models_url = Some(url);
        rotated.context_window_overridden = false;
        rotated.max_completion_tokens_overridden = false;
        *source.state.lock().unwrap() = Some((2, rotated));
        let first = handle.begin_turn().unwrap();
        let mut events = handle.subscribe();
        handle
            .submit_with_permit(
                "cancel-leader".into(),
                request(first.scope().clone()),
                &first,
            )
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), entered.recv())
                .await
                .unwrap(),
            Some(1)
        );
        let mut next = None;
        if existing_waiter {
            let permit = handle.begin_turn().unwrap();
            handle
                .submit_with_permit("next-turn".into(), request(permit.scope().clone()), &permit)
                .unwrap();
            next = Some(permit);
            sleep(Duration::from_millis(10)).await;
        }
        handle.cancel("cancel-leader");
        loop {
            match timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                SamplingEvent::Error {
                    request_id,
                    error: sampler::SamplingError::Cancelled,
                } if request_id == "cancel-leader" => break,
                _ => {}
            }
        }
        drop(first);
        if next.is_none() {
            let permit = handle.begin_turn().unwrap();
            handle
                .submit_with_permit("next-turn".into(), request(permit.scope().clone()), &permit)
                .unwrap();
            next = Some(permit);
        }
        let second = timeout(Duration::from_millis(1500), entered.recv()).await;
        let early_posts = server.received_requests().await.unwrap().len();
        release.add_permits(2);
        if second.is_ok() {
            gate.await.unwrap();
        } else {
            gate.abort();
        }
        terminal(&mut events).await;
        assert_eq!(
            post_limits(&server.received_requests().await.unwrap()),
            vec![2048],
            "cancelled leader must not cache 8192 fallback"
        );
        assert_eq!(early_posts, 0);
        assert_eq!(second.unwrap(), Some(2));
        drop(next);
        drop(handle);
        drop(source);
        timeout(Duration::from_secs(1), async {
            while weak.upgrade().is_some() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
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
