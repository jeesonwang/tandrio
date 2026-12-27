use super::*;
use protocol::{ContentBudget, ConversationItem, RequestBuilder, RequestPayload};
use tokio::sync::{broadcast, oneshot, watch};

fn payload(budget: &Arc<ContentBudget>, scope: ProviderScope) -> RequestPayload {
    RequestBuilder::adopt(
        ConversationRequest::new(
            scope,
            vec![ConversationItem::user("actual request body".repeat(128))],
            vec![],
        ),
        Some(budget),
    )
    .unwrap()
    .freeze()
}
fn configuration() -> SamplerConfig {
    super::tests::scoped("http://127.0.0.1:9", 0, 256000)
}
async fn mailbox_barrier(tx: &mpsc::UnboundedSender<SamplerCommand>) {
    let mut update = EndpointUpdate::from_config(&configuration());
    update.base_url = "invalid URL".into();
    let (ack, rx) = crate::handle::async_update_ack();
    tx.send(SamplerCommand::UpdateEndpoint {
        update,
        scope: None,
        route_name: None,
        endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(
            &configuration(),
        )))),
        ack,
    })
    .unwrap_or_else(|_| panic!("actor open"));
    assert!(rx.await.unwrap().is_err());
}
#[tokio::test]
async fn early_cache_switch_preserves_named_startup_discovery() {
    let mut config = configuration();
    config.model_discovery = false;
    config.provider_scope.provider_id = "named".into();
    let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&config))));
    let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
    let (tx, rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(8);
    let (windows, published) =
        watch::channel(ModelWindows::new(None, config.max_completion_tokens));
    let actor = tokio::spawn(run(
        rx,
        tx.clone(),
        crate::delivery::SamplingSink::new(events),
        runtime.clone(),
        windows,
        crate::client::sampling_client(),
        config.clone(),
        Some("named".into()),
        None,
    ));
    let (ack, received) = oneshot::channel();
    tx.send(SamplerCommand::PromptCacheSwitch {
        global: false,
        endpoint: endpoint.clone(),
        ack,
    })
    .unwrap_or_else(|_| panic!("actor open"));
    received.await.unwrap().unwrap();
    assert!(!lock_endpoint(&endpoint).prompt_cache.enabled);
    let source = lock_runtime(&runtime)
        .active_source
        .expect("active source initialized");
    let make_batch = |window| {
        let mut cards = std::collections::BTreeMap::new();
        cards.insert(
            config.model.clone(),
            crate::WindowCard {
                catalog: Some(window),
                ..Default::default()
            },
        );
        Arc::new(crate::models::DiscoveryBatch {
            cards,
            active: crate::models::ModelCapabilities {
                context_window: Some(window),
                ..Default::default()
            },
        })
    };
    // Stale generation-0 discovery must be dropped after PromptCacheSwitch bumped generation to 1.
    tx.send(SamplerCommand::DiscoveryFinished {
        key: ProbeKey {
            source,
            generation: 0,
            model: config.model.clone(),
            auth: None,
        },
        backend: config.api_backend,
        provider_id: config.provider_scope.provider_id.clone(),
        discovered: config.clone(),
        batch: Some((make_batch(50_000), tokio::time::Instant::now())),
        discovered_windows: (Some(50_000), None),
        permit: None,
    })
    .unwrap_or_else(|_| panic!("actor open"));
    mailbox_barrier(&tx).await;
    assert_eq!(published.borrow().known(), None);
    // Current generation-1 discovery applies while prompt_cache remains disabled.
    let mut current_cfg = config.clone();
    current_cfg.generation = 1;
    tx.send(SamplerCommand::DiscoveryFinished {
        key: ProbeKey {
            source,
            generation: 1,
            model: config.model.clone(),
            auth: None,
        },
        backend: current_cfg.api_backend,
        provider_id: current_cfg.provider_scope.provider_id.clone(),
        discovered: current_cfg,
        batch: Some((make_batch(60_000), tokio::time::Instant::now())),
        discovered_windows: (Some(60_000), None),
        permit: None,
    })
    .unwrap_or_else(|_| panic!("actor open"));
    mailbox_barrier(&tx).await;
    assert_eq!(published.borrow().known(), Some(60_000));
    assert!(!lock_endpoint(&endpoint).prompt_cache.enabled);
    tx.send(SamplerCommand::Stop)
        .unwrap_or_else(|_| panic!("actor open"));
    actor.await.unwrap();
}

