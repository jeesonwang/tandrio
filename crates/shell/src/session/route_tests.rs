use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::AgentDefinition;
use chat::ChatStateHandle;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ImageRef, ProviderScope,
    ReasoningRequest, RouteItem, ThinkingLevel, ToolCall, UserItem,
};
use sampler::{
    scripted_handle, EndpointUpdate, SamplerHandle, SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use tokio::io::AsyncWrite;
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
        query_params: Vec::new(),
        model: model.into(),
        context_window,
        max_completion_tokens: 1024,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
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
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "grok-4",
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
        .into_iter()
        .filter_map(|item| match item {
            ConversationItem::Route(route) => Some(route),
            _ => None,
        })
        .collect()
}

struct FailCompensatingWriter {
    armed: bool,
}

struct FailOnceAfterBeta {
    armed: bool,
    tripped: bool,
}

impl AsyncWrite for FailOnceAfterBeta {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let text = std::str::from_utf8(buf).unwrap_or("");
        if self.armed && !self.tripped && text.contains("\"model\":\"alpha-model\"") {
            self.tripped = true;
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
        .await;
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
        .await;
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
    let routes = route_rows(&kit.handle).await;
    assert_eq!(routes.len(), 3);
    assert_eq!(routes[1].provider, "beta");
    assert_eq!(routes[1].model, "beta-model");
    assert_eq!(routes[1].thinking, Some(ThinkingLevel::Low));
    assert_eq!(routes[2].provider, "alpha");
    assert_eq!(routes[2].model, "alpha-model");
    assert_eq!(routes[2].thinking, Some(ThinkingLevel::High));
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
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "grok-4",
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
        .await;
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
    let outcome = prompt(&handle, "blocked", "do-not-sample").await;
    assert_eq!(
        outcome,
        TurnOutcome::Error {
            message: "model switch failed".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_blocked_same_route_realigns_sampling() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn_with_writer(
        cwd.join("session.jsonl"),
        FailOnceAfterBeta {
            armed: false,
            tripped: false,
        },
        "sys".into(),
    )
    .await
    .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("after-realign")]);
    let watch = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "grok-4",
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
        .await;
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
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
        .await;
    kit.handle
        .set_route("acme".into(), "m-1".into())
        .await
        .expect("route");
    let model_after_route = kit.sampler.model();
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Prompt {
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
        .await;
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
        .await;
    kit.handle
        .set_route("acme".into(), "m-2".into())
        .await
        .unwrap();
    kit.chat
        .push_item(ConversationItem::User(UserItem {
            content: "see".into(),
            images: vec![ImageRef::path("/tmp/pic.png")],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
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
        AgentDefinition::builtin(),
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
    drop(missing);
    let resumed = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        AgentDefinition::builtin(),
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
    resumed.send(SessionCommand::Shutdown);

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
    drop(catalogued);
    let resumed_catalog = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        AgentDefinition::builtin(),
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
    resumed_catalog.send(SessionCommand::Shutdown);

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
    drop(recorded_beta);
    let resumed_beta = AgentHost::new_session_with_max_turns(
        cwd,
        AgentDefinition::builtin(),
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
    resumed_beta.send(SessionCommand::Shutdown);
    handle.send(SessionCommand::Shutdown);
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
        AgentDefinition::builtin(),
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
    handle.send(SessionCommand::Shutdown);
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
        AgentDefinition::builtin(),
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
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_route_effort_align_clears_sampling_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn_with_writer(
        cwd.join("session.jsonl"),
        FailOnceAfterBeta {
            armed: false,
            tripped: false,
        },
        "sys".into(),
    )
    .await
    .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("after-effort")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "grok-4",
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
        .await;
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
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
    handle.send(SessionCommand::Shutdown);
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
        .await;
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
    kit.handle.send(SessionCommand::Shutdown);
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
        .await;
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
        .await;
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
        .await;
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
        .await;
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
        .await;

    let err = kit.handle.set_route("acme".into(), "missing".into()).await;

    assert_eq!(err, Err("unknown model".into()));
    assert_eq!(kit.sampler.model(), model_before);
    assert_eq!(kit.sampler.context_window(), window_before);
    assert!(route_rows(&kit.handle).await.is_empty());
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
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "grok-4",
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
        .await;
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
}

fn send_prompt(
    handle: &SessionHandle,
    prompt_id: &str,
    text: &str,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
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
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    let mut moved = startup.clone();
    moved.endpoint.base_url = "https://new.example/v1".into();
    handle
        .replace_routes(vec![moved], ThinkingLevel::Medium)
        .await;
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
    handle.send(SessionCommand::Shutdown);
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
        AgentDefinition::builtin(),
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
        .await;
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
        .await;
    handle
        .set_route("alpha".into(), "alpha-model".into())
        .await
        .unwrap();
    assert_eq!(slot_startup_thinking(&live), Some(ThinkingLevel::Low));
    assert_eq!(
        slot_snapshot(&live)
            .thinking_map
            .get(&ThinkingLevel::Low)
            .map(String::as_str),
        Some("low-wire")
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
        ReasoningRequest::Effort("low-wire".into())
    );

    let mut off = startup.clone();
    off.endpoint.base_url = "https://c.example/v1".into();
    off.reasoning = false;
    off.thinking_map.clear();
    handle
        .replace_routes(vec![off], ThinkingLevel::Medium)
        .await;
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
    handle.send(SessionCommand::Shutdown);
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
        AgentDefinition::builtin(),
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
    handle.send(SessionCommand::Shutdown);
}
