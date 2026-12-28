use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat::ChatStateHandle;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ImageRef, ProviderScope,
    ReasoningRequest, RouteItem, ThinkingLevel, ToolCall, UserItem,
};
use sampler::{
    scripted_handle, EndpointUpdate, SamplerHandle, SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::AtomicPermission;

use super::{
    FollowUpRoute, RewindTestHold, RouteSnapshot, SessionCommand, SessionEvent, SessionHandle,
    TurnOutcome,
};
use crate::{AgentHost, SessionWiring};

fn endpoint(
    backend: ApiBackend,
    model: &str,
    base_url: &str,
    context_window: u64,
    accepts_images: bool,
) -> EndpointUpdate {
    EndpointUpdate {
        base_url: base_url.into(),
        api_key: None,
        api_backend: backend,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        model: model.into(),
        context_window,
        max_completion_tokens: 1024,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images,
    }
}

fn thinking_map(pairs: &[(ThinkingLevel, &str)]) -> BTreeMap<ThinkingLevel, String> {
    pairs
        .iter()
        .map(|(level, wire)| (*level, (*wire).to_string()))
        .collect()
}

fn route_snapshot(
    route_name: &str,
    endpoint: EndpointUpdate,
    reasoning: bool,
    startup: Option<ThinkingLevel>,
    thinking_map: BTreeMap<ThinkingLevel, String>,
) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route_name.into(),
        model_id: endpoint.model.clone(),
        parallel_tool_calls: endpoint.parallel_tool_calls,
        endpoint,
        reasoning,
        startup_thinking: startup,
        thinking_map,
    }
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, Vec::<ToolCall>::new()),
    }])
}

struct Kit {
    handle: SessionHandle,
    probe: ScriptedProbe,
    sampler: SamplerHandle,
    chat: ChatStateHandle,
    _dir: tempfile::TempDir,
}

async fn spawn_kit(scripts: Vec<ScriptedResponse>) -> Kit {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    Kit {
        handle,
        probe,
        sampler: watch,
        chat,
        _dir: dir,
    }
}

async fn prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("prompt timed out")
        .expect("prompt channel")
}

async fn route_rows(handle: &SessionHandle) -> Vec<RouteItem> {
    handle
        .items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Route(route) => Some(route.clone()),
            _ => None,
        })
        .collect()
}

fn assert_committed_window(event: &crate::SessionEvent, cfg: &crate::session::CommittedConfig) {
    let crate::SessionEvent::ModelWindows {
        context_window,
        context_window_known,
        max_completion_tokens,
    } = event
    else {
        panic!("expected committed window");
    };
    assert_eq!(
        (
            *context_window,
            *context_window_known,
            *max_completion_tokens
        ),
        (cfg.context_window, cfg.context_window_known, cfg.max_output)
    );
}

struct FailCompensatingWriter {
    armed: bool,
}

struct SwitchRouteDeliveryWriter(Arc<Mutex<Option<super::SessionEventSender>>>);

impl AsyncWrite for SwitchRouteDeliveryWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if bytes
            .windows(b"\"model\":\"next-model\"".len())
            .any(|part| part == b"\"model\":\"next-model\"")
        {
            if let Some(producer) = self.0.lock().unwrap().take() {
                producer.with_policy(super::EventDeliveryPolicy::Native);
            }
        }
        std::task::Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for FailCompensatingWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let text = std::str::from_utf8(buf).unwrap_or("");
        if self.armed && text.contains("\"model\":\"alpha-model\"") {
            return std::task::Poll::Ready(Err(std::io::Error::other(
                "injected compensating failure",
            )));
        }
        if text.contains("\"model\":\"beta-model\"") {
            self.armed = true;
        }
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_write_failure_keeps_endpoint() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    let model_before = kit.sampler.model();
    let window_before = kit.sampler.context_window();
    assert_ne!(model_before, "other-model");
    assert_ne!(window_before, 42_000);
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "other",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "other-model",
                    "https://switched.example/v1",
                    42_000,
                    true,
                ),
                true,
                Some(ThinkingLevel::Low),
                thinking_map(&[(ThinkingLevel::Low, "low-wire")]),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    chat::persist_fault::fail_atomic_replace_for(kit.handle.session_path());

    let err = kit
        .handle
        .set_route("other".into(), "other-model".into())
        .await;

    assert_eq!(err, Err("route save failed".into()));
    assert_eq!(kit.sampler.model(), model_before);
    assert_eq!(kit.sampler.context_window(), window_before);
    assert!(route_rows(&kit.handle).await.is_empty());
    let disk = std::fs::read_to_string(kit.handle.session_path()).unwrap();
    assert!(disk.starts_with("{\"schema_version\":2}\n"));
    assert!(!disk.contains("other-model"));
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_route_scope_is_rejected_before_route_persistence() {
    let kit = spawn_kit(vec![]).await;
    let before_endpoint = kit.sampler.current_endpoint();
    let before_rows = route_rows(&kit.handle).await;
    let before_disk = std::fs::read(kit.handle.session_path()).unwrap();
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "invalid",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "invalid-model",
                    "not a url",
                    42_000,
                    false,
                ),
                false,
                None,
                BTreeMap::new(),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .unwrap();

    let result = timeout(
        Duration::from_secs(2),
        kit.handle
            .set_route("invalid".into(), "invalid-model".into()),
    )
    .await
    .expect("route validation timed out");
    let after_rows = route_rows(&kit.handle).await;
    let after_endpoint = kit.sampler.current_endpoint();
    let after_disk = std::fs::read(kit.handle.session_path()).unwrap();
    kit.handle.assert_clean_retirement().await;

    assert_eq!(result, Err("model switch failed".into()));
    assert_eq!(
        after_endpoint, before_endpoint,
        "invalid route changed sampler endpoint"
    );
    assert_eq!(after_rows, before_rows, "invalid route wrote route history");
    assert_eq!(
        after_disk, before_disk,
        "invalid route changed persisted history"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_same_route_endpoint_keeps_committed_state() {
    let kit = spawn_kit(vec![]).await;
    let mut route = route_snapshot(
        "alpha",
        endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            "https://alpha.example/v1",
            42_000,
            false,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    kit.handle
        .replace_routes(vec![route.clone()], ThinkingLevel::Medium)
        .await
        .unwrap();
    timeout(
        Duration::from_secs(2),
        kit.handle.set_route("alpha".into(), "alpha-model".into()),
    )
    .await
    .expect("initial route timed out")
    .expect("initial route failed");
    let before_endpoint = kit.sampler.current_endpoint();
    let before_rows = route_rows(&kit.handle).await;
    let before_disk = std::fs::read(kit.handle.session_path()).unwrap();
    route.endpoint.base_url = "not a url".into();
    kit.handle
        .replace_routes(vec![route], ThinkingLevel::Medium)
        .await
        .unwrap();

    let result = timeout(
        Duration::from_secs(2),
        kit.handle.set_route("alpha".into(), "alpha-model".into()),
    )
    .await
    .expect("route validation timed out");
    let after_rows = route_rows(&kit.handle).await;
    let after_endpoint = kit.sampler.current_endpoint();
    let after_disk = std::fs::read(kit.handle.session_path()).unwrap();
    kit.handle.assert_clean_retirement().await;

    assert_eq!(result, Err("model switch failed".into()));
    assert_eq!(
        after_endpoint, before_endpoint,
        "invalid route changed sampler endpoint"
    );
    assert_eq!(
        after_rows, before_rows,
        "invalid route changed route history"
    );
    assert_eq!(
        after_disk, before_disk,
        "invalid route changed persisted history"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_sampler_closed_writes_compensating_route() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    let alpha = route_snapshot(
        "alpha",
        endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            "https://alpha.example/v1",
            111_000,
            true,
        ),
        true,
        Some(ThinkingLevel::High),
        thinking_map(&[
            (ThinkingLevel::High, "high-wire"),
            (ThinkingLevel::Low, "low-wire"),
        ]),
    );
    let beta = route_snapshot(
        "beta",
        endpoint(
            ApiBackend::ChatCompletions,
            "beta-model",
            "https://beta.example/v1",
            222_000,
            false,
        ),
        true,
        Some(ThinkingLevel::Low),
        thinking_map(&[(ThinkingLevel::Low, "low-wire")]),
    );
    kit.handle
        .replace_routes(vec![alpha, beta], ThinkingLevel::Medium)
        .await
        .expect("replace routes");
    kit.handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .expect("alpha switch");
    kit.probe
        .reject_endpoint_updates
        .store(true, Ordering::SeqCst);

    let err = kit
        .handle
        .set_route("beta".into(), "beta-model".into())
        .await;

    assert_eq!(err, Err("model switch failed".into()));
    assert_eq!(kit.sampler.model(), "alpha-model");
    assert_eq!(kit.sampler.context_window(), 111_000);
    assert!(!kit.handle.sampling_blocked().await.unwrap());
    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes.len(), 3);
    assert_eq!(routes[1].provider, "beta");
    assert_eq!(routes[1].model, "beta-model");
    assert_eq!(routes[1].thinking, Some(ThinkingLevel::Low));
    assert_eq!(routes[2].provider, "alpha");
    assert_eq!(routes[2].model, "alpha-model");
    assert_eq!(routes[2].thinking, Some(ThinkingLevel::High));
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_compensating_append_failure_skips_submit() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn_with_writer(
        cwd.join("session.jsonl"),
        FailCompensatingWriter { armed: false },
        "sys".into(),
    )
    .await
    .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("should-not-run")]);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::High),
                    thinking_map(&[(ThinkingLevel::High, "high-wire")]),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::Low),
                    thinking_map(&[(ThinkingLevel::Low, "low-wire")]),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .expect("alpha switch");
    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);

    let err = handle.set_route("beta".into(), "beta-model".into()).await;

    assert_eq!(err, Err("route save failed".into()));
    assert_eq!(watch.model(), "alpha-model");
    assert_eq!(watch.context_window(), 111_000);
    let routes = route_rows(&handle).await;
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[1].provider, "beta");
    assert_eq!(routes[1].model, "beta-model");
    assert!(handle.sampling_blocked().await.unwrap());
    let outcome = prompt(&handle, "blocked", "do-not-sample").await;
    assert_eq!(
        outcome,
        TurnOutcome::Error {
            message: "model switch failed".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_blocked_same_route_realigns_sampling() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("after-realign")]);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::High),
                    thinking_map(&[(ThinkingLevel::High, "high-wire")]),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::Low),
                    thinking_map(&[(ThinkingLevel::Low, "low-wire")]),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    // Let beta persist, then fail the compensating alpha save before writing.
    chat::persist_fault::fail_route_save_after(path, 1);
    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
    assert_eq!(
        handle.set_route("beta".into(), "beta-model".into()).await,
        Err("route save failed".into())
    );
    probe.reject_endpoint_updates.store(false, Ordering::SeqCst);

    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .expect("reselect live route");

    let outcome = prompt(&handle, "again", "sample").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after-realign".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    assert_eq!(watch.model(), "alpha-model");
    let requests = probe.captured_requests();
    assert_eq!(
        requests[0].reasoning,
        ReasoningRequest::Effort("high-wire".into())
    );
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_set_effort_during_running_changes_next_request() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let kit = spawn_kit(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("first", Vec::<ToolCall>::new()),
            }],
        },
        completed("second"),
    ])
    .await;
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "acme",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "m-1",
                    "https://one.example/v1",
                    80_000,
                    true,
                ),
                true,
                Some(ThinkingLevel::Low),
                thinking_map(&[
                    (ThinkingLevel::Low, "low-wire"),
                    (ThinkingLevel::High, "high-wire"),
                ]),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("acme".into(), "m-1".into())
        .await
        .expect("route");
    let model_after_route = kit.sampler.model();
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "live".into(),
        text: "in-flight".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");
    let first = kit.probe.captured_requests();
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].reasoning,
        ReasoningRequest::Effort("low-wire".into())
    );
    let provider = first[0].provider_scope.provider_id.clone();

    kit.handle
        .set_effort(ThinkingLevel::High)
        .await
        .expect("effort during turn");

    assert_eq!(kit.sampler.model(), model_after_route);
    assert_eq!(
        kit.probe.captured_requests()[0].reasoning,
        ReasoningRequest::Effort("low-wire".into())
    );
    release.notify_one();
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("turn")
        .unwrap();
    let outcome = prompt(&kit.handle, "next", "after").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "second".into()
        }
    );
    let requests = kit.probe.captured_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].reasoning,
        ReasoningRequest::Effort("high-wire".into())
    );
    assert_eq!(requests[1].provider_scope.provider_id, provider);
    assert_eq!(requests[0].provider_scope.model, "m-1");
    assert_eq!(requests[1].provider_scope.model, "m-1");
    assert_eq!(kit.sampler.model(), model_after_route);
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_set_effort_current_level_does_not_append() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "acme",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "m-1",
                    "https://one.example/v1",
                    80_000,
                    true,
                ),
                true,
                Some(ThinkingLevel::High),
                thinking_map(&[(ThinkingLevel::High, "high-wire")]),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("acme".into(), "m-1".into())
        .await
        .unwrap();
    kit.handle
        .set_route("acme".into(), "m-1".into())
        .await
        .unwrap();
    assert_eq!(route_rows(&kit.handle).await.len(), 1);

    let err = kit.handle.set_effort(ThinkingLevel::High).await;

    assert_eq!(err, Ok(()));
    assert_eq!(route_rows(&kit.handle).await.len(), 1);
    assert_eq!(kit.sampler.model(), "m-1");
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_base_url_changes_provider_scope() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "acme",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "m-2",
                    "https://other.example/v1",
                    90_000,
                    false,
                ),
                true,
                Some(ThinkingLevel::Low),
                thinking_map(&[
                    (ThinkingLevel::Low, "low-wire"),
                    (ThinkingLevel::Medium, "med-wire"),
                ]),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("acme".into(), "m-2".into())
        .await
        .unwrap();
    kit.chat
        .push_item(ConversationItem::User(UserItem {
            client_message: None,
            content: "see".into(),
            images: vec![ImageRef::path("/tmp/pic.png")],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            user_authored_text: None,
        }))
        .await
        .unwrap();

    let outcome = prompt(&kit.handle, "scoped", "hello-scope").await;

    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    let request = kit.probe.captured_requests().pop().unwrap();
    let expected = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "m-2",
        "https://other.example/v1",
    )
    .unwrap();
    assert_eq!(request.provider_scope.provider_id, expected.provider_id);
    assert_ne!(request.provider_scope.provider_id, "acme");
    assert_ne!(request.provider_scope.provider_id, "test");
    assert_eq!(request.provider_scope.model, "m-2");
    assert_eq!(request.model, "m-2");
    assert_eq!(
        request.reasoning,
        ReasoningRequest::Effort("low-wire".into())
    );
    let seen = request.items.iter().find_map(|item| match item {
        ConversationItem::User(user) if user.content.contains("see") => Some(user),
        _ => None,
    });
    let seen = seen.expect("image user");
    assert!(seen.images.is_empty());
    assert!(seen
        .content
        .contains("(image omitted: model does not support images)"));
    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].provider, "acme");
    assert_eq!(routes[0].model, "m-2");
    assert_eq!(routes[0].thinking, Some(ThinkingLevel::Low));
    let disk = std::fs::read_to_string(kit.handle.session_path()).unwrap();
    assert!(disk.starts_with("{\"schema_version\":3}\n"), "{disk}");
    assert!(disk.contains("\"type\":\"route\""));
    assert!(disk.contains("hello-scope"));
    assert!(disk.contains("\"provider\":\"acme\""));
    kit.handle.assert_clean_retirement().await;
}