#[tokio::test]
async fn native_request_actual_pending_owner_survives_submitter_and_releases_on_cancel_or_stop() {
    use tokio::io::AsyncReadExt;

    for cancel in [true, false] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (entered_tx, entered_rx) = oneshot::channel();
        let (hold_tx, hold_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = socket.read(&mut buf).await.unwrap();
            let _ = entered_tx.send(());
            let _ = hold_rx.await;
            drop(socket);
        });

        let budget = ContentBudget::new(256, 1024 * 1024);
        let (tx, rx) = mpsc::unbounded_channel();
        let (events, mut event_rx) = broadcast::channel(16);
        let sink = crate::delivery::SamplingSink::new(events);
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows, _) = watch::channel(ModelWindows::new(None, 8192));
        let mut initial = super::tests::scoped(&base, 0, 256000);
        initial.auth_scheme = protocol::AuthScheme::None;
        initial.model_discovery = false;
        let scope = initial.provider_scope.clone();
        let actor = tokio::spawn(run(
            rx,
            tx.clone(),
            sink,
            runtime,
            windows,
            crate::client::sampling_client(),
            initial,
            None,
            None,
        ));
        let request = payload(&budget, scope);
        let estimate = crate::estimate_request_token_budget(&request);
        let submitted = tokio::spawn({
            let tx = tx.clone();
            async move {
                tx.send(SamplerCommand::Submit {
                    request_id: "pending".into(),
                    request,
                    token_estimate: estimate,
                    permit: None,
                    attempt: None,
                })
                .unwrap_or_else(|_| panic!("actor open"));
            }
        });
        submitted.await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            budget.snapshot().bytes >= "actual request body".len() * 128,
            "pending actual DTO remains paid after submitter completes"
        );
        if cancel {
            tx.send(SamplerCommand::Cancel {
                request_id: "pending".into(),
            })
            .unwrap_or_else(|_| panic!("actor open"));
            let event = tokio::time::timeout(Duration::from_secs(3), event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                event,
                SamplingEvent::Error {
                    request_id,
                    error: SamplingError::Cancelled,
                } if request_id == "pending"
            ));
            let released = tokio::time::timeout(Duration::from_secs(3), async {
                while budget.snapshot().bytes != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert!(released.is_ok(), "cancelled request must release budget");
        }
        tx.send(SamplerCommand::Stop)
            .unwrap_or_else(|_| panic!("actor open"));
        actor.await.unwrap();
        let released = tokio::time::timeout(Duration::from_secs(3), async {
            while budget.snapshot().bytes != 0 || budget.snapshot().items != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(released.is_ok(), "stopped actor must release budget");
        let _ = hold_tx.send(());
        let _ = server.await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_request_actual_blocking_owner_survives_cancel_and_caller_future_drop() {
    for abort in [false, true] {
        let budget = ContentBudget::new(256, 1024 * 1024);
        let request = payload(&budget, configuration().provider_scope);
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            select_blocking(&task_cancel,move || {
                let _=started_tx.send(());let _=release_rx.recv();
                assert!(matches!(&request.items[0],ConversationItem::User(u) if u.content.starts_with("actual request body")));
                drop(request);let _=done_tx.send(());Ok::<_,SamplingError>(())
            }).await
        });
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        if abort {
            task.abort();
            assert!(matches!(task.await,Err(error) if error.is_cancelled()));
        } else {
            cancel.cancel();
            assert!(matches!(
                task.await.unwrap(),
                Err(outcome) if matches!(*outcome, AttemptOutcome::Cancelled)
            ));
        }
        assert!(
            budget.snapshot().bytes >= "actual request body".len() * 128,
            "real blocking owner remains after outer future ends"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}

#[tokio::test]
async fn native_request_submit_rejects_unbound_foreign_and_closed_mailbox() {
    let budget = ContentBudget::new(256, 1024 * 1024);
    let foreign = ContentBudget::new(256, 1024 * 1024);
    let (handle, _probe) = crate::scripted::scripted_handle(vec![]);
    handle.set_content_budget(Some(budget.clone()));
    let scope = configuration().provider_scope;
    assert!(matches!(
        handle.submit_for_turn(
            "plain".into(),
            ConversationRequest::new(scope.clone(), vec![], vec![]),
            None,
            None
        ),
        Err(crate::SamplingAccessError::ContentBudgetExceeded)
    ));
    assert!(matches!(
        handle.submit_for_turn(
            "foreign".into(),
            payload(&foreign, scope.clone()),
            None,
            None
        ),
        Err(crate::SamplingAccessError::ContentBudgetExceeded)
    ));
    assert_eq!(foreign.snapshot().bytes, 0);
    let (closed, rx) = mpsc::unbounded_channel();
    drop(rx);
    let mut handle = handle;
    handle.cmd_tx = closed;
    assert!(matches!(
        handle.submit_for_turn("closed".into(), payload(&budget, scope), None, None),
        Err(crate::SamplingAccessError::Unavailable)
    ));
    assert_eq!(budget.snapshot().bytes, 0);
}

struct Source {
    authority: crate::SamplingAuthority,
    config: SamplerConfig,
}
impl crate::SamplingAccess for Source {
    fn owner(&self) -> crate::SamplingOwner {
        self.authority.owner()
    }
    fn begin_turn(
        &self,
        _scope: &ProviderScope,
    ) -> Result<crate::SamplingPermit, crate::SamplingAccessError> {
        self.authority.issue(1, self.config.clone())
    }
    fn is_current(&self, _permit: &crate::SamplingPermit) -> bool {
        true
    }
}
#[tokio::test]
async fn native_request_actual_guarded_ready_queue_keeps_same_allocation() {
    let budget = ContentBudget::new(256, 1024 * 1024);
    let mut config = configuration();
    config.model_discovery = false;
    let source = Arc::new(Source {
        authority: crate::SamplingAuthority::new(),
        config: config.clone(),
    });
    let access = Arc::new(GuardedAccess::new(source, config.provider_scope.clone()));
    let permit = access.begin(&config.provider_scope).unwrap();
    let request = payload(&budget, config.provider_scope.clone());
    let ptr = request.items.as_ptr();
    let estimate = crate::estimate_request_token_budget(&request);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let attempt = crate::AttemptWindow {
        generation: 0,
        scope: config.provider_scope.clone(),
        value: None,
        max_output: config.max_completion_tokens,
        auth: Some(permit.auth_generation()),
        source: crate::windows::SourceId(0),
    };
    tx.send(SamplerCommand::GuardedReady {
        cache_limit: Default::default(),
        attempt,
        request_id: "guarded".into(),
        request,
        token_estimate: estimate,
        config,
        batch: None,
        discovered_windows: (None, None),
        permit: permit.snapshot.clone(),
        endpoint_generation: 0,
    })
    .unwrap();
    let command = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(budget.snapshot().bytes >= "actual request body".len() * 128);
    let SamplerCommand::GuardedReady { request, .. } = command else {
        panic!("guarded ready must carry actual request");
    };
    assert_eq!(request.items.as_ptr(), ptr);
    assert!(
        matches!(&request.items[0],ConversationItem::User(u) if u.content.starts_with("actual request body"))
    );
    drop(request);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_request_actual_guarded_resolution_await_keeps_owner_until_cancel() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0u8; 2048];
        let n = socket.read(&mut bytes).await.unwrap();
        assert!(std::str::from_utf8(&bytes[..n])
            .unwrap()
            .starts_with("POST /chat/completions"));
        let _ = entered_tx.send(());
        let _ = release_rx.await;
        drop(socket);
    });
    let mut config = configuration();
    config.base_url = base;
    config.auth_scheme = protocol::AuthScheme::None;
    config.model_discovery = false;
    config.context_window_overridden = false;
    config.max_completion_tokens_overridden = false;
    let source = Arc::new(Source {
        authority: crate::SamplingAuthority::new(),
        config: config.clone(),
    });
    let access = Arc::new(GuardedAccess::new(source, config.provider_scope.clone()));
    let permit = access.begin(&config.provider_scope).unwrap();
    let budget = ContentBudget::new(256, 1024 * 1024);
    let request = payload(&budget, config.provider_scope.clone());
    let estimate = crate::estimate_request_token_budget(&request);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(16);
    let sink = crate::delivery::SamplingSink::new(events);
    let mut tokens = HashMap::new();
    let attempt = crate::AttemptWindow {
        generation: 0,
        scope: config.provider_scope.clone(),
        value: None,
        max_output: config.max_completion_tokens,
        auth: Some(permit.auth_generation()),
        source: crate::windows::SourceId(0),
    };
    spawn_request(
        &config,
        &attempt,
        Default::default(),
        &crate::client::sampling_client(),
        "resolve".into(),
        request,
        estimate,
        &mut tokens,
        &mut PendingCancels::new(MAX_PENDING_CANCELS),
        &tx,
        &sink,
    );
    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        budget.snapshot().bytes >= "actual request body".len() * 128,
        "real request task owns actual request across HTTP await"
    );
    tokens["resolve"].cancel();
    let finished = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(finished, SamplerCommand::RequestFinished { .. }));
    tokio::time::timeout(Duration::from_secs(3), async {
        while budget.snapshot().bytes != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let _ = release_tx.send(());
    server.await.unwrap();
    assert_eq!(budget.snapshot().items, 0);
}

#[test]
fn native_request_image_preparation_shares_unchanged_and_rejects_copy_before_io() {
    for image in [
        None,
        Some(protocol::ImageRef::Url {
            url: "https://example.com/image.png".into(),
        }),
        Some(protocol::ImageRef::Path {
            path: "/definitely/not/a/real/native-request-image.png".into(),
        }),
    ] {
        let local = matches!(image, Some(protocol::ImageRef::Path { .. }));
        let budget = ContentBudget::new(256, 1024 * 1024);
        let mut user = ConversationItem::user("original image request");
        if let (ConversationItem::User(user), Some(image)) = (&mut user, image) {
            user.images.push(image);
        }
        let request = RequestBuilder::adopt(
            ConversationRequest::new(configuration().provider_scope, vec![user], vec![]),
            Some(&budget),
        )
        .unwrap()
        .freeze();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        let prepared = crate::image_prepare::prepare_images_owned(&request);
        if local {
            assert!(
                matches!(prepared,Err(ref error) if error=="content budget exceeded"),
                "must fail admission before attempting invalid-path IO: {prepared:?}"
            );
            assert!(
                matches!(&request.items[0],ConversationItem::User(u) if u.content=="original image request" && matches!(&u.images[0],protocol::ImageRef::Path{..}))
            );
        } else {
            let prepared = prepared.unwrap();
            assert!(std::ptr::eq(
                prepared.items.as_ptr(),
                request.items.as_ptr()
            ));
            assert_eq!(budget.snapshot().bytes, state.max_bytes);
        }
        drop(pressure);
        drop(request);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[test]
fn native_request_encoded_value_keeps_copy_guards_until_both_are_dropped() {
    for (backend, text_path) in [
        (ApiBackend::ChatCompletions, "/messages/0/content"),
        (ApiBackend::Responses, "/input/0/content/0/text"),
        (ApiBackend::Messages, "/messages/0/content/0/text"),
    ] {
        let budget = ContentBudget::new(64, 16 * 1024);
        let request = RequestBuilder::adopt(
            ConversationRequest::new(
                ProviderScope::new(backend, "test", "ordinary-model"),
                vec![ConversationItem::user("ordinary sampler text")],
                vec![],
            ),
            Some(&budget),
        )
        .unwrap()
        .freeze();
        let original_text = match &request.items[0] {
            ConversationItem::User(user) => user.content.as_ptr(),
            _ => unreachable!(),
        };
        let original = budget.snapshot();
        let (body, charges, _) =
            encode_body(backend, &request, 32, false, true, Some(budget.clone())).unwrap();
        assert!(!charges.is_empty());
        assert!(charges.iter().all(|charge| charge.belongs_to(&budget)));
        assert!(budget.snapshot().bytes > original.bytes);
        let encoded_text = body.pointer(text_path).unwrap().as_str().unwrap();
        assert_eq!(encoded_text, "ordinary sampler text");
        assert_ne!(encoded_text.as_ptr(), original_text);

        drop(request);
        let encoded_only = budget.snapshot();
        assert!(encoded_only.bytes >= "ordinary sampler text".len());
        assert!(encoded_only.items > 0);
        assert_eq!(body.pointer(text_path).unwrap(), "ordinary sampler text");
        // The production caller receives two owners and must keep them paired.
        // Drop actual data before its independently returned reservations.
        drop(body);
        assert_eq!(budget.snapshot(), encoded_only);
        drop(charges);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}

#[test]
fn native_request_encoding_budget_rejection_preserves_request_and_allows_retry() {
    for backend in [
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
        ApiBackend::Messages,
    ] {
        let budget = ContentBudget::new(64, 16 * 1024);
        let request = RequestBuilder::adopt(
            ConversationRequest::new(
                ProviderScope::new(backend, "test", "ordinary-model"),
                vec![ConversationItem::user("ordinary retry text")],
                vec![],
            ),
            Some(&budget),
        )
        .unwrap()
        .freeze();
        let original = budget.snapshot();
        let pressure = budget
            .try_reserve(0, original.max_bytes - original.bytes)
            .unwrap();
        let full = budget.snapshot();
        assert!(matches!(
            encode_body(backend, &request, 32, false, true, Some(budget.clone())),
            Err(SamplingError::BudgetExceeded { .. })
        ));
        assert_eq!(budget.snapshot(), full);
        assert!(matches!(&request.items[0], ConversationItem::User(user)
            if user.content == "ordinary retry text"));

        drop(pressure);
        assert_eq!(budget.snapshot(), original);
        let (body, charges, _) =
            encode_body(backend, &request, 32, false, true, Some(budget.clone())).unwrap();
        assert!(!charges.is_empty());
        drop(body);
        drop(charges);
        assert_eq!(budget.snapshot(), original);
        drop(request);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}

#[test]
fn pc_fallback_disabled_fits_budget_before_markers_are_charged() {
    let backend = ApiBackend::Messages;
    let request: RequestPayload = ConversationRequest::new(
        ProviderScope::new(backend, "test", "ordinary-model"),
        vec![ConversationItem::user("prefix")],
        vec![],
    )
    .into();
    let (plain, _, _) = encode_body(backend, &request, 32, false, false, None).unwrap();
    let budget = ContentBudget::new(32, serde_json::to_vec(&plain).unwrap().len());
    assert!(matches!(
        encode_body(backend, &request, 32, false, true, Some(budget.clone())),
        Err(SamplingError::BudgetExceeded { .. })
    ));
    let (body, _charges, _) =
        encode_body(backend, &request, 32, false, false, Some(budget)).unwrap();
    assert_eq!(body, plain);
}

#[tokio::test]
async fn pc_fallback_options_then_basic() {
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use MessagesCacheFormat::*;
    let marker = serde_json::json!({"type":"ephemeral","ttl":"1h","scope":"org"});
    let nested = serde_json::json!({"cache_control": marker});
    let original = serde_json::json!({
        "tools":[{"input_schema":{"properties": nested}, "cache_control":marker}],
        "system":[{"type":"text","cache_control":marker}],
        "messages":[{"content":[{"type":"tool_use","input": nested,"cache_control":marker}]}]
    });
    for (statuses, expected) in [
        (vec![400, 200], vec![Full, Basic]),
        (vec![400, 400, 200], vec![Full, Basic, Disabled]),
        (vec![400, 400, 400], vec![Full, Basic, Disabled]),
    ] {
        let success = statuses.last() == Some(&200);
        let server = MockServer::start().await;
        let sequence = Mutex::new(VecDeque::from(statuses));
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let status = sequence.lock().unwrap().pop_front().expect("bounded sends");
                ResponseTemplate::new(status).set_body_string("cache_control not_supported")
            })
            .mount(&server)
            .await;
        let mut config = configuration();
        config.api_backend = ApiBackend::Messages;
        config.auth_scheme = protocol::AuthScheme::None;
        let mut format = RequestCacheFormat::new(Full);
        let empty_headers = ResolvedRequestHeaders {
            pairs: Vec::new(),
            dynamic_pairs: Vec::new(),
            command_keys: Vec::new(),
            has_dynamic_values: false,
        };
        let payload =
            ConversationRequest::new(config.provider_scope.clone(), vec![], vec![]).into();
        let mut trace = RequestTrace::streaming(&config, &payload, "cache-fallback");
        let result = send_encoded(
            &config,
            &crate::client::sampling_client(),
            &server.uri(),
            &payload,
            &mut trace,
            &empty_headers,
            &CancellationToken::new(),
            &mut format,
            original.clone(),
        )
        .await;
        assert_eq!(result.is_ok(), success);
        if let Ok((_, _, sent)) = result {
            assert_eq!(Some(&sent), expected.last());
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), expected.len());
        for (request, actual) in requests.iter().zip(expected) {
            let body: serde_json::Value = request.body_json().unwrap();
            assert_eq!(body["tools"][0]["input_schema"]["properties"], nested);
            assert_eq!(body["messages"][0]["content"][0]["input"], nested);
            for path in [
                "/tools/0/cache_control",
                "/system/0/cache_control",
                "/messages/0/content/0/cache_control",
            ] {
                match actual {
                    Full => assert_eq!(body.pointer(path), Some(&marker)),
                    Basic => assert_eq!(
                        body.pointer(path),
                        Some(&serde_json::json!({"type":"ephemeral"}))
                    ),
                    Disabled => assert!(body.pointer(path).is_none()),
                }
            }
        }
    }
}

struct NativeEnvGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl NativeEnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for NativeEnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(val) => std::env::set_var(self.key, val),
            None => std::env::remove_var(self.key),
        }
    }
}

