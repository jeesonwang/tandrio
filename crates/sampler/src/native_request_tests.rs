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
    let (ack, rx) = oneshot::channel();
    tx.send(SamplerCommand::UpdateEndpoint {
        update,
        scope: None,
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
    let (tx, rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(8);
    let (windows, published) = watch::channel((0, 0));
    let actor = tokio::spawn(run(
        rx,
        tx.clone(),
        crate::delivery::SamplingSink::new(events),
        Arc::new(Mutex::new(SamplerRuntimeConfig::default())),
        windows,
        crate::client::sampling_client(),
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
    for window in [50_000, 60_000] {
        config.context_window = window;
        tx.send(SamplerCommand::DiscoveryFinished {
            generation: config.generation,
            backend: config.api_backend,
            provider_id: config.provider_scope.provider_id.clone(),
            model: config.model.clone(),
            discovered: config.clone(),
            permit: None,
        })
        .unwrap_or_else(|_| panic!("actor open"));
    }
    mailbox_barrier(&tx).await;
    assert_eq!(published.borrow().0, 60_000);
    tx.send(SamplerCommand::Stop)
        .unwrap_or_else(|_| panic!("actor open"));
    actor.await.unwrap();
}

#[tokio::test]
async fn native_request_actual_pending_owner_survives_submitter_and_releases_on_cancel_or_stop() {
    for cancel in [true, false] {
        let budget = ContentBudget::new(256, 1024 * 1024);
        let (tx, rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(16);
        let sink = crate::delivery::SamplingSink::new(events);
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows, _) = watch::channel((256000, 8192));
        let actor = tokio::spawn(run(
            rx,
            tx.clone(),
            sink,
            runtime,
            windows,
            crate::client::sampling_client(),
            None,
        ));
        let request = payload(&budget, configuration().provider_scope);
        let estimate = crate::estimate_request_token_budget(&request);
        let submitted = tokio::spawn({
            let tx = tx.clone();
            async move {
                tx.send(SamplerCommand::Submit {
                    request_id: "pending".into(),
                    request,
                    token_estimate: estimate,
                    permit: None,
                })
                .unwrap_or_else(|_| panic!("actor open"));
            }
        });
        submitted.await.unwrap();
        mailbox_barrier(&tx).await;
        assert!(
            budget.snapshot().bytes >= "actual request body".len() * 128,
            "pending actual DTO remains paid after submitter completes"
        );
        if cancel {
            tx.send(SamplerCommand::Cancel {
                request_id: "pending".into(),
            })
            .unwrap_or_else(|_| panic!("actor open"));
            mailbox_barrier(&tx).await;
            assert_eq!(budget.snapshot().bytes, 0);
        }
        tx.send(SamplerCommand::Stop)
            .unwrap_or_else(|_| panic!("actor open"));
        actor.await.unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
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
                Err(AttemptOutcome::Cancelled)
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
    let (events, _) = broadcast::channel(16);
    let sink = crate::delivery::SamplingSink::new(events);
    spawn_guarded_resolution(
        access,
        permit.snapshot.clone(),
        0,
        &crate::client::sampling_client(),
        "guarded".into(),
        request,
        estimate,
        &mut HashMap::new(),
        &mut HashSet::new(),
        &tx,
        &sink,
    );
    let command = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(budget.snapshot().bytes >= "actual request body".len() * 128);
    let SamplerCommand::GuardedReady { request, .. } = command else {
        panic!("guarded resolution must carry actual request");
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
            .starts_with("GET /models"));
        let _ = entered_tx.send(());
        let _ = release_rx.await;
        drop(socket);
    });
    let mut config = configuration();
    config.base_url = base;
    config.auth_scheme = protocol::AuthScheme::None;
    config.model_discovery = true;
    config.context_window_overridden = false;
    config.max_completion_tokens_overridden = false;
    let source = Arc::new(Source {
        authority: crate::SamplingAuthority::new(),
        config: config.clone(),
    });
    let access = Arc::new(GuardedAccess::new(source, config.provider_scope.clone()));
    let permit = access.begin(&config.provider_scope).unwrap();
    let budget = ContentBudget::new(256, 1024 * 1024);
    let request = payload(&budget, config.provider_scope);
    let estimate = crate::estimate_request_token_budget(&request);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(16);
    let sink = crate::delivery::SamplingSink::new(events);
    let mut tokens = HashMap::new();
    spawn_guarded_resolution(
        access,
        permit.snapshot.clone(),
        0,
        &crate::client::sampling_client(),
        "resolve".into(),
        request,
        estimate,
        &mut tokens,
        &mut HashSet::new(),
        &tx,
        &sink,
    );
    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        budget.snapshot().bytes >= "actual request body".len() * 128,
        "real resolver owns actual request across HTTP await"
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
        let (body, charges) =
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
        let (body, charges) =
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
    let (plain, _) = encode_body(backend, &request, 32, false, false, None).unwrap();
    let budget = ContentBudget::new(32, serde_json::to_vec(&plain).unwrap().len());
    assert!(matches!(
        encode_body(backend, &request, 32, false, true, Some(budget.clone())),
        Err(SamplingError::BudgetExceeded { .. })
    ));
    let (body, _charges) = encode_body(backend, &request, 32, false, false, Some(budget)).unwrap();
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
        let mut format = Full;
        let result = send_encoded(
            &config,
            &crate::client::sampling_client(),
            &server.uri(),
            None,
            &CancellationToken::new(),
            &mut format,
            original.clone(),
        )
        .await;
        assert_eq!(result.is_ok(), success);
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