fn slot_snapshot(slot: &Mutex<RouteSnapshot>) -> RouteSnapshot {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn slot_model(slot: &Mutex<RouteSnapshot>) -> String {
    slot_snapshot(slot).model_id
}

fn slot_startup_thinking(slot: &Mutex<RouteSnapshot>) -> Option<ThinkingLevel> {
    slot_snapshot(slot).startup_thinking
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_resume_and_rewind_publish_live_slot() {
    let startup = route_snapshot(
        "startup",
        endpoint(
            ApiBackend::ChatCompletions,
            "startup-model",
            "https://startup.example/v1",
            100_000,
            true,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    let beta = route_snapshot(
        "beta",
        endpoint(
            ApiBackend::ChatCompletions,
            "beta-model",
            "https://beta.example/v1",
            200_000,
            false,
        ),
        true,
        Some(ThinkingLevel::Low),
        thinking_map(&[
            (ThinkingLevel::Low, "low-wire"),
            (ThinkingLevel::High, "high-wire"),
        ]),
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(vec![startup.clone(), beta.clone()], ThinkingLevel::Medium)
    .with_route_slots(startup.clone(), live.clone())
    .with_active_route(startup.clone());

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![completed("ok")]);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.clone(),
    );

    let outcome = prompt(&handle, "first", "before switch").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    handle
        .set_route("beta".into(), "beta-model".into())
        .await
        .unwrap();
    assert_eq!(slot_model(&live), "beta-model");

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("rewind finished")
        .expect("rewind reply");
    assert_eq!(report.message, "rewound");
    assert_eq!(watch.model(), "startup-model");
    let rewound = slot_snapshot(&live);
    assert_eq!(rewound.model_id, "startup-model");
    assert_eq!(rewound.route_name, "startup");
    assert_eq!(rewound.endpoint.context_window, 100_000);
    assert!(rewound.endpoint.accepts_images);
    assert_eq!(rewound.startup_thinking, None);

    let missing = ChatStateHandle::spawn(cwd.join("missing.jsonl"), "sys".into())
        .await
        .unwrap();
    missing
        .append_route(RouteItem {
            provider: "gone".into(),
            model: "gone-model".into(),
            thinking: None,
        })
        .await
        .unwrap();
    let missing_path = missing.path();
    missing.shutdown_history().await.unwrap();
    drop(missing);
    let resumed = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        crate::sampler_config_from_route(&startup, 85).unwrap(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(missing_path),
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let missing_live = slot_snapshot(&live);
    assert_eq!(missing_live.model_id, "startup-model");
    assert_eq!(missing_live.endpoint.context_window, 100_000);
    assert!(missing_live.endpoint.accepts_images);
    resumed.assert_clean_retirement().await;

    let catalogued = ChatStateHandle::spawn(cwd.join("catalogued.jsonl"), "sys".into())
        .await
        .unwrap();
    catalogued
        .append_route(RouteItem {
            provider: "startup".into(),
            model: "startup-model".into(),
            thinking: None,
        })
        .await
        .unwrap();
    let catalogued_path = catalogued.path();
    catalogued.shutdown_history().await.unwrap();
    drop(catalogued);
    let resumed_catalog = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        crate::sampler_config_from_route(&startup, 85).unwrap(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(catalogued_path),
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let catalogued_live = slot_snapshot(&live);
    assert_eq!(catalogued_live.model_id, "startup-model");
    assert_eq!(catalogued_live.endpoint.context_window, 100_000);
    resumed_catalog.assert_clean_retirement().await;

    let recorded_beta = ChatStateHandle::spawn(cwd.join("beta.jsonl"), "sys".into())
        .await
        .unwrap();
    recorded_beta
        .append_route(RouteItem {
            provider: "beta".into(),
            model: "beta-model".into(),
            thinking: Some(ThinkingLevel::High),
        })
        .await
        .unwrap();
    let beta_path = recorded_beta.path();
    recorded_beta.shutdown_history().await.unwrap();
    drop(recorded_beta);
    let resumed_beta = AgentHost::new_session_with_max_turns(
        cwd,
        crate::sampler_config_from_route(&startup, 85).unwrap(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(beta_path),
        None,
        wiring,
    )
    .await
    .unwrap();
    let beta_live = slot_snapshot(&live);
    assert_eq!(beta_live.route_name, "beta");
    assert_eq!(beta_live.model_id, "beta-model");
    assert_eq!(beta_live.endpoint.context_window, 200_000);
    assert!(!beta_live.endpoint.accepts_images);
    assert_eq!(
        beta_live.startup_thinking,
        Some(ThinkingLevel::High),
        "resume publishes the clamped in-effect level, not the catalog startup thinking"
    );
    resumed_beta.assert_clean_retirement().await;
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_effort_publishes_live_thinking() {
    let startup = route_snapshot(
        "startup",
        endpoint(
            ApiBackend::ChatCompletions,
            "startup-model",
            "https://startup.example/v1",
            100_000,
            true,
        ),
        true,
        Some(ThinkingLevel::Low),
        thinking_map(&[
            (ThinkingLevel::Low, "low-wire"),
            (ThinkingLevel::High, "high-wire"),
        ]),
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(vec![startup.clone()], ThinkingLevel::Medium)
    .with_route_slots(startup.clone(), live.clone())
    .with_active_route(startup);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    assert_eq!(slot_startup_thinking(&live), Some(ThinkingLevel::Low));
    let window_before = slot_snapshot(&live).endpoint.context_window;
    handle.set_effort(ThinkingLevel::High).await.unwrap();
    let after = slot_snapshot(&live);
    assert_eq!(after.startup_thinking, Some(ThinkingLevel::High));
    assert_eq!(after.model_id, "startup-model");
    assert_eq!(after.route_name, "startup");
    assert_eq!(after.endpoint.context_window, window_before);
    assert!(after.endpoint.accepts_images);
    let routes = route_rows(&handle).await;
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].thinking, Some(ThinkingLevel::High));
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_failed_rewind_bind_does_not_publish_live() {
    let startup = route_snapshot(
        "startup",
        endpoint(
            ApiBackend::ChatCompletions,
            "startup-model",
            "https://startup.example/v1",
            100_000,
            true,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    let beta = route_snapshot(
        "beta",
        endpoint(
            ApiBackend::ChatCompletions,
            "beta-model",
            "https://beta.example/v1",
            222_000,
            false,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(vec![startup.clone(), beta.clone()], ThinkingLevel::Medium)
    .with_route_slots(startup.clone(), live.clone())
    .with_active_route(startup);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("ok")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    let outcome = prompt(&handle, "first", "before switch").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    handle
        .set_route("beta".into(), "beta-model".into())
        .await
        .unwrap();
    assert_eq!(slot_model(&live), "beta-model");
    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("rewind finished")
        .unwrap();
    assert_eq!(report.message, "rewound");
    let kept = slot_snapshot(&live);
    assert_eq!(kept.model_id, "beta-model");
    assert_eq!(kept.endpoint.context_window, 222_000);
    assert!(!kept.endpoint.accepts_images);
    assert!(
        route_rows(&handle).await.is_empty(),
        "a failed ack must not append a compensating route"
    );
    let blocked = prompt(&handle, "blocked", "nope").await;
    assert_eq!(
        blocked,
        TurnOutcome::Error {
            message: "model switch failed".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_effort_align_clears_sampling_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("after-effort")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::High),
                    thinking_map(&[
                        (ThinkingLevel::High, "high-wire"),
                        (ThinkingLevel::Low, "low-wire"),
                    ]),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::Low),
                    thinking_map(&[(ThinkingLevel::Low, "low-wire")]),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    // Let beta persist, then fail the compensating alpha save before writing.
    chat::persist_fault::fail_route_save_after(path, 1);
    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
    assert_eq!(
        handle.set_route("beta".into(), "beta-model".into()).await,
        Err("route save failed".into())
    );
    probe.reject_endpoint_updates.store(false, Ordering::SeqCst);

    handle.set_effort(ThinkingLevel::Low).await.unwrap();

    let outcome = prompt(&handle, "again", "sample").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after-effort".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    let routes = route_rows(&handle).await;
    assert_eq!(routes.last().unwrap().provider, "alpha");
    assert_eq!(routes.last().unwrap().model, "alpha-model");
    assert_eq!(routes.last().unwrap().thinking, Some(ThinkingLevel::Low));
    let requests = probe.captured_requests();
    assert_eq!(
        requests[0].reasoning,
        ReasoningRequest::Effort("low-wire".into())
    );
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_effort_during_rewind_applies_after_bind() {
    let kit = spawn_kit(vec![completed("ok"), completed("after")]).await;
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "alpha",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "alpha-model",
                    "https://alpha.example/v1",
                    111_000,
                    true,
                ),
                true,
                Some(ThinkingLevel::High),
                thinking_map(&[
                    (ThinkingLevel::High, "high-wire"),
                    (ThinkingLevel::Low, "low-wire"),
                ]),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    let outcome = prompt(&kit.handle, "first", "before").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    kit.handle.set_rewind_test_hold(Some(RewindTestHold {
        started: started.clone(),
        release: release.clone(),
    }));
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind hold");
    let (effort_tx, effort_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SetEffort {
        level: ThinkingLevel::Low,
        respond_to: effort_tx,
    });
    release.notify_one();

    let report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("rewind finished")
        .unwrap();
    assert_eq!(report.message, "rewound");
    let effort = timeout(Duration::from_secs(2), effort_rx)
        .await
        .expect("effort finished")
        .unwrap();
    assert_eq!(effort, Ok(()));
    let routes = route_rows(&kit.handle).await;
    let last = routes.last().expect("route after rewind");
    assert_eq!(last.provider, "alpha");
    assert_eq!(last.model, "alpha-model");
    assert_eq!(last.thinking, Some(ThinkingLevel::Low));
    let outcome = prompt(&kit.handle, "next", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after".into()
        }
    );
    let request = kit.probe.captured_requests().pop().unwrap();
    assert_eq!(
        request.reasoning,
        ReasoningRequest::Effort("low-wire".into())
    );
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_rewind_before_second_route_restores_first_model() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    kit.handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    false,
                    None,
                    BTreeMap::new(),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    false,
                    None,
                    BTreeMap::new(),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    let outcome = prompt(&kit.handle, "first", "before switch").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    kit.handle
        .set_route("beta".into(), "beta-model".into())
        .await
        .unwrap();
    assert_eq!(kit.sampler.model(), "beta-model");

    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("rewind finished")
        .expect("rewind reply");
    assert_eq!(report.message, "rewound");

    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes.len(), 1, "route after the cut must be dropped");
    assert_eq!(routes[0].provider, "alpha");
    assert_eq!(routes[0].model, "alpha-model");
    assert_eq!(kit.sampler.model(), "alpha-model");
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_set_model_during_rewind_returns_busy() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    kit.handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    false,
                    None,
                    BTreeMap::new(),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    false,
                    None,
                    BTreeMap::new(),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    kit.handle.set_rewind_test_hold(Some(RewindTestHold {
        started: started.clone(),
        release: release.clone(),
    }));
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind should be in progress");

    let switched = timeout(
        Duration::from_secs(2),
        kit.handle.set_route("beta".into(), "beta-model".into()),
    )
    .await;
    release.notify_one();

    assert_eq!(switched, Ok(Err("busy".into())));
    let _report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("rewind finished")
        .unwrap();
    assert_eq!(kit.sampler.model(), "alpha-model");
    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].provider, "alpha");
    assert_eq!(routes[0].model, "alpha-model");
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_switch_recomputes_thinking_from_target() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    kit.handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    true,
                    None,
                    thinking_map(&[
                        (ThinkingLevel::Low, "low-wire"),
                        (ThinkingLevel::High, "high-wire"),
                    ]),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::Medium),
                    thinking_map(&[(ThinkingLevel::Medium, "med-wire")]),
                ),
            ],
            ThinkingLevel::High,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    kit.handle.set_effort(ThinkingLevel::Low).await.unwrap();
    kit.handle
        .set_route("beta".into(), "beta-model".into())
        .await
        .unwrap();

    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes[0].thinking, Some(ThinkingLevel::High));
    assert_eq!(routes[1].thinking, Some(ThinkingLevel::Low));
    assert_eq!(routes[2].thinking, Some(ThinkingLevel::Medium));
    let outcome = prompt(&kit.handle, "target", "go").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let request = kit.probe.captured_requests().pop().unwrap();
    assert_eq!(
        request.reasoning,
        ReasoningRequest::Effort("med-wire".into())
    );
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_messages_effort_stamps_adaptive_and_off() {
    let kit = spawn_kit(vec![completed("one"), completed("two"), completed("three")]).await;
    kit.handle
        .replace_routes(
            vec![
                route_snapshot(
                    "anthropic",
                    endpoint(
                        ApiBackend::Messages,
                        "claude",
                        "https://messages.example/v1",
                        100_000,
                        true,
                    ),
                    true,
                    Some(ThinkingLevel::High),
                    thinking_map(&[
                        (ThinkingLevel::High, "max-wire"),
                        (ThinkingLevel::Off, "none"),
                    ]),
                ),
                route_snapshot(
                    "plain",
                    endpoint(
                        ApiBackend::Messages,
                        "text-only",
                        "https://plain.example/v1",
                        100_000,
                        true,
                    ),
                    false,
                    Some(ThinkingLevel::High),
                    thinking_map(&[(ThinkingLevel::High, "ignored")]),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    kit.handle
        .set_route("anthropic".into(), "claude".into())
        .await
        .unwrap();
    prompt(&kit.handle, "m1", "a").await;
    kit.handle.set_effort(ThinkingLevel::Off).await.unwrap();
    prompt(&kit.handle, "m2", "b").await;
    kit.handle
        .set_route("plain".into(), "text-only".into())
        .await
        .unwrap();
    prompt(&kit.handle, "m3", "c").await;
    let unsupported = kit.handle.set_effort(ThinkingLevel::High).await;

    let requests = kit.probe.captured_requests();
    assert_eq!(
        requests[0].reasoning,
        ReasoningRequest::MessagesAdaptive {
            effort: "max-wire".into()
        }
    );
    assert_eq!(requests[1].reasoning, ReasoningRequest::MessagesDisabled);
    assert_eq!(requests[2].reasoning, ReasoningRequest::Omit);
    assert_eq!(unsupported, Err("does not support reasoning".into()));
    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes.len(), 3);
    assert_eq!(routes[2].provider, "plain");
    assert_eq!(routes[2].thinking, None);
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_unknown_model_writes_nothing() {
    let kit = spawn_kit(vec![completed("ok")]).await;
    let model_before = kit.sampler.model();
    let window_before = kit.sampler.context_window();
    kit.handle
        .replace_routes(
            vec![route_snapshot(
                "acme",
                endpoint(
                    ApiBackend::ChatCompletions,
                    "m-1",
                    "https://one.example/v1",
                    80_000,
                    true,
                ),
                true,
                Some(ThinkingLevel::Low),
                thinking_map(&[(ThinkingLevel::Low, "low-wire")]),
            )],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");

    let err = kit.handle.set_route("acme".into(), "missing".into()).await;

    assert_eq!(err, Err("unknown model".into()));
    assert_eq!(kit.sampler.model(), model_before);
    assert_eq!(kit.sampler.context_window(), window_before);
    assert!(route_rows(&kit.handle).await.is_empty());
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_blocked_queue_completes_both_without_sampling() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn_with_writer(
        cwd.join("session.jsonl"),
        FailCompensatingWriter { armed: false },
        "sys".into(),
    )
    .await
    .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("should-not-run")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    let mut events = handle.subscribe().unwrap();
    handle
        .replace_routes(
            vec![
                route_snapshot(
                    "alpha",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "alpha-model",
                        "https://alpha.example/v1",
                        111_000,
                        true,
                    ),
                    false,
                    None,
                    BTreeMap::new(),
                ),
                route_snapshot(
                    "beta",
                    endpoint(
                        ApiBackend::ChatCompletions,
                        "beta-model",
                        "https://beta.example/v1",
                        222_000,
                        true,
                    ),
                    false,
                    None,
                    BTreeMap::new(),
                ),
            ],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
    assert_eq!(
        handle.set_route("beta".into(), "beta-model".into()).await,
        Err("route save failed".into())
    );

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_rewind_test_hold(Some(RewindTestHold {
        started: started.clone(),
        release: release.clone(),
    }));
    let (rewind_tx, rewind_rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: rewind_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind hold");

    let first = send_prompt(&handle, "q1", "one");
    let second = send_prompt(&handle, "q2", "two");
    wait_queued(&mut events, 2).await;
    release.notify_one();

    let first = timeout(Duration::from_secs(2), first)
        .await
        .expect("first queued prompt")
        .expect("first channel");
    let second = timeout(Duration::from_secs(2), second)
        .await
        .expect("second queued prompt")
        .expect("second channel");
    assert_eq!(
        first,
        TurnOutcome::Error {
            message: "model switch failed".into()
        }
    );
    assert_eq!(
        second,
        TurnOutcome::Error {
            message: "model switch failed".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    let _ = timeout(Duration::from_secs(2), rewind_rx).await;
    handle.assert_clean_retirement().await;
}

fn send_prompt(
    handle: &SessionHandle,
    prompt_id: &str,
    text: &str,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    rx
}

async fn wait_queued(events: &mut super::SessionEventReceiver, count: usize) {
    let mut seen = 0;
    while seen < count {
        let event = timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("queue event")
            .expect("event channel");
        if matches!(event, SessionEvent::PromptQueued { .. }) {
            seen += 1;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_same_model_applies_changed_endpoint() {
    let startup = route_snapshot(
        "alpha",
        endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            "https://old.example/v1",
            100_000,
            true,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let scope = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "alpha-model",
        "https://old.example/v1",
    )
    .unwrap();
    let wiring = SessionWiring::new(scope)
        .with_route_catalog(vec![startup.clone()], ThinkingLevel::Medium)
        .with_route_slots(startup.clone(), live.clone())
        .with_active_route(startup.clone());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("ok")]);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    let mut moved = startup.clone();
    moved.endpoint.base_url = "https://new.example/v1".into();
    handle
        .replace_routes(vec![moved], ThinkingLevel::Medium)
        .await
        .expect("replace routes");
    let rows_before = route_rows(&handle).await.len();
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    assert_eq!(watch.current_endpoint().base_url, "https://new.example/v1");
    assert_eq!(
        slot_snapshot(&live).endpoint.base_url,
        "https://new.example/v1"
    );
    assert_eq!(route_rows(&handle).await.len(), rows_before);
    let outcome = prompt(&handle, "after", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    let expected = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "alpha-model",
        "https://new.example/v1",
    )
    .unwrap();
    let previous = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "alpha-model",
        "https://old.example/v1",
    )
    .unwrap();
    let captured = probe.captured_requests();
    let request = captured.last().expect("sampled request");
    assert_eq!(request.provider_scope.provider_id, expected.provider_id);
    assert_ne!(request.provider_scope.provider_id, previous.provider_id);
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_same_model_endpoint_change_clamps_retained_thinking() {
    let startup = route_snapshot(
        "alpha",
        endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            "https://a.example/v1",
            100_000,
            true,
        ),
        true,
        Some(ThinkingLevel::Medium),
        thinking_map(&[(ThinkingLevel::Medium, "med-wire")]),
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let scope = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "alpha-model",
        "https://a.example/v1",
    )
    .unwrap();
    let wiring = SessionWiring::new(scope)
        .with_route_catalog(vec![startup.clone()], ThinkingLevel::Medium)
        .with_route_slots(startup.clone(), live.clone())
        .with_active_route(startup.clone());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) =
        scripted_handle(vec![completed("one"), completed("two"), completed("three")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );

    let mut moved = startup.clone();
    moved.endpoint.base_url = "https://b.example/v1".into();
    moved.thinking_map = thinking_map(&[(ThinkingLevel::Low, "low-wire")]);
    handle
        .replace_routes(vec![moved.clone()], ThinkingLevel::Medium)
        .await
        .expect("replace routes");
    let rows_before = route_rows(&handle).await.len();
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    assert_eq!(slot_startup_thinking(&live), Some(ThinkingLevel::Low));
    assert!(slot_snapshot(&live)
        .thinking_map
        .contains_key(&ThinkingLevel::Low));
    assert_eq!(route_rows(&handle).await.len(), rows_before);
    let outcome = prompt(&handle, "low", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "one".into()
        }
    );
    assert_eq!(
        probe.captured_requests().last().unwrap().reasoning,
        ReasoningRequest::Effort("low-wire".into())
    );

    let mut same_url = moved;
    same_url.thinking_map = thinking_map(&[(ThinkingLevel::High, "high-wire")]);
    handle
        .replace_routes(vec![same_url], ThinkingLevel::Medium)
        .await
        .expect("replace routes");
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    assert_eq!(slot_startup_thinking(&live), Some(ThinkingLevel::High));
    assert_eq!(
        slot_snapshot(&live)
            .thinking_map
            .get(&ThinkingLevel::High)
            .map(String::as_str),
        Some("high-wire")
    );
    let outcome = prompt(&handle, "still-low", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "two".into()
        }
    );
    assert_eq!(
        probe.captured_requests().last().unwrap().reasoning,
        ReasoningRequest::Effort("high-wire".into())
    );

    let mut off = startup.clone();
    off.endpoint.base_url = "https://c.example/v1".into();
    off.reasoning = false;
    off.thinking_map.clear();
    handle
        .replace_routes(vec![off], ThinkingLevel::Medium)
        .await
        .expect("replace routes");
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    assert_eq!(slot_startup_thinking(&live), None);
    assert!(!slot_snapshot(&live).reasoning);
    assert_eq!(route_rows(&handle).await.len(), rows_before);
    let outcome = prompt(&handle, "off", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "three".into()
        }
    );
    assert_eq!(
        probe.captured_requests().last().unwrap().reasoning,
        ReasoningRequest::Omit
    );
    handle.assert_clean_retirement().await;
}

const USAGE_STARTUP_WINDOW: u64 = 100_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_reconciliation_preserves_window_when_chat_snapshot_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat_budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
    let chat = timeout(
        Duration::from_secs(3),
        ChatStateHandle::spawn_with_environment_budget(
            cwd.join("session.jsonl"),
            "system".into(),
            None,
            Some(chat_budget.clone()),
        ),
    )
    .await
    .expect("chat startup deadline")
    .unwrap();
    let (sampler, _) = sampler::scripted_handle_with_limits(Vec::new(), USAGE_STARTUP_WINDOW, 1024);
    let mut initial_endpoint = sampler.current_endpoint();
    initial_endpoint.model = "route-window-reconcile-fixture".into();
    sampler
        .update_endpoint(initial_endpoint.clone())
        .expect("initial endpoint");
    let startup = route_snapshot("acme", initial_endpoint, false, None, BTreeMap::new());
    let mut target = startup.clone();
    target.endpoint.context_window = 200_000;
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        startup.model_id.clone(),
    ))
    .with_route_catalog(vec![target.clone()], ThinkingLevel::Medium)
    .with_active_route(startup.clone())
    .with_route_slots(startup, live.clone())
    .with_skills(skills::SkillsConfig {
        enabled: false,
        ..Default::default()
    });
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let exit = handle.actor_exit_probe();
    let commands = handle.command_sender();
    let mut task = tokio::spawn(async move {
        let mut events = handle.subscribe().expect("event receiver");
        timeout(Duration::from_secs(2), handle.config_snapshot())
            .await
            .unwrap()
            .unwrap();
        let mut startup_drained = false;
        for _ in 0..512 {
            match events.try_recv() {
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    startup_drained = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("startup receiver closed")
                }
            }
        }
        assert!(startup_drained, "startup queue did not drain");
        let before = chat_budget.snapshot();
        let pressure = chat_budget
            .try_reserve(
                before.max_items - before.items,
                before.max_bytes - before.bytes,
            )
            .expect("chat pressure reservation");
        let rejected = timeout(Duration::from_secs(2), chat.model_context_usage_snapshot())
            .await
            .expect("chat snapshot deadline")
            .is_err();
        let route_ok = timeout(
            Duration::from_secs(2),
            handle.set_route(target.route_name, target.model_id),
        )
        .await
        .expect("route deadline")
        .is_ok();
        timeout(Duration::from_secs(2), handle.config_snapshot())
            .await
            .unwrap()
            .unwrap();
        let mut windows = 0usize;
        let mut usages = 0usize;
        let mut drained = false;
        for _ in 0..512 {
            match events.try_recv() {
                Ok(event) => match (events.last_usage_origin(), event) {
                    (
                        Some(super::RouteUsageOrigin::Window),
                        SessionEvent::ModelWindows {
                            context_window: 200_000,
                            ..
                        },
                    ) => windows += 1,
                    (Some(super::RouteUsageOrigin::Usage { .. }), SessionEvent::Usage { .. }) => {
                        usages += 1
                    }
                    _ => {}
                },
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    drained = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("route receiver closed")
                }
            }
        }
        let live_window = slot_snapshot(&live).endpoint.context_window;
        drop(pressure);
        (rejected, route_ok, windows, usages, drained, live_window)
    });
    let outcome = timeout(Duration::from_secs(10), &mut task).await;
    let abort_joined = if outcome.is_err() {
        task.abort();
        matches!(timeout(Duration::from_secs(3), &mut task).await, Ok(Err(error)) if error.is_cancelled())
    } else {
        true
    };
    let _ = commands.send(SessionCommand::Shutdown);
    let exited = timeout(Duration::from_secs(3), async {
        while !exit.exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !exited || !abort_joined {
        eprintln!("route snapshot failure cleanup unconfirmed");
    }
    let (rejected, route_ok, windows, usages, drained, live_window) = match outcome {
        Ok(Ok(observed)) => observed,
        Ok(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Ok(Err(_)) => panic!("route snapshot failure task ended unexpectedly"),
        Err(_) => panic!("route snapshot failure deadline exceeded"),
    };
    assert!(exited && abort_joined && rejected && !route_ok && drained && live_window == 200_000,
        "route snapshot failure fixture inconclusive: exited={exited} abort_joined={abort_joined} rejected={rejected} route_ok={route_ok} drained={drained} live_aligned={}", live_window == 200_000);
    assert!(
        windows == 1 && usages == 0,
        "route snapshot rejection lost the standalone window: windows={windows} usages={usages}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_notification_conflict_requires_route_retry() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let replacement = Arc::new(Mutex::new(None));
    let chat = timeout(
        Duration::from_secs(3),
        ChatStateHandle::spawn_with_writer(
            cwd.join("session.jsonl"),
            SwitchRouteDeliveryWriter(replacement.clone()),
            "sys".into(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let (sampler, _) = sampler::scripted_handle_with_limits(Vec::new(), USAGE_STARTUP_WINDOW, 1024);
    let startup = route_snapshot(
        "acme",
        sampler.current_endpoint(),
        false,
        None,
        BTreeMap::new(),
    );
    let mut target = startup.clone();
    target.model_id = "next-model".into();
    target.endpoint.model = target.model_id.clone();
    target.reasoning = true;
    target.thinking_map = thinking_map(&[
        (ThinkingLevel::Medium, "medium"),
        (ThinkingLevel::High, "high"),
    ]);
    let budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
    let admission = super::EventProcessingAdmission::new(budget.clone(), |_, _| {
        super::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 64,
            retained_growth: 0,
        }
    })
    .unwrap();
    let policy = super::EventDeliveryPolicy::ReliablePrepared(budget, admission.clone());
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        startup.model_id.clone(),
    ))
    .with_route_catalog(vec![startup.clone(), target.clone()], ThinkingLevel::Medium)
    .with_active_route(startup)
    .with_delivery_policy(policy.clone());
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler.clone(),
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let mut events = handle.subscribe().unwrap();
    let observed = timeout(Duration::from_secs(8), async {
        handle.config_snapshot().await.unwrap();
        while events.try_recv().is_ok() {
            events.finish_write();
        }
        let producer = handle
            .frozen_event_sender_for_test()
            .expect("route event producer");
        *replacement.lock().unwrap() = Some(producer.clone());
        let result = handle
            .set_route(target.route_name.clone(), target.model_id.clone())
            .await;
        assert!(
            result
                .as_ref()
                .err()
                .is_some_and(|error| error == "route notification unconfirmed"),
            "route conflict result"
        );
        assert!(
            replacement.lock().unwrap().is_none(),
            "writer did not switch delivery policy"
        );
        assert!(
            sampler.current_endpoint() == target.endpoint,
            "target endpoint after post-commit conflict"
        );
        assert!(
            route_rows(&handle)
                .await
                .last()
                .is_some_and(|row| row.model == target.model_id),
            "target row after post-commit conflict"
        );
        assert!(
            handle
                .set_effort(ThinkingLevel::High)
                .await
                .as_ref()
                .err()
                .is_some_and(|error| {
                    error == "route publication unconfirmed; reselect the route"
                }),
            "effort write bypassed unconfirmed route"
        );
        while events.try_recv().is_ok() {
            assert!(
                events.last_usage_origin().is_none(),
                "route conflict published a partial refresh"
            );
            events.finish_write();
        }
        assert_eq!(admission.pending_claims_for_test(), 0);

        producer.with_policy(policy);
        assert!(
            handle
                .set_route(target.route_name, target.model_id)
                .await
                .is_ok(),
            "route retry"
        );
        let mut published = Vec::new();
        while events.try_recv().is_ok() {
            published.extend(events.last_usage_origin());
            events.finish_write();
        }
        assert!(
            matches!(
                published.as_slice(),
                [
                    super::RouteUsageOrigin::Window,
                    super::RouteUsageOrigin::Usage { .. }
                ]
            ),
            "route retry did not publish the exact pair"
        );
        assert!(
            handle.set_effort(ThinkingLevel::High).await.is_ok(),
            "route retry did not release effort"
        );
    })
    .await;
    drop(events);
    assert!(
        matches!(
            timeout(Duration::from_secs(3), handle.shutdown()).await,
            Ok(Ok(()))
        ),
        "route conflict fixture shutdown"
    );
    observed.expect("route conflict observation deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_usage_processing_rejection_precedes_route_side_effect() {
    observe_route_usage_admission(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_cancellation_during_usage_admission_precedes_route_side_effect() {
    observe_route_usage_admission(true).await;
}

async fn observe_route_usage_admission(cancel_on_usage: bool) {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = timeout(
        Duration::from_secs(3),
        ChatStateHandle::spawn_with_writer(
            cwd.join("session.jsonl"),
            tokio::io::sink(),
            "system".into(),
        ),
    )
    .await
    .expect("chat startup deadline")
    .unwrap();
    let (sampler, _) = sampler::scripted_handle_with_limits(Vec::new(), USAGE_STARTUP_WINDOW, 1024);
    let startup = route_snapshot(
        "acme",
        sampler.current_endpoint(),
        false,
        None,
        BTreeMap::new(),
    );
    let mut target = startup.clone();
    target.model_id = "next-model".into();
    target.endpoint.model = target.model_id.clone();
    let watch = sampler.clone();
    let budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
    let reject_usage = Arc::new(AtomicBool::new(false));
    let rejected_estimates = Arc::new(AtomicUsize::new(0));
    let cancel = tokio_util::sync::CancellationToken::new();
    let admission = super::EventProcessingAdmission::new(budget.clone(), {
        let reject_usage = reject_usage.clone();
        let rejected_estimates = rejected_estimates.clone();
        let cancel = cancel.clone();
        move |event, _| {
            let reject =
                reject_usage.load(Ordering::SeqCst) && matches!(event, SessionEvent::Usage { .. });
            if reject {
                rejected_estimates.fetch_add(1, Ordering::SeqCst);
                if cancel_on_usage {
                    cancel.cancel();
                }
            }
            super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: if reject && !cancel_on_usage {
                    16 * 1024 * 1024
                } else if matches!(event, SessionEvent::ModelWindows { .. }) {
                    128
                } else {
                    0
                },
                retained_growth: 0,
            }
        }
    })
    .unwrap();
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        startup.model_id.clone(),
    ))
    .with_route_catalog(vec![startup.clone(), target.clone()], ThinkingLevel::Medium)
    .with_active_route(startup)
    .with_delivery_policy(super::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ))
    .with_skills(skills::SkillsConfig {
        enabled: false,
        ..Default::default()
    });
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let exit = handle.actor_exit_probe();
    let commands = handle.command_sender();
    let mut task = tokio::spawn(async move {
        let mut events = handle.subscribe().unwrap();
        timeout(Duration::from_secs(2), handle.config_snapshot())
            .await
            .unwrap()
            .unwrap();
        let mut empty = false;
        for _ in 0..2048 {
            match events.try_recv() {
                Ok(_) => {
                    if let Some(token) = events.last_write_token() {
                        events.finish_write_token(token);
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    empty = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("startup receiver closed")
                }
            }
        }
        assert!(
            empty && admission.pending_claims_for_test() == 0,
            "startup claims did not retire"
        );
        let old_endpoint = watch.current_endpoint();
        let target_endpoint = target.endpoint.clone();
        let rows_before = timeout(Duration::from_secs(2), route_rows(&handle))
            .await
            .expect("route history baseline deadline");
        let budget_before = budget.snapshot();
        reject_usage.store(true, Ordering::SeqCst);
        let result = timeout(Duration::from_secs(2), async {
            if cancel_on_usage {
                handle
                    .submit_config(
                        super::SessionConfigChange::Route {
                            provider: target.route_name,
                            model: target.model_id,
                        },
                        cancel,
                    )
                    .await
                    .map(|_| ())
            } else {
                handle.set_route(target.route_name, target.model_id).await
            }
        })
        .await;
        let route_result = match result {
            Ok(Ok(())) => 1_u8,
            Ok(Err(_)) => 2,
            Err(_) => 3,
        };
        timeout(Duration::from_secs(2), handle.config_snapshot())
            .await
            .unwrap()
            .unwrap();
        let endpoint = watch.current_endpoint();
        let endpoint_unchanged = endpoint == old_endpoint;
        let endpoint_is_target = endpoint == target_endpoint;
        let rows_after = timeout(Duration::from_secs(2), route_rows(&handle))
            .await
            .expect("route history observation deadline");
        let rows_unchanged = rows_before == rows_after;
        let mut windows = 0usize;
        let mut usages = 0usize;
        let mut windows_with_token_workspace = 0usize;
        let mut windows_with_source = 0usize;
        let mut tokens_retired = 0usize;
        let mut drained = false;
        for _ in 0..2048 {
            match events.try_recv() {
                Ok(event) => {
                    assert!(
                        !matches!(event, SessionEvent::ConfigCommitted { .. }),
                        "aborted route published a config notification"
                    );
                    match events.last_usage_origin() {
                        Some(super::RouteUsageOrigin::Window) => {
                            windows += 1;
                            let token = events.last_write_token();
                            windows_with_token_workspace += usize::from(
                                token.is_some() && events.processing_workspace(token).is_some(),
                            );
                            windows_with_source += usize::from(events.last_source().is_some());
                        }
                        Some(super::RouteUsageOrigin::Usage { .. }) => usages += 1,
                        None => {}
                    }
                    if let Some(token) = events.last_write_token() {
                        events.finish_write_token(token);
                        tokens_retired += 1;
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    drained = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("route receiver closed")
                }
            }
        }
        let claims_retired = admission.pending_claims_for_test() == 0;
        let budget_restored = budget.snapshot() == budget_before;
        (
            route_result,
            endpoint_unchanged,
            endpoint_is_target,
            rows_unchanged,
            rejected_estimates.load(Ordering::SeqCst),
            windows,
            usages,
            windows_with_token_workspace,
            windows_with_source,
            tokens_retired,
            drained,
            claims_retired,
            budget_restored,
        )
    });
    let outcome = timeout(Duration::from_secs(10), &mut task).await;
    let abort_joined = if outcome.is_err() {
        task.abort();
        matches!(timeout(Duration::from_secs(3), &mut task).await, Ok(Err(error)) if error.is_cancelled())
    } else {
        true
    };
    let _ = commands.send(SessionCommand::Shutdown);
    let exited = timeout(Duration::from_secs(3), async {
        while !exit.exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !exited || !abort_joined {
        eprintln!("route processing test cleanup: actor or test task termination unconfirmed");
    }
    let (
        route_result,
        endpoint_unchanged,
        endpoint_is_target,
        rows_unchanged,
        rejected,
        windows,
        usages,
        paid_windows,
        sourced_windows,
        retired,
        drained,
        claims_retired,
        budget_restored,
    ) = match outcome {
        Ok(Ok(observed)) => observed,
        Ok(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Ok(Err(_)) => panic!("route processing test task ended unexpectedly"),
        Err(_) => panic!("route processing test deadline exceeded"),
    };
    assert!(
        exited
            && abort_joined
            && drained
            && rejected > 0
            && claims_retired
            && paid_windows == windows
            && retired >= windows,
        "route processing fixture was inconclusive"
    );
    assert!(route_result == 2 && endpoint_unchanged && rows_unchanged && windows == 0 && usages == 0 && budget_restored,
        "processing rejection did not precede route side effect; route_result={route_result} unchanged={endpoint_unchanged} target={endpoint_is_target} rows_unchanged={rows_unchanged} window_count={windows} usage_count={usages} paid_window_count={paid_windows} sourced_window_count={sourced_windows} retired_token_count={retired} budget_restored={budget_restored}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_switch_with_full_reliable_outbox_reports_fresh_usage() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = timeout(
        Duration::from_secs(3),
        ChatStateHandle::spawn_with_writer(
            cwd.join("session.jsonl"),
            tokio::io::sink(),
            "system".into(),
        ),
    )
    .await
    .expect("chat startup deadline")
    .unwrap();
    let (sampler, _) = sampler::scripted_handle_with_limits(Vec::new(), USAGE_STARTUP_WINDOW, 1024);
    let startup = route_snapshot(
        "acme",
        sampler.current_endpoint(),
        false,
        None,
        BTreeMap::new(),
    );
    let mut target = startup.clone();
    target.model_id = "next-model".into();
    target.endpoint.model = target.model_id.clone();
    let watch = sampler.clone();
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        startup.model_id.clone(),
    ))
    .with_route_catalog(vec![startup.clone(), target.clone()], ThinkingLevel::Medium)
    .with_active_route(startup)
    .with_delivery_policy(super::EventDeliveryPolicy::Reliable(
        protocol::ContentBudget::new(8, 8192),
    ))
    .with_skills(skills::SkillsConfig {
        enabled: false,
        ..Default::default()
    });
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let exit = handle.actor_exit_probe();
    let commands = handle.command_sender();
    let mut test_task = tokio::spawn(async move {
        let mut events = handle.subscribe().unwrap();
        timeout(Duration::from_secs(2), handle.config_snapshot())
            .await
            .unwrap()
            .unwrap();
        let mut startup_drained = false;
        for _ in 0..2048 {
            match events.try_recv() {
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    startup_drained = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("startup receiver closed")
                }
            }
        }
        assert!(startup_drained, "startup queue did not drain within limit");
        let sender = handle.frozen_event_sender_for_test().unwrap();
        let mut count = 0;
        let mut budget_full = false;
        for _ in 0..2048 {
            match sender.send(crate::CacheUsageSnapshot::default().event(1)) {
                Ok(()) => count += 1,
                Err(super::SessionSendError::Budget(_)) => {
                    budget_full = true;
                    break;
                }
                Err(super::SessionSendError::Closed(_)) => panic!("receiver closed during fill"),
            }
        }
        assert!(
            budget_full && count == 1024,
            "reliable control outbox did not reach its 1024-item cap"
        );
        let old_endpoint = watch.current_endpoint();
        let result = timeout(
            Duration::from_secs(2),
            handle.set_route(target.route_name.clone(), target.model_id.clone()),
        )
        .await;
        assert!(
            matches!(result, Ok(Err(_))),
            "full outbox must reject the route switch"
        );
        assert_eq!(
            watch.current_endpoint(),
            old_endpoint,
            "rejected route changed sampler endpoint"
        );
        let mut route_window = false;
        let mut route_usage = false;
        for _ in 0..count {
            events.try_recv().expect("injected control event missing");
            assert_eq!(events.last_usage_origin(), None);
        }
        let retry = timeout(
            Duration::from_secs(2),
            handle.set_route(target.route_name, target.model_id.clone()),
        )
        .await;
        assert!(
            matches!(retry, Ok(Ok(()))) && watch.current_endpoint() == target.endpoint,
            "route retry did not commit"
        );
        // Verify that the actor processed a later mailbox command after freeing capacity.
        timeout(Duration::from_secs(2), handle.config_snapshot())
            .await
            .expect("actor barrier timed out")
            .expect("actor barrier failed");
        let mut drained = false;
        for _ in 0..2048 {
            match events.try_recv() {
                Ok(_) => match events.last_usage_origin() {
                    Some(super::RouteUsageOrigin::Window) => route_window = true,
                    Some(super::RouteUsageOrigin::Usage { .. }) => route_usage = true,
                    None => {}
                },
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    drained = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("receiver closed after barrier")
                }
            }
        }
        assert!(drained, "post-barrier queue did not drain within limit");
        assert!(
            route_window && route_usage,
            "committed route did not publish both fresh usage events by the mailbox barrier"
        );
    });
    let outcome = timeout(Duration::from_secs(10), &mut test_task).await;
    if outcome.is_err() {
        test_task.abort();
        let _ = timeout(Duration::from_secs(3), &mut test_task).await;
    }
    let _ = commands.send(SessionCommand::Shutdown);
    let exited = timeout(Duration::from_secs(3), async {
        while !exit.exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !exited {
        eprintln!("route test cleanup: actor mailbox did not close");
    }
    match outcome {
        Ok(Ok(())) => assert!(exited, "session actor did not exit"),
        Ok(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Ok(Err(_)) => panic!("route test task ended unexpectedly"),
        Err(_) => panic!("route test deadline exceeded"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_switch_emits_usage_with_changed_window() {
    assert_route_switch_emits_current_usage(200_000, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_switch_emits_usage_with_unchanged_window() {
    assert_route_switch_emits_current_usage(USAGE_STARTUP_WINDOW, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_switch_without_live_slot_marks_fresh_usage() {
    assert_route_switch_emits_current_usage(USAGE_STARTUP_WINDOW, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_switch_without_live_slot_marks_changed_window() {
    assert_route_switch_emits_current_usage(200_000, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unaligned_first_window_remains_ordinary() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn_with_writer(
        cwd.join("session.jsonl"),
        tokio::io::sink(),
        "system".into(),
    )
    .await
    .unwrap();
    let (sampler, _) = sampler::scripted_handle_with_limits(Vec::new(), USAGE_STARTUP_WINDOW, 1024);
    let startup = route_snapshot(
        "acme",
        sampler.current_endpoint(),
        false,
        None,
        BTreeMap::new(),
    );
    let mut other = startup.clone();
    other.model_id = "uncommitted-model".into();
    other.endpoint.model = other.model_id.clone();
    let live = Arc::new(Mutex::new(other.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        startup.model_id.clone(),
    ))
    .with_route_slots(startup, live.clone())
    .with_skills(skills::SkillsConfig {
        enabled: false,
        ..Default::default()
    });
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let mut events = handle.subscribe().unwrap();
    handle.config_snapshot().await.expect("startup completed");
    let mut windows = 0;
    while let Ok(event) = events.try_recv() {
        if matches!(
            event,
            SessionEvent::ModelWindows {
                context_window: USAGE_STARTUP_WINDOW,
                ..
            }
        ) {
            assert_eq!(events.last_usage_origin(), None);
            windows += 1;
        }
    }
    assert_eq!(
        windows, 2,
        "initial usage and first runtime window must remain visible"
    );
    assert_eq!(slot_model(&live), other.model_id);
    handle.assert_clean_retirement().await;
}

async fn assert_route_switch_emits_current_usage(target_window: u64, with_live_slot: bool) {
    const COMPLETION_WINDOW: u32 = 1024;
    const SYSTEM: &str = "system context";
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn_with_writer(
        cwd.join("session.jsonl"),
        tokio::io::sink(),
        SYSTEM.into(),
    )
    .await
    .unwrap();
    let (sampler, probe) =
        sampler::scripted_handle_with_limits(Vec::new(), USAGE_STARTUP_WINDOW, COMPLETION_WINDOW);
    let startup = route_snapshot(
        "acme",
        sampler.current_endpoint(),
        false,
        None,
        BTreeMap::new(),
    );
    let mut target = startup.clone();
    target.model_id = "next-model".into();
    target.endpoint.model = target.model_id.clone();
    target.endpoint.context_window = target_window;
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        startup.model_id.clone(),
    ))
    .with_route_catalog(vec![startup.clone(), target.clone()], ThinkingLevel::Medium)
    .with_active_route(startup.clone())
    .with_skills(skills::SkillsConfig {
        enabled: false,
        ..Default::default()
    });
    let wiring = if with_live_slot {
        wiring.with_route_slots(startup, live.clone())
    } else {
        wiring
    };
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let mut events = handle.subscribe().unwrap();
    // The actor publishes its startup events before handling mailbox requests.
    handle.config_snapshot().await.expect("startup completed");
    while events.try_recv().is_ok() {}

    let prior_context = ConversationItem::user("existing user message");
    let legacy_item_estimate =
        chat::estimate_items_tokens(&[ConversationItem::system(SYSTEM), prior_context.clone()]);
    chat.push_item(prior_context).await.unwrap();
    assert!(chat
        .usage_snapshot()
        .await
        .unwrap()
        .authoritative_total
        .is_none());

    handle
        .set_route(target.route_name, target.model_id.clone())
        .await
        .expect("route switch committed");
    assert_eq!(watch.current_endpoint(), target.endpoint);
    if with_live_slot {
        assert_eq!(slot_model(&live), target.model_id);
    }
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);

    let actual = timeout(Duration::from_secs(2), async {
        let mut windows = None;
        loop {
            match events.recv().await {
                Some(SessionEvent::ModelWindows {
                    context_window,
                    context_window_known,
                    max_completion_tokens,
                    ..
                }) => {
                    assert_eq!(
                        events.last_usage_origin(),
                        Some(super::RouteUsageOrigin::Window)
                    );
                    windows = Some(SessionEvent::ModelWindows {
                        context_window,
                        context_window_known,
                        max_completion_tokens,
                    });
                }
                Some(SessionEvent::Usage { used_tokens, .. }) => {
                    assert_eq!(
                        events.last_usage_origin(),
                        Some(super::RouteUsageOrigin::Usage {
                            context_window: target_window
                        })
                    );
                    return (windows, used_tokens);
                }
                Some(_) => {}
                None => panic!("session events closed"),
            }
        }
    })
    .await
    .expect("missing current usage after committed route switch");
    // Prompt templates and tool descriptions can change independently of
    // route events. Compare against a fresh projection of the committed route.
    let report = handle.context_snapshot().await.unwrap();
    assert_eq!(report.estimate, Some(actual.1));
    assert!(!report.provider);
    assert!(actual.1 > legacy_item_estimate);
    let committed = handle.config_snapshot().await.expect("committed config");
    assert_committed_window(actual.0.as_ref().expect("committed window"), &committed);
    assert_eq!(
        actual.0.as_ref().map(|event| match event {
            SessionEvent::ModelWindows {
                context_window,
                max_completion_tokens,
                ..
            } => (*context_window, *max_completion_tokens),
            _ => unreachable!(),
        }),
        Some((target_window, COMPLETION_WINDOW))
    );
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovered_windows_patch_live_slot_without_resetting_on_reselect() {
    let mut startup = route_snapshot(
        "alpha",
        endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            "https://old.example/v1",
            100_000,
            true,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    startup.endpoint.context_window_overridden = false;
    startup.endpoint.max_completion_tokens_overridden = false;
    let live = Arc::new(Mutex::new(startup.clone()));
    let scope = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "alpha-model",
        "https://old.example/v1",
    )
    .unwrap();
    let wiring = SessionWiring::new(scope)
        .with_route_catalog(vec![startup.clone()], ThinkingLevel::Medium)
        .with_route_slots(startup.clone(), live.clone())
        .with_active_route(startup.clone());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _probe) = scripted_handle(vec![completed("ok")]);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    let mut events = handle.subscribe().unwrap();
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    while events.try_recv().is_ok() {}
    watch.test_set_runtime_windows(12_345, 67);
    let found = timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::ModelWindows {
                    context_window,
                    max_completion_tokens,
                    ..
                }) => return (context_window, max_completion_tokens),
                Some(_) => {}
                None => panic!("session events closed"),
            }
        }
    })
    .await
    .expect("discovered windows");
    assert_eq!(found, (12_345, 67));
    let patched = slot_snapshot(&live);
    assert_eq!(patched.endpoint.context_window, 12_345);
    assert_eq!(patched.endpoint.max_completion_tokens, 67);
    assert!(patched.endpoint.accepts_images);
    assert!(!patched.endpoint.context_window_overridden);
    assert!(!patched.endpoint.max_completion_tokens_overridden);
    assert_eq!(watch.current_endpoint().context_window, 100_000);
    assert_eq!(watch.current_endpoint().max_completion_tokens, 1024);

    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    let kept = slot_snapshot(&live);
    assert_eq!(kept.endpoint.context_window, 12_345);
    assert_eq!(kept.endpoint.max_completion_tokens, 67);
    handle.assert_clean_retirement().await;
}

#[test]
fn route_endpoint_aligned_checks_header_values_and_models_inherit() {
    let ep = endpoint(
        ApiBackend::ChatCompletions,
        "shared-model",
        "https://provider.example/v1",
        64_000,
        true,
    );
    let live = route_snapshot("alpha", ep.clone(), false, None, BTreeMap::new());
    assert!(super::route_endpoint_aligned(
        "alpha",
        "shared-model",
        &live,
        &ep
    ));

    let mut diff_header_values = ep.clone();
    diff_header_values.header_values = sampler::HeaderValues::Config;
    assert_ne!(
        diff_header_values.header_values,
        live.endpoint.header_values
    );
    assert!(!super::route_endpoint_aligned(
        "alpha",
        "shared-model",
        &live,
        &diff_header_values
    ));

    let mut diff_inherit = ep;
    diff_inherit.models_inherit_request_config = !diff_inherit.models_inherit_request_config;
    assert!(!super::route_endpoint_aligned(
        "alpha",
        "shared-model",
        &live,
        &diff_inherit
    ));
}

fn cached_route_config() -> sampler::SamplerConfig {
    sampler::SamplerConfig {
        base_url: "https://cached.example/v1".into(),
        api_key: None,
        model: "alpha-model".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: sampler::DEFAULT_CONTEXT_WINDOW,
        context_window_overridden: false,
        max_completion_tokens: 1024,
        max_completion_tokens_overridden: false,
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
        provider_scope: sampler::derive_provider_scope(
            ApiBackend::ChatCompletions,
            Some("alpha"),
            "alpha-model",
            "https://cached.example/v1",
        )
        .unwrap(),
        generation: 0,
    }
}

#[tokio::test]
async fn config_notification_reads_auth_outside_catalog_callback() {
    use std::sync::atomic::AtomicBool;
    struct Access {
        authority: sampler::SamplingAuthority,
        reading_catalog: AtomicBool,
        reads: std::sync::atomic::AtomicUsize,
    }
    impl sampler::SamplingAccess for Access {
        fn owner(&self) -> sampler::SamplingOwner {
            self.authority.owner()
        }
        fn begin_turn(
            &self,
            _: &ProviderScope,
        ) -> Result<sampler::SamplingPermit, sampler::SamplingAccessError> {
            Err(sampler::SamplingAccessError::AuthRequired)
        }
        fn is_current(&self, _: &sampler::SamplingPermit) -> bool {
            false
        }
        fn directory_seed(&self, _: &ProviderScope) -> Option<sampler::DirectorySeed> {
            assert!(
                !self.reading_catalog.load(Ordering::SeqCst),
                "auth lock under catalog read lock"
            );
            self.reads.fetch_add(1, Ordering::SeqCst);
            None
        }
    }
    let access = Arc::new(Access {
        authority: sampler::SamplingAuthority::new(),
        reading_catalog: AtomicBool::new(false),
        reads: Default::default(),
    });
    let cfg = cached_route_config();
    let scope = cfg.provider_scope.clone();
    let sampler = SamplerHandle::spawn_with_access(cfg, access.clone());
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("config.jsonl"), "sys".into())
        .await
        .unwrap();
    let entered = Arc::new(AtomicBool::new(false));
    let wiring = SessionWiring::new(scope).with_disabled_providers({
        let entered = entered.clone();
        let access = access.clone();
        move |visit| {
            entered.store(true, Ordering::SeqCst);
            access.reading_catalog.store(true, Ordering::SeqCst);
            visit(&Default::default());
            access.reading_catalog.store(false, Ordering::SeqCst);
        }
    });
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    let _events = handle.subscribe().unwrap();
    let before = access.reads.load(Ordering::SeqCst);
    let config = timeout(
        Duration::from_secs(3),
        handle.submit_config(
            super::SessionConfigChange::AutoCompactThreshold(80),
            tokio_util::sync::CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(config.compact_threshold, 80);
    assert!(entered.load(Ordering::SeqCst));
    assert!(access.reads.load(Ordering::SeqCst) > before);
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reported_zero_does_not_follow_model_switch() {
    let mut response = ConversationResponse::assistant("done", vec![]);
    response.usage = Some(protocol::TokenUsage {
        total_tokens: Some(0),
        completeness: protocol::UsageCompleteness::Complete,
        ..Default::default()
    });
    let kit = spawn_kit(vec![ScriptedResponse::Events(vec![
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])])
    .await;
    let mut events = kit.handle.subscribe().unwrap();
    let target = route_snapshot(
        "target",
        endpoint(
            ApiBackend::ChatCompletions,
            "other",
            "https://target.example/v1",
            32000,
            true,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    kit.handle
        .replace_routes(vec![target], ThinkingLevel::Medium)
        .await
        .unwrap();
    assert!(matches!(
        prompt(&kit.handle, "a", "hello").await,
        TurnOutcome::Completed { .. }
    ));
    assert!(
        kit.handle
            .context_snapshot()
            .await
            .unwrap()
            .cache
            .reported_zero
    );
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    kit.handle
        .set_route("target".into(), "other".into())
        .await
        .unwrap();
    let report = kit.handle.context_snapshot().await.unwrap();
    assert!(!report.cache.reported_zero);
    let mut received_usage = false;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Usage { reported_zero, .. } = event {
            assert!(!reported_zero);
            received_usage = true;
        }
        events.finish_write();
    }
    assert!(received_usage);
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_refresh_uses_cached_sampler_window_for_unoverridden_target() {
    let cfg = cached_route_config();
    let sampler = sampler::SamplerHandle::spawn_named(cfg.clone(), "alpha".into());
    sampler.test_set_runtime_windows(256_000, 512);
    let mut startup_ep = sampler.current_endpoint();
    startup_ep.context_window = sampler::DEFAULT_CONTEXT_WINDOW;
    startup_ep.context_window_overridden = false;
    startup_ep.max_completion_tokens = 1024;
    startup_ep.max_completion_tokens_overridden = false;
    let startup = route_snapshot("alpha", startup_ep, false, None, BTreeMap::new());
    let mut target = startup.clone();
    // Flip accepts_images so apply_set_route commits through prepare_route_refresh
    // while keeping the exact same unoverridden SourceId and model.
    target.endpoint.accepts_images = !startup.endpoint.accepts_images;
    let live = Arc::new(Mutex::new(startup.clone()));
    let budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
    let admission = super::EventProcessingAdmission::new(budget.clone(), |_, _| {
        super::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 64,
            retained_growth: 0,
        }
    })
    .unwrap();
    let policy = super::EventDeliveryPolicy::ReliablePrepared(budget, admission);
    let wiring = SessionWiring::new(cfg.provider_scope)
        .with_route_catalog(vec![target], ThinkingLevel::Medium)
        .with_route_slots(startup.clone(), live)
        .with_active_route(startup)
        .with_delivery_policy(policy)
        .with_skills(skills::SkillsConfig {
            enabled: false,
            ..Default::default()
        });
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let mut events = handle.subscribe().unwrap();
    handle.config_snapshot().await.unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }

    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .expect("route refresh with cached window");

    let (win_event, usage_origin) = timeout(Duration::from_secs(2), async {
        let mut saw_window = None;
        loop {
            match events.recv().await {
                Some(SessionEvent::ModelWindows {
                    context_window,
                    context_window_known,
                    max_completion_tokens,
                }) => {
                    let origin = events.last_usage_origin();
                    events.finish_write();
                    if origin == Some(super::RouteUsageOrigin::Window) {
                        saw_window =
                            Some((context_window, context_window_known, max_completion_tokens));
                    }
                }
                Some(SessionEvent::Usage { .. }) => {
                    let origin = events.last_usage_origin();
                    events.finish_write();
                    if let Some(window) = saw_window {
                        return (window, origin);
                    }
                }
                Some(_) => events.finish_write(),
                None => panic!("events closed"),
            }
        }
    })
    .await
    .expect("route refresh pair");

    assert_eq!(win_event, (256_000, true, 1024));
    assert_eq!(
        usage_origin,
        Some(super::RouteUsageOrigin::Usage {
            context_window: 256_000
        })
    );
    let snap = handle.config_snapshot().await.unwrap();
    assert_eq!(snap.known_context_window(), Some(256_000));
    assert_eq!(snap.context_window, 256_000);
    assert!(snap.context_window_known);
    assert_committed_window(
        &SessionEvent::ModelWindows {
            context_window: win_event.0,
            context_window_known: win_event.1,
            max_completion_tokens: win_event.2,
        },
        &snap,
    );
    handle.assert_clean_retirement().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_discovery_between_reservation_and_confirmation_commits_known_window() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models_url = format!("http://{}/v1/models", listener.local_addr().unwrap());
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (response_tx, response_rx) = oneshot::channel();
    let discovery_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("discovery connection");
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut chunk).await.expect("discovery request");
            assert!(count > 0, "discovery request ended before headers");
            request.extend_from_slice(&chunk[..count]);
        }
        started_tx.send(()).expect("discovery start receiver");
        release_rx.await.expect("discovery release");
        let body = r#"{"data":[{"id":"target-model","context_window":256000}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("discovery response");
        response_tx.send(()).expect("discovery response receiver");
    });

    let startup_endpoint = endpoint(
        ApiBackend::ChatCompletions,
        "startup-model",
        "https://startup.example/v1",
        100_000,
        true,
    );
    let startup = route_snapshot(
        "alpha",
        startup_endpoint.clone(),
        false,
        None,
        BTreeMap::new(),
    );
    let mut target_endpoint = endpoint(
        ApiBackend::ChatCompletions,
        "target-model",
        "https://target.example/v1",
        256_000,
        true,
    );
    target_endpoint.context_window_overridden = false;
    target_endpoint.model_discovery = true;
    target_endpoint.models_url = Some(models_url);
    let target = route_snapshot(
        "alpha",
        target_endpoint.clone(),
        false,
        None,
        BTreeMap::new(),
    );

    let sampler_config = sampler::SamplerConfig {
        base_url: startup_endpoint.base_url.clone(),
        api_key: None,
        model: startup_endpoint.model.clone(),
        api_backend: startup_endpoint.api_backend,
        auth_scheme: startup_endpoint.auth_scheme,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: startup_endpoint.context_window,
        context_window_overridden: startup_endpoint.context_window_overridden,
        max_completion_tokens: startup_endpoint.max_completion_tokens,
        max_completion_tokens_overridden: startup_endpoint.max_completion_tokens_overridden,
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
        provider_scope: sampler::derive_provider_scope(
            startup_endpoint.api_backend,
            Some("alpha"),
            startup_endpoint.model.clone(),
            &startup_endpoint.base_url,
        )
        .unwrap(),
        generation: 0,
    };
    let sampler = SamplerHandle::spawn_named(sampler_config.clone(), "alpha".into());
    let initial_preview = sampler.preview_windows("alpha", &target_endpoint);
    assert_eq!(initial_preview.windows.context_window, 256_000);
    assert!(!initial_preview.windows.context_window_known);

    let live = Arc::new(Mutex::new(startup.clone()));
    let budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
    let admission = super::EventProcessingAdmission::new(budget.clone(), |_, _| {
        super::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 64,
            retained_growth: 0,
        }
    })
    .unwrap();
    let policy = super::EventDeliveryPolicy::ReliablePrepared(budget, admission);
    let wiring = SessionWiring::new(sampler_config.provider_scope.clone())
        .with_route_catalog(vec![startup.clone(), target.clone()], ThinkingLevel::Medium)
        .with_route_slots(startup.clone(), live)
        .with_active_route(startup)
        .with_delivery_policy(policy)
        .with_skills(skills::SkillsConfig {
            enabled: false,
            ..Default::default()
        });
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring.with_agents_md(false),
    );
    let mut events = handle.subscribe().unwrap();
    handle.config_snapshot().await.unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }

    let route_rx = handle
        .start_set_route("alpha".into(), "target-model".into())
        .unwrap();
    timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("discovery did not start between reservation and confirmation")
        .expect("discovery start channel");
    release_tx.send(()).expect("discovery release sender");
    timeout(Duration::from_secs(2), response_rx)
        .await
        .expect("discovery response timed out")
        .expect("discovery response channel");
    assert_eq!(
        timeout(Duration::from_secs(3), route_rx)
            .await
            .expect("route confirmation timed out")
            .expect("route confirmation channel"),
        Ok(super::RouteChange::Changed)
    );

    let committed_event = timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await {
                Some(
                    event @ SessionEvent::ModelWindows {
                        context_window: 256_000,
                        context_window_known: true,
                        max_completion_tokens: 1024,
                    },
                ) => {
                    events.finish_write();
                    return event;
                }
                Some(_) => events.finish_write(),
                None => panic!("session events closed"),
            }
        }
    })
    .await
    .expect("known committed window event timed out");
    let committed = handle.config_snapshot().await.unwrap();
    assert_committed_window(&committed_event, &committed);
    assert_eq!(committed.context_window, 256_000);
    assert!(committed.context_window_known);
    assert_eq!(committed.max_output, 1024);
    handle.assert_clean_retirement().await;
    discovery_task.await.expect("discovery task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_stale_preview_is_reprepared_once_before_confirmation() {
    let kit = spawn_kit(vec![]).await;
    let target = route_snapshot(
        "target",
        endpoint(
            ApiBackend::ChatCompletions,
            "target-model",
            "https://target.example/v1",
            222_000,
            true,
        ),
        false,
        None,
        BTreeMap::new(),
    );
    kit.handle
        .replace_routes(vec![target], ThinkingLevel::Medium)
        .await
        .unwrap();
    kit.handle.set_next_route_preview_stale_for_test();

    assert_eq!(
        timeout(
            Duration::from_secs(2),
            kit.handle.set_route("target".into(), "target-model".into())
        )
        .await
        .expect("stale preview retry timed out"),
        Ok(())
    );
    assert_eq!(kit.sampler.model(), "target-model");
    assert_eq!(route_rows(&kit.handle).await.len(), 1);
    kit.handle.assert_clean_retirement().await;
}

#[tokio::test]
async fn local_query_holds_actor_until_release_without_writing_or_overlapping_turns() {
    let kit = spawn_kit(vec![]).await;
    let mut events = kit.handle.subscribe().unwrap();
    let before = kit.chat.items().await.unwrap();
    let start = |id: &str| {
        kit.handle
            .start_local_query(
                id.into(),
                "/context".into(),
                tokio_util::sync::CancellationToken::new(),
            )
            .unwrap()
    };
    start("query").await.unwrap().unwrap();
    assert_eq!(
        start("overlap").await.unwrap().unwrap_err(),
        "session operation in progress"
    );
    kit.handle
        .finish_local("query".into(), "Context Details".into())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert!(start("before-release").await.unwrap().is_err());
    kit.handle.release_local("query".into(), true);
    start("next").await.unwrap().unwrap();
    kit.handle
        .finish_local("next".into(), "Context Details".into())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    kit.handle.release_local("next".into(), true);
    kit.handle.config_snapshot().await.unwrap();
    assert_eq!(before, kit.chat.items().await.unwrap());
    assert_eq!(kit.probe.submits.load(Ordering::SeqCst), 0);
    let mut turns = vec![];
    while let Ok(event) = events.try_recv() {
        match event {
            SessionEvent::PromptStarted { prompt_id, .. } => turns.push((prompt_id, true)),
            SessionEvent::TurnEnded { prompt_id, .. } => turns.push((prompt_id, false)),
            _ => {}
        }
        events.finish_write();
    }
    assert_eq!(
        turns,
        vec![
            ("query".to_string(), true),
            ("query".to_string(), false),
            ("next".to_string(), true),
            ("next".to_string(), false)
        ]
    );
    kit.handle.assert_clean_retirement().await;
}