async fn collect_native_events(rx: &mut broadcast::Receiver<SamplingEvent>) -> Vec<SamplingEvent> {
    let mut events = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("native sampling timeout")
            .expect("sampling channel open");
        let done = matches!(
            ev,
            SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
        );
        events.push(ev);
        if done {
            break;
        }
    }
    events
}

#[tokio::test]
async fn headers_native_request_user_agent_precedence() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    for (backend, req_path, sse_body) in [
        (
            ApiBackend::Responses,
            "/responses",
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
            ),
        ),
        (
            ApiBackend::ChatCompletions,
            "/chat/completions",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ),
        (
            ApiBackend::Messages,
            "/messages",
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(req_path))
            .and(header("user-agent", crate::DEFAULT_USER_AGENT))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut config = configuration();
        config.base_url = server.uri();
        config.api_backend = backend;
        config.auth_scheme = protocol::AuthScheme::None;
        config.model_discovery = false;
        config.provider_scope =
            derive_provider_scope(backend, None, &config.model, &config.base_url).unwrap();

        let handle = crate::SamplerHandle::spawn(config.clone());
        let mut rx = handle.subscribe();
        handle.submit(
            "default-ua".into(),
            ConversationRequest::new(
                config.provider_scope,
                vec![ConversationItem::user("hi")],
                vec![],
            ),
        );
        let events = collect_native_events(&mut rx).await;
        assert!(matches!(
            events.last(),
            Some(SamplingEvent::Completed { .. })
        ));
    }

    // Mixed-case configured UA wins over default UA.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", "custom-native/1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut config = configuration();
    config.base_url = server.uri();
    config.auth_scheme = protocol::AuthScheme::None;
    config.model_discovery = false;
    config.headers = vec![("uSeR-AgEnT".into(), "custom-native/1.0".into())];
    config.provider_scope = derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        &config.model,
        &config.base_url,
    )
    .unwrap();
    let handle = crate::SamplerHandle::spawn(config.clone());
    let mut rx = handle.subscribe();
    handle.submit(
        "mixed-ua".into(),
        ConversationRequest::new(
            config.provider_scope.clone(),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    assert!(matches!(
        collect_native_events(&mut rx).await.last(),
        Some(SamplingEvent::Completed { .. })
    ));

    // Session header named `User-Agent` fills when no configured UA is present.
    let session_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", "session-ua-1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&session_server)
        .await;
    let mut sess_cfg = configuration();
    sess_cfg.base_url = session_server.uri();
    sess_cfg.auth_scheme = protocol::AuthScheme::None;
    sess_cfg.model_discovery = false;
    sess_cfg.prompt_cache.enabled = true;
    sess_cfg.prompt_cache.session_header = Some("User-Agent".into());
    sess_cfg.provider_scope = derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        &sess_cfg.model,
        &sess_cfg.base_url,
    )
    .unwrap();
    let handle = crate::SamplerHandle::spawn(sess_cfg.clone());
    let mut rx = handle.subscribe();
    let mut sess_req = ConversationRequest::new(
        sess_cfg.provider_scope.clone(),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    sess_req.prompt_cache_session_id = Some("session-ua-1".into());
    handle.submit("session-ua".into(), sess_req);
    assert!(matches!(
        collect_native_events(&mut rx).await.last(),
        Some(SamplingEvent::Completed { .. })
    ));

    // Configured UA wins over prompt cache session header named `User-Agent`.
    let precedence_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", "config-wins/2.0"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&precedence_server)
        .await;
    let mut prec_cfg = configuration();
    prec_cfg.base_url = precedence_server.uri();
    prec_cfg.auth_scheme = protocol::AuthScheme::None;
    prec_cfg.model_discovery = false;
    prec_cfg.headers = vec![("User-Agent".into(), "config-wins/2.0".into())];
    prec_cfg.prompt_cache.enabled = true;
    prec_cfg.prompt_cache.session_header = Some("User-Agent".into());
    prec_cfg.provider_scope = derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        &prec_cfg.model,
        &prec_cfg.base_url,
    )
    .unwrap();
    let handle = crate::SamplerHandle::spawn(prec_cfg.clone());
    let mut rx = handle.subscribe();
    let mut prec_req = ConversationRequest::new(
        prec_cfg.provider_scope.clone(),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    prec_req.prompt_cache_session_id = Some("session-ua-1".into());
    handle.submit("precedence-ua".into(), prec_req);
    assert!(matches!(
        collect_native_events(&mut rx).await.last(),
        Some(SamplingEvent::Completed { .. })
    ));
}

#[tokio::test]
async fn headers_native_request_config_header_is_redacted_in_events() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env = NativeEnvGuard::set("TANDRIO_HV_NATIVE_REDACT", "native-dyn-secret");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-secret", "native-dyn-secret"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"error\":{\"message\":\"upstream leaked native-dyn-secret\"}}\n\ndata: [DONE]\n\n",
                ),
        )
        .expect(3)
        .mount(&server)
        .await;

    let mut config = configuration();
    config.base_url = server.uri();
    config.auth_scheme = protocol::AuthScheme::None;
    config.model_discovery = false;
    config.header_values = crate::headers::HeaderValues::Config;
    config.headers = vec![("X-Secret".into(), "$TANDRIO_HV_NATIVE_REDACT".into())];
    config.provider_scope = derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        &config.model,
        &config.base_url,
    )
    .unwrap();

    let handle = crate::SamplerHandle::spawn(config.clone());
    let mut rx = handle.subscribe();
    handle.submit(
        "redact-events".into(),
        ConversationRequest::new(
            config.provider_scope.clone(),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let events = collect_native_events(&mut rx).await;
    let retries: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            SamplingEvent::Retrying { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert!(!retries.is_empty(), "expected Retrying events: {events:?}");
    for reason in retries {
        assert_eq!(reason, crate::RetryReasonKind::StreamInterrupted);
        assert!(!reason.display_label().contains("native-dyn-secret"));
    }
    assert!(
        !format!("{events:?}").contains("native-dyn-secret"),
        "events leaked secret: {events:?}"
    );
    match events.last() {
        Some(SamplingEvent::Error {
            error: error @ SamplingError::Stream { .. },
            ..
        }) => {
            let rendered = format!("{error} {error:?}");
            assert!(!rendered.contains("native-dyn-secret"), "{rendered}");
            assert!(
                rendered.contains("upstream leaked [REDACTED]"),
                "{rendered}"
            );
        }
        other => panic!("expected redacted Stream Error, got {other:?}"),
    }
    server.verify().await;

    // Invalid dynamic value publishes only Config error, 0 requests, 0 retries.
    let _bad_env = NativeEnvGuard::set("TANDRIO_HV_NATIVE_BAD", "bad\nvalue");
    let invalid_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&invalid_server)
        .await;
    let mut invalid_cfg = configuration();
    invalid_cfg.base_url = invalid_server.uri();
    invalid_cfg.auth_scheme = protocol::AuthScheme::None;
    invalid_cfg.model_discovery = false;
    invalid_cfg.header_values = crate::headers::HeaderValues::Config;
    invalid_cfg.headers = vec![("X-Bad".into(), "$TANDRIO_HV_NATIVE_BAD".into())];
    invalid_cfg.provider_scope = derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        &invalid_cfg.model,
        &invalid_cfg.base_url,
    )
    .unwrap();

    let invalid_handle = crate::SamplerHandle::spawn(invalid_cfg.clone());
    let mut invalid_rx = invalid_handle.subscribe();
    invalid_handle.submit(
        "invalid-dyn".into(),
        ConversationRequest::new(
            invalid_cfg.provider_scope,
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let invalid_events = collect_native_events(&mut invalid_rx).await;
    assert!(invalid_events
        .iter()
        .all(|ev| !matches!(ev, SamplingEvent::Retrying { .. })));
    assert!(matches!(
        invalid_events.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Config { .. },
            ..
        })
    ));
    assert!(invalid_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn headers_native_request_dynamic_redirect_stays_on_origin() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env = NativeEnvGuard::set("TANDRIO_HV_NATIVE_REDIRECT", "native-redirect-secret");
    let origin = MockServer::start().await;
    let other = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-secret", "native-redirect-secret"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/final", other.uri()).as_str()),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&origin)
        .await;

    let mut cfg = configuration();
    cfg.base_url = origin.uri();
    cfg.auth_scheme = protocol::AuthScheme::None;
    cfg.model_discovery = false;
    cfg.prompt_cache.enabled = false;
    cfg.header_values = crate::headers::HeaderValues::Config;
    cfg.headers = vec![("X-Secret".into(), "$TANDRIO_HV_NATIVE_REDIRECT".into())];
    cfg.provider_scope =
        derive_provider_scope(ApiBackend::ChatCompletions, None, &cfg.model, &cfg.base_url)
            .unwrap();

    let handle = crate::SamplerHandle::spawn(cfg.clone());
    let mut rx = handle.subscribe();
    handle.submit(
        "cross-redirect".into(),
        ConversationRequest::new(
            cfg.provider_scope.clone(),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let cross_events = collect_native_events(&mut rx).await;
    match cross_events.last() {
        Some(SamplingEvent::Error {
            error: error @ SamplingError::Api { status: 307, .. },
            ..
        }) => {
            assert!(!format!("{error:?}").contains("native-redirect-secret"));
        }
        other => panic!("expected blocked 307 error, got {other:?}"),
    }
    assert!(other.received_requests().await.unwrap().is_empty());

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/final"))
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(method("POST"))
        .and(path("/final"))
        .and(header("x-secret", "native-redirect-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&origin)
        .await;
    handle.submit(
        "same-redirect".into(),
        ConversationRequest::new(
            cfg.provider_scope,
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let same_events = collect_native_events(&mut rx).await;
    assert!(matches!(
        same_events.last(),
        Some(SamplingEvent::Completed { .. })
    ));
    assert!(other.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn headers_native_request_401_invalidates_command_and_retries_once() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer native-tok-1"))
        .respond_with(ResponseTemplate::new(401).set_body_string("expired"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer native-tok-2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = configuration();
    cfg.base_url = server.uri();
    cfg.auth_scheme = protocol::AuthScheme::None;
    cfg.model_discovery = false;
    cfg.header_values = crate::headers::HeaderValues::Config;
    cfg.command_cwd = Some(dir.path().to_path_buf());
    cfg.headers = vec![(
        "Authorization".into(),
        "!if [ -f bumped ]; then echo Bearer native-tok-2; else touch bumped; echo Bearer native-tok-1; fi".into(),
    )];
    cfg.provider_scope =
        derive_provider_scope(ApiBackend::ChatCompletions, None, &cfg.model, &cfg.base_url)
            .unwrap();

    let handle = crate::SamplerHandle::spawn(cfg.clone());
    let mut rx = handle.subscribe();
    handle.submit(
        "refresh-401".into(),
        ConversationRequest::new(
            cfg.provider_scope,
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let events = collect_native_events(&mut rx).await;
    assert!(
        matches!(events.last(), Some(SamplingEvent::Completed { .. })),
        "expected completion after 401 command refresh, got {events:?}"
    );
    assert!(events
        .iter()
        .all(|ev| !matches!(ev, SamplingEvent::Retrying { .. })));
    server.verify().await;
}
