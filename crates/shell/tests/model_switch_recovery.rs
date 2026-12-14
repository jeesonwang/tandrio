use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat::{arm_writer_pause_for_test, persist_fault, ChatStateHandle, WriterPause};
use protocol::{
    ApiBackend, AssistantItem, AuthScheme, BackendToolCallItem, BackgroundTaskNoticeDraft,
    ConversationItem, ImageRef, ImageSpan, ProviderRawItem, ProviderScope, ReasoningItem,
    RouteItem, ThinkingLevel,
};
use sampler::{
    scripted_handle_with_limits, EndpointUpdate, SamplerConfig, SamplerHandle, SamplingEvent,
};
use shell::{
    sampler_config_from_route, AgentHost, EventDeliveryPolicy, EventProcessingAdmission,
    EventProcessingEstimate, FollowUpRoute, ModelSwitchError, ModelSwitchFitStatus,
    ModelSwitchSuccess, ModelSwitchTestPause, RouteSnapshot, SessionCommand, SessionEvent,
    SessionEventReceiver, SessionHandle, SessionOperation, SessionWiring, SkillsConfig,
    SmallModelRoute, ToolScope, TurnOutcome,
};
use tokio::io::AsyncWrite;
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::AtomicPermission;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn make_endpoint(
    backend: ApiBackend,
    model: &str,
    base_url: &str,
    context_window: (u64, bool),
    max_completion_tokens: (u32, bool),
    accepts_images: bool,
) -> EndpointUpdate {
    let (context_window, context_window_overridden) = context_window;
    let (max_completion_tokens, max_completion_tokens_overridden) = max_completion_tokens;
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
        max_completion_tokens,
        context_window_overridden,
        max_completion_tokens_overridden,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images,
    }
}

fn with_command_cwd(mut endpoint: EndpointUpdate, cwd: &std::path::Path) -> EndpointUpdate {
    endpoint.command_cwd = Some(cwd.to_path_buf());
    endpoint
}

fn make_route(route_name: &str, endpoint: EndpointUpdate) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route_name.into(),
        model_id: endpoint.model.clone(),
        endpoint: endpoint.clone(),
        parallel_tool_calls: endpoint.parallel_tool_calls,
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

fn chat_sse(text: &str) -> String {
    chat_sse_with_usage(text, "stop", 20, 10)
}

fn chat_sse_with_usage(
    text: &str,
    finish_reason: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": { "content": text },
            "finish_reason": serde_json::Value::Null,
        }]
    });
    let done = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason,
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

fn responses_sse(text: &str) -> String {
    let event = serde_json::json!({
        "type": "response.completed",
        "response": {
            "id": "resp-1",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": text,
                }]
            }],
            "usage": {
                "input_tokens": 20,
                "output_tokens": 10,
                "total_tokens": 30,
            }
        }
    });
    format!("event: response.completed\ndata: {event}\n\n")
}

fn messages_sse(text: &str) -> String {
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "text_delta", "text": text }
    });
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":10}}}}}}\n\n\
         event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
         event: content_block_delta\ndata: {delta}\n\n\
         event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":4}}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

fn summary_body(tag: &str, repeat_words: usize) -> String {
    let mut body = format!("{tag} ").repeat(repeat_words.max(1));
    while body.chars().count() < 560 {
        body.push_str(tag);
        body.push(' ');
    }
    format!(
        "<analysis>Chronological check.</analysis>\n\
         <summary>\n\
         1. Primary Request and Intent: {body}\n\
         2. Files and Code: None\n\
         3. Errors and Fixes: None\n\
         4. All User Messages: {tag}\n\
         5. Current Work and Next Step: Continue\n\
         </summary>"
    )
}

struct MockGate {
    started: Arc<Notify>,
    released: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl MockGate {
    fn new() -> Self {
        Self {
            started: Arc::new(Notify::new()),
            released: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    fn responder(&self, response: ResponseTemplate) -> GatedResponder {
        GatedResponder {
            started: Arc::clone(&self.started),
            released: Arc::clone(&self.released),
            response,
        }
    }

    async fn wait_started(&self) {
        self.started.notified().await;
    }

    fn release(&self) {
        let (lock, cv) = &*self.released;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        *guard = true;
        cv.notify_all();
    }
}

struct GatedResponder {
    started: Arc<Notify>,
    released: Arc<(Mutex<bool>, std::sync::Condvar)>,
    response: ResponseTemplate,
}

impl Respond for GatedResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        self.started.notify_one();
        let (lock, cv) = &*self.released;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let _ = cv.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done);
        self.response.clone()
    }
}

struct FailRouteWriter {
    needle: String,
    armed: bool,
}

impl AsyncWrite for FailRouteWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let text = std::str::from_utf8(buf).unwrap_or("");
        if self.armed && text.contains(&self.needle) {
            return std::task::Poll::Ready(Err(std::io::Error::other(
                "injected route write error",
            )));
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

struct FlipPolicyOnModelWriter {
    model: String,
    producer: Arc<Mutex<Option<shell::SessionEventSender>>>,
}

impl AsyncWrite for FlipPolicyOnModelWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let needle = format!("\"model\":\"{}\"", self.model);
        if bytes
            .windows(needle.len())
            .any(|part| part == needle.as_bytes())
        {
            if let Some(sender) = self.producer.lock().unwrap().take() {
                sender.with_policy(EventDeliveryPolicy::Native);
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

struct Harness {
    handle: Arc<SessionHandle>,
    sampler: SamplerHandle,
    chat: ChatStateHandle,
    events: SessionEventReceiver,
    live_route: Arc<Mutex<RouteSnapshot>>,
    dir: tempfile::TempDir,
}

async fn spawn_harness(routes: Vec<RouteSnapshot>, active: RouteSnapshot) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    spawn_harness_with_chat(dir, chat, routes, active, None).await
}

async fn spawn_harness_with_chat(
    dir: tempfile::TempDir,
    chat: ChatStateHandle,
    routes: Vec<RouteSnapshot>,
    active: RouteSnapshot,
    delivery_policy: Option<EventDeliveryPolicy>,
) -> Harness {
    let cwd = dir.path().to_path_buf();
    let mut cfg: SamplerConfig = sampler_config_from_route(&active, 85).expect("sampler config");
    cfg.provider_scope = ProviderScope::new(
        active.endpoint.api_backend,
        active.route_name.clone(),
        active.model_id.clone(),
    );
    let sampler = SamplerHandle::spawn(cfg);
    let watch = sampler.clone();
    let live_route = Arc::new(Mutex::new(active.clone()));
    let mut wiring = SessionWiring::new(ProviderScope::new(
        active.endpoint.api_backend,
        active.route_name.clone(),
        active.model_id.clone(),
    ))
    .with_route_catalog(routes, ThinkingLevel::Medium)
    .with_route_slots(active.clone(), live_route.clone())
    .with_active_route(active)
    .with_tool_scope(ToolScope::AllowSet(Default::default()))
    .with_skills(SkillsConfig {
        enabled: false,
        ..Default::default()
    })
    .with_small_model(SmallModelRoute::UnavailableInConnection {
        provider: "disabled".into(),
        model: "none".into(),
    })
    .with_agents_md(false);
    if let Some(policy) = delivery_policy {
        wiring = wiring.with_delivery_policy(policy);
    }
    let handle = Arc::new(AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    ));
    let mut events = handle.subscribe().unwrap();
    handle.config_snapshot().await.expect("startup ready");
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    Harness {
        handle,
        sampler: watch,
        chat,
        events,
        live_route,
        dir,
    }
}

async fn push_turns(chat: &ChatStateHandle, turns: usize, chars_per_msg: usize) {
    for idx in 1..=turns {
        chat.push_indexed_user_message(
            format!("user turn {idx}: {}", "u".repeat(chars_per_msg)),
            idx as u64,
        )
        .await
        .unwrap();
        chat.push_assistant(AssistantItem {
            content: format!("assistant reply {idx}: {}", "a".repeat(chars_per_msg)),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    }
}

async fn submit_prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        accepted_to: None,
        client_submission: None,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("prompt timeout")
        .expect("prompt reply")
}

async fn route_items(handle: &SessionHandle) -> Vec<RouteItem> {
    handle
        .items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Route(row) => Some(row.clone()),
            _ => None,
        })
        .collect()
}

fn target_tokens_for(items: &[ConversationItem], target: &RouteSnapshot) -> u64 {
    let scope = ProviderScope::new(
        target.endpoint.api_backend,
        target.route_name.clone(),
        target.model_id.clone(),
    );
    let req = protocol::ConversationRequest::new(
        scope,
        protocol::filter_images_for_model(items, target.endpoint.accepts_images).items,
        Vec::new(),
    );
    sampler::estimate_request_token_budget(&req).input_tokens()
}

// ============================================================================
// Scenario 1: Direct fit, NoOp, same model_id with shrunken window / changed endpoint
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_fit_switches_without_compaction_request() {
    let old_server = MockServer::builder().start().await;
    let target_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("unexpected")))
        .expect(0)
        .mount(&old_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("unexpected")))
        .expect(0)
        .mount(&target_server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", old_server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    // Probe exact token count for a small conversation, then create exact I == B and I < B targets.
    let mut exact_target = make_route(
        "exact",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "exact-model",
            &format!("{}/v1", target_server.uri()),
            (10_000, true),
            (100, true),
            true,
        ),
    );
    let big_target = make_route(
        "big",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "big-model",
            &format!("{}/v1", target_server.uri()),
            (32_000, true),
            (1_024, true),
            true,
        ),
    );

    let mut h = spawn_harness(
        vec![old_route.clone(), exact_target.clone(), big_target.clone()],
        old_route.clone(),
    )
    .await;
    h.chat
        .push_item(ConversationItem::user(format!(
            "{}env\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        )))
        .await
        .unwrap();
    push_turns(&h.chat, 4, 400).await;
    let items = h.chat.model_context_items().await.unwrap();
    let i_tokens = target_tokens_for(&items, &exact_target);
    // Reserve R = 100 since 100 <= 15% of W (i_tokens > 600); choose W = i_tokens + 100 so B == I.
    exact_target.endpoint.context_window = i_tokens + 100;
    h.handle
        .replace_routes(
            vec![old_route.clone(), exact_target.clone(), big_target.clone()],
            ThinkingLevel::Medium,
        )
        .await
        .unwrap();

    // 1a. I == B -> DirectFit, 0 HTTP calls, RouteItem committed, ModelWindows emitted.
    let res = h
        .handle
        .switch_model_with_recovery("exact", "exact-model")
        .await
        .expect("exact I == B must DirectFit");
    assert_eq!(
        res,
        ModelSwitchSuccess {
            route_name: "exact".into(),
            model_id: "exact-model".into(),
            fit_status: ModelSwitchFitStatus::DirectFit,
        }
    );
    assert_eq!(
        h.sampler.current_endpoint(),
        with_command_cwd(exact_target.endpoint.clone(), h.dir.path())
    );
    assert_eq!(h.live_route.lock().unwrap().model_id, "exact-model");
    let rows = route_items(&h.handle).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider, "exact");
    assert_eq!(rows[0].model, "exact-model");
    let saw_windows = timeout(Duration::from_secs(2), async {
        loop {
            match h.events.recv().await {
                Some(SessionEvent::ModelWindows {
                    context_window,
                    max_completion_tokens,
                }) => break (context_window, max_completion_tokens),
                Some(_) => {}
                None => panic!("events closed"),
            }
        }
    })
    .await
    .expect("ModelWindows event");
    assert_eq!(saw_windows, (exact_target.endpoint.context_window, 100));

    // 1b. Same-route + same-model + unchanged endpoint -> NoOp, 0 HTTP calls, no extra RouteItem.
    let noop = h
        .handle
        .switch_model_with_recovery("exact", "exact-model")
        .await
        .expect("identical same-route switch is NoOp");
    assert_eq!(noop.fit_status, ModelSwitchFitStatus::NoOp);
    assert_eq!(route_items(&h.handle).await.len(), 1);

    // 1c. I < B -> DirectFit.
    let smaller = h
        .handle
        .switch_model_with_recovery("big", "big-model")
        .await
        .expect("I < B must DirectFit");
    assert_eq!(smaller.fit_status, ModelSwitchFitStatus::DirectFit);
    assert_eq!(route_items(&h.handle).await.len(), 2);

    // 1d. Same model_id with shrunken window (now over B) runs full preflight & compacts!
    let shrink_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse(&summary_body("shrunken-same-model", 15))),
        )
        .expect(1)
        .mount(&shrink_server)
        .await;
    let first_same = make_route(
        "same",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "same-model",
            &format!("{}/v1", shrink_server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    h.handle
        .replace_routes(vec![first_same.clone()], ThinkingLevel::Medium)
        .await
        .unwrap();
    h.handle
        .switch_model_with_recovery("same", "same-model")
        .await
        .expect("initial switch to same");
    push_turns(&h.chat, 4, 1_500).await;
    let mut shrunken_same = first_same.clone();
    shrunken_same.endpoint.context_window = 2_400;
    shrunken_same.endpoint.max_completion_tokens = 200;
    h.handle
        .replace_routes(vec![shrunken_same.clone()], ThinkingLevel::Medium)
        .await
        .unwrap();
    let compacted = h
        .handle
        .switch_model_with_recovery("same", "same-model")
        .await
        .expect("shrunken same model must compact instead of NoOp");
    assert_eq!(compacted.fit_status, ModelSwitchFitStatus::Compacted);
    assert_eq!(
        h.sampler.current_endpoint(),
        with_command_cwd(shrunken_same.endpoint.clone(), h.dir.path())
    );

    h.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 2: Unknown target window & cached discovered window
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_skips_preflight_when_target_window_is_unoverridden_default() {
    let old_server = MockServer::builder().start().await;
    let target_server = MockServer::builder().start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("unused")))
        .expect(0)
        .mount(&old_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .expect(0)
        .mount(&target_server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", old_server.uri()),
            (200_000, true),
            (4_096, true),
            true,
        ),
    );
    let unknown_default_target = make_route(
        "unknown-default",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "unknown-default-model",
            &format!("{}/v1", target_server.uri()),
            (sampler::DEFAULT_CONTEXT_WINDOW, false),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );
    let zero_window_target = make_route(
        "unknown-zero",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "unknown-zero-model",
            &format!("{}/v1", target_server.uri()),
            (0, true),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );

    let h = spawn_harness(
        vec![
            old_route.clone(),
            unknown_default_target.clone(),
            zero_window_target.clone(),
        ],
        old_route,
    )
    .await;
    push_turns(&h.chat, 6, 4_000).await;

    // Explicit 0 window -> SkippedUnknownWindow, 0 HTTP calls.
    let res_zero = h
        .handle
        .switch_model_with_recovery("unknown-zero", "unknown-zero-model")
        .await
        .expect("zero window must skip preflight");
    assert_eq!(
        res_zero.fit_status,
        ModelSwitchFitStatus::SkippedUnknownWindow
    );
    assert_eq!(target_server.received_requests().await.unwrap().len(), 0);

    // Unoverridden 256k default -> SkippedUnknownWindow, 0 HTTP calls.
    let res_default = h
        .handle
        .switch_model_with_recovery("unknown-default", "unknown-default-model")
        .await
        .expect("unknown default must skip preflight");
    assert_eq!(
        res_default.fit_status,
        ModelSwitchFitStatus::SkippedUnknownWindow
    );
    assert_eq!(target_server.received_requests().await.unwrap().len(), 0);
    // Reset the zero-request GET /v1/models expectation guard before mounting the 3-request POST mock.
    target_server.reset().await;

    // Subsequent oversized turn on that target triggers existing turn-loop overflow recovery:
    // 1st POST -> 400 context_length_exceeded, 2nd POST (compaction summary), 3rd POST (retried turn).
    let attempt = Arc::new(AtomicUsize::new(0));
    let attempt_clone = Arc::clone(&attempt);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_req: &Request| {
            let n = attempt_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": { "code": "context_length_exceeded", "message": "too long" }
                }))
            } else if n == 1 {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body("overflow-recovered", 20)))
            } else {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse("recovered-final"))
            }
        })
        .expect(3)
        .mount(&target_server)
        .await;

    let outcome = submit_prompt(&h.handle, "p-overflow", "after unknown switch").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered-final".into()
        }
    );
    assert_eq!(attempt.load(Ordering::SeqCst), 3);

    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_uses_cached_discovered_window_without_network_call() {
    let alpha_server = MockServer::builder().start().await;
    let beta_server = MockServer::builder().start().await;

    let models_hits = Arc::new(AtomicUsize::new(0));
    let models_hits_clone = Arc::clone(&models_hits);
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(move |_req: &Request| {
            models_hits_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{
                    "id": "alpha-model",
                    "context_window": 4_000,
                    "max_output_tokens": 256,
                }]
            }))
        })
        .mount(&alpha_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse(&summary_body("cached-window-summary", 20))),
        )
        .expect(1)
        .mount(&beta_server)
        .await;

    let mut alpha_discovery = make_route(
        "alpha",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            &format!("{}/v1", alpha_server.uri()),
            (sampler::DEFAULT_CONTEXT_WINDOW, false),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );
    alpha_discovery.endpoint.model_discovery = true;

    let beta_route = make_route(
        "beta",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "beta-model",
            &format!("{}/v1", beta_server.uri()),
            (200_000, true),
            (4_096, true),
            true,
        ),
    );

    let h = spawn_harness(
        vec![alpha_discovery.clone(), beta_route.clone()],
        alpha_discovery.clone(),
    )
    .await;

    // Wait for initial startup /models discovery to arrive in SessionActor.
    timeout(Duration::from_secs(3), async {
        loop {
            if h.sampler.discovered_windows() == (Some(4_000), Some(256)) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("initial /models discovery");
    // Ensure actor processed windows.changed() into discovered_route_windows.
    timeout(Duration::from_secs(2), async {
        loop {
            if h.live_route.lock().unwrap().endpoint.context_window == 4_000 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("SessionActor noted discovered window");
    assert_eq!(models_hits.load(Ordering::SeqCst), 1);

    // Switch away to beta.
    h.handle
        .switch_model_with_recovery("beta", "beta-model")
        .await
        .expect("switch to beta");
    push_turns(&h.chat, 4, 2_000).await;

    // Pause before route commit so we verify 0 /models hits during preflight + compaction
    // while alpha still has model_discovery = true (base_url & backend unchanged).
    let paused = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.handle.set_model_switch_test_pause(Some(
        ModelSwitchTestPause::AfterCompactBeforeRouteCommit {
            started: Arc::clone(&paused),
            release: Arc::clone(&release),
        },
    ));

    let hits_before_switch = models_hits.load(Ordering::SeqCst);
    let handle_clone = Arc::clone(&h.handle);
    let switch_fut = tokio::spawn(async move {
        handle_clone
            .switch_model_with_recovery("alpha", "alpha-model")
            .await
    });

    timeout(Duration::from_secs(3), paused.notified())
        .await
        .expect("compacted using cached W=4000");
    assert_eq!(
        models_hits.load(Ordering::SeqCst),
        hits_before_switch,
        "must make 0 /models calls during switch preflight and compaction"
    );
    release.notify_one();

    let outcome = timeout(Duration::from_secs(3), switch_fut)
        .await
        .unwrap()
        .unwrap()
        .expect("switch back to alpha must succeed with Compacted");
    assert_eq!(outcome.fit_status, ModelSwitchFitStatus::Compacted);

    // Replacing alpha's base_url while alpha's old discovered window (4_000) is still live in
    // sampler must not reuse the old endpoint's discovered window.
    push_turns(&h.chat, 6, 4_000).await;
    let alpha_v2_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&alpha_v2_server)
        .await;
    let alpha_v2 = make_route(
        "alpha",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            &format!("{}/v1", alpha_v2_server.uri()),
            (sampler::DEFAULT_CONTEXT_WINDOW, false),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );
    h.handle
        .replace_routes(
            vec![alpha_v2.clone(), beta_route.clone()],
            ThinkingLevel::Medium,
        )
        .await
        .unwrap();
    let updated_active = h
        .handle
        .switch_model_with_recovery("alpha", "alpha-model")
        .await
        .expect("updated base_url on active route must ignore old sampler discovered windows");
    assert_eq!(
        updated_active.fit_status,
        ModelSwitchFitStatus::SkippedUnknownWindow
    );
    assert_eq!(
        h.sampler.current_endpoint(),
        with_command_cwd(alpha_v2.endpoint.clone(), h.dir.path())
    );

    // Same isolation when another route is active and catalog replaces alpha's base_url.
    h.handle
        .switch_model_with_recovery("beta", "beta-model")
        .await
        .expect("switch to beta before catalog endpoint replacement");
    let alpha_v3_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&alpha_v3_server)
        .await;
    let alpha_v3 = make_route(
        "alpha",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "alpha-model",
            &format!("{}/v1", alpha_v3_server.uri()),
            (sampler::DEFAULT_CONTEXT_WINDOW, false),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );
    h.handle
        .replace_routes(vec![alpha_v3.clone(), beta_route], ThinkingLevel::Medium)
        .await
        .unwrap();
    let switched_v3 = h
        .handle
        .switch_model_with_recovery("alpha", "alpha-model")
        .await
        .expect("switch to replaced base_url from another route must not reuse old cached window");
    assert_eq!(
        switched_v3.fit_status,
        ModelSwitchFitStatus::SkippedUnknownWindow
    );
    assert_eq!(
        h.sampler.current_endpoint(),
        with_command_cwd(alpha_v3.endpoint.clone(), h.dir.path())
    );
    assert_eq!(alpha_v2_server.received_requests().await.unwrap().len(), 0);
    assert_eq!(alpha_v3_server.received_requests().await.unwrap().len(), 0);

    h.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 3: Invalid target window config (O >= W)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rejects_invalid_target_window_config_before_compaction() {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    let invalid_target = make_route(
        "bad",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "bad-model",
            &format!("{}/v1", server.uri()),
            (4_096, true),
            (4_096, true),
            true,
        ),
    );
    let h = spawn_harness(vec![old_route.clone(), invalid_target], old_route).await;

    let err = h
        .handle
        .switch_model_with_recovery("bad", "bad-model")
        .await
        .expect_err("O >= W must fail before compaction");
    assert!(matches!(
        err,
        ModelSwitchError::ModelUnchanged { ref reason }
            if reason.contains("invalid target window/max_completion_tokens configuration")
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    h.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 4: Non-compactable & irreducible skeleton overflow before LLM call
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rejects_oversized_empty_or_non_compactable_context_before_llm_call() {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "S".repeat(4_000))
        .await
        .unwrap();
    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    let target_known_o = make_route(
        "tiny-o",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "tiny-o-model",
            &format!("{}/v1", server.uri()),
            (600, true),
            (100, true),
            true,
        ),
    );
    let target_omitted_o = make_route(
        "tiny-omitted",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "tiny-omitted-model",
            &format!("{}/v1", server.uri()),
            (600, true),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );

    let h = spawn_harness_with_chat(
        dir,
        chat,
        vec![
            old_route.clone(),
            target_known_o.clone(),
            target_omitted_o.clone(),
        ],
        old_route,
        None,
    )
    .await;

    for (r, m) in [
        ("tiny-o", "tiny-o-model"),
        ("tiny-omitted", "tiny-omitted-model"),
    ] {
        let err = h
            .handle
            .switch_model_with_recovery(r, m)
            .await
            .expect_err("oversized [System] alone must reject without LLM call");
        assert!(matches!(err, ModelSwitchError::ModelUnchanged { .. }));
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rejects_oversized_irreducible_skeleton_before_llm_call() {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    let tiny_target = make_route(
        "tiny",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "tiny-model",
            &format!("{}/v1", server.uri()),
            (1_000, true),
            (100, true),
            true,
        ),
    );

    let h = spawn_harness(vec![old_route.clone(), tiny_target], old_route).await;
    h.chat
        .push_indexed_user_message("old user".into(), 1)
        .await
        .unwrap();
    h.chat
        .push_assistant(AssistantItem {
            content: "old reply".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    // Huge latest user turn cannot be compacted away; also set tiny old-model TokenLedger!
    h.chat
        .push_indexed_user_message("L".repeat(8_000), 2)
        .await
        .unwrap();
    h.chat
        .record_usage(Some(protocol::TokenUsage {
            input_tokens: Some(12),
            output_tokens: Some(5),
            total_tokens: Some(17),
            completeness: protocol::UsageCompleteness::Complete,
            ..Default::default()
        }))
        .await
        .unwrap();

    let err = h
        .handle
        .switch_model_with_recovery("tiny", "tiny-model")
        .await
        .expect_err("oversized last user turn must reject before LLM call");
    assert!(matches!(err, ModelSwitchError::ModelUnchanged { .. }));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    h.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 5: 200k -> 32k compaction, output cap clamping, follow-up turns
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_compacts_on_current_model_and_commits_smaller_target() {
    let old_server = MockServer::builder().start().await;
    let target_server = MockServer::builder().start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse(&summary_body("compact-200k-to-32k", 25))),
        )
        .expect(1)
        .mount(&old_server)
        .await;

    let target_turn_counter = Arc::new(AtomicUsize::new(0));
    let target_counter_clone = Arc::clone(&target_turn_counter);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_req: &Request| {
            let n = target_counter_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Follow-up turn fitting within W=32_000, R=4_800.
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse_with_usage("target-ok-1", "stop", 500, 100))
            } else if n == 1 {
                // Output exceeds R / triggers overflow on 3rd request.
                ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": { "code": "context_length_exceeded", "message": "too large" }
                }))
            } else if n == 2 {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body("target-turn-recovery", 15)))
            } else {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse("target-ok-2"))
            }
        })
        .mount(&target_server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-200k",
            &format!("{}/v1", old_server.uri()),
            (200_000, true),
            (16_384, true),
            true,
        ),
    );
    // W = 32_000, O = 4_800 => R = 4_800, B = 27_200.
    let target_route = make_route(
        "target",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "target-32k",
            &format!("{}/v1", target_server.uri()),
            (32_000, true),
            (4_800, true),
            true,
        ),
    );

    let h = spawn_harness(vec![old_route.clone(), target_route.clone()], old_route).await;
    // Create > 28,000 tokens of history (approx 115k chars) across 10 turns.
    push_turns(&h.chat, 10, 6_000).await;

    let res = h
        .handle
        .switch_model_with_recovery("target", "target-32k")
        .await
        .expect("200k -> 32k switch must compact and commit");
    assert_eq!(res.fit_status, ModelSwitchFitStatus::Compacted);
    assert_eq!(h.sampler.current_endpoint(), target_route.endpoint);

    let old_reqs = old_server.received_requests().await.unwrap();
    assert_eq!(old_reqs.len(), 1);
    let old_body: serde_json::Value = old_reqs[0].body_json().unwrap();
    let max_out = old_body["max_completion_tokens"].as_u64().unwrap();
    assert!(max_out > 0 && max_out <= 16_384);
    assert_eq!(target_server.received_requests().await.unwrap().len(), 0);

    // Compacted history fits B = 27_200 on target.
    let compacted_items = h.chat.model_context_items().await.unwrap();
    let post_tokens = target_tokens_for(&compacted_items, &target_route);
    assert!(post_tokens <= 27_200, "post_tokens={post_tokens}");
    let rows = route_items(&h.handle).await;
    assert_eq!(rows.last().map(|r| r.model.as_str()), Some("target-32k"));

    // Follow-up turn succeeds on target with prompt + completion <= W.
    let out1 = submit_prompt(&h.handle, "t1", "follow up after switch").await;
    assert_eq!(
        out1,
        TurnOutcome::Completed {
            final_text: "target-ok-1".into()
        }
    );
    let ledger = h.chat.usage_snapshot().await.unwrap();
    assert!(ledger.last_input_tokens.unwrap_or(0) + 100 <= 32_000);

    // Large subsequent prompt triggering overflow recovery still recovers via turn.rs.
    let out2 = submit_prompt(&h.handle, "t2", &"oversized ".repeat(1_000)).await;
    assert_eq!(
        out2,
        TurnOutcome::Completed {
            final_text: "target-ok-2".into()
        }
    );
    assert_eq!(target_turn_counter.load(Ordering::SeqCst), 4);

    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_summarizer_clamps_output_cap_to_active_model_limit() {
    let old_server = MockServer::builder().start().await;
    let target_server = MockServer::builder().start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse(&summary_body("clamped-cap", 15))),
        )
        .expect(1)
        .mount(&old_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&target_server)
        .await;

    // Active model has old_O = 1_024 < target_O = 16_384 and target_budget >> 1_024.
    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-small-out",
            &format!("{}/v1", old_server.uri()),
            (200_000, true),
            (1_024, true),
            true,
        ),
    );
    let target_route = make_route(
        "target",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "target-big-out",
            &format!("{}/v1", target_server.uri()),
            (128_000, true),
            (16_384, true),
            true,
        ),
    );

    let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;
    push_turns(&h.chat, 8, 60_000).await;

    let res = h
        .handle
        .switch_model_with_recovery("target", "target-big-out")
        .await
        .expect("must clamp summary cap to old_O = 1024");
    assert_eq!(res.fit_status, ModelSwitchFitStatus::Compacted);

    let old_reqs = old_server.received_requests().await.unwrap();
    assert_eq!(old_reqs.len(), 1);
    let body: serde_json::Value = old_reqs[0].body_json().unwrap();
    let sent_cap = body["max_completion_tokens"].as_u64().unwrap();
    assert!(
        sent_cap <= 1_024,
        "summarizer request cap {sent_cap} exceeded active model limit 1024"
    );

    h.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 6: Multimodal -> text-only target filtered view & ImagesOmitted
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_provider_multimodal_to_text_only_switch_uses_filtered_target_view() {
    let vision_server = MockServer::builder().start().await;
    let text_server = MockServer::builder().start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&vision_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse("text-only-reply")),
        )
        .expect(1)
        .mount(&text_server)
        .await;

    let vision_route = make_route(
        "vision",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "vision-model",
            &format!("{}/v1", vision_server.uri()),
            (128_000, true),
            (4_096, true),
            true,
        ),
    );
    // An image adds ~6000+ estimated tokens; B = 2_000 - 200 = 1_800 rejects if image counted,
    // fits easily when target.accepts_images = false.
    let text_route = make_route(
        "text",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "text-model",
            &format!("{}/v1", text_server.uri()),
            (2_000, true),
            (200, true),
            false,
        ),
    );

    let mut h = spawn_harness(vec![vision_route.clone(), text_route], vision_route).await;
    let mut img_user = ConversationItem::indexed_user("look at screenshot", 1);
    if let ConversationItem::User(ref mut u) = img_user {
        u.images.push(ImageRef::path("/tmp/nonexistent-shot.png"));
    }
    h.chat.push_item(img_user).await.unwrap();
    h.chat
        .push_assistant(AssistantItem {
            content: "saw it".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();

    let res = h
        .handle
        .switch_model_with_recovery("text", "text-model")
        .await
        .expect("multimodal -> text-only should DirectFit without compaction");
    assert_eq!(res.fit_status, ModelSwitchFitStatus::DirectFit);
    assert_eq!(vision_server.received_requests().await.unwrap().len(), 0);

    let mut saw_images_omitted = false;
    while let Ok(ev) = h.events.try_recv() {
        if matches!(ev, SessionEvent::ImagesOmitted) {
            saw_images_omitted = true;
        }
        h.events.finish_write();
    }
    assert!(saw_images_omitted, "must emit SessionEvent::ImagesOmitted");

    // Original persisted image items remain intact on disk.
    let disk_items = h.chat.items().await.unwrap();
    assert!(disk_items.iter().any(|item| matches!(
        item,
        ConversationItem::User(u) if u.images.len() == 1
    )));

    // Target request omits images.
    let out = submit_prompt(&h.handle, "p-text", "continue").await;
    assert_eq!(
        out,
        TurnOutcome::Completed {
            final_text: "text-only-reply".into()
        }
    );
    let reqs = text_server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let req_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(!req_text.contains("image_url"));

    h.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 7: Cross-provider Reasoning and BackendToolCall handling
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_provider_convertible_reasoning_and_backend_tool_call_compact_and_switch() {
    let responses_server = MockServer::builder().start().await;
    let messages_server = MockServer::builder().start().await;

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(responses_sse(&summary_body("responses-verbatim", 20))),
        )
        .expect(1)
        .mount(&responses_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(messages_sse("messages-ok")),
        )
        .expect(1)
        .mount(&messages_server)
        .await;

    let resp_route = make_route(
        "openai",
        make_endpoint(
            ApiBackend::Responses,
            "gpt-resp",
            &format!("{}/v1", responses_server.uri()),
            (64_000, true),
            (2_048, true),
            true,
        ),
    );
    let msg_route = make_route(
        "anthropic",
        make_endpoint(
            ApiBackend::Messages,
            "claude-msg",
            &format!("{}/v1", messages_server.uri()),
            (64_000, true),
            (2_048, true),
            true,
        ),
    );

    // 7a. Foreign Reasoning alongside assistant text switches directly (DirectFit, 0 LLM calls).
    let h_direct = spawn_harness(
        vec![resp_route.clone(), msg_route.clone()],
        resp_route.clone(),
    )
    .await;
    let resp_scope = ProviderScope::new(ApiBackend::Responses, "openai", "gpt-resp");
    h_direct
        .chat
        .push_indexed_user_message("q1".into(), 1)
        .await
        .unwrap();
    h_direct
        .chat
        .push_item(ConversationItem::Reasoning(ReasoningItem {
            scope: resp_scope.clone(),
            text: None,
            encrypted: Some("enc".into()),
            id: Some("rs1".into()),
            raw: None,
            duration_ms: None,
        }))
        .await
        .unwrap();
    h_direct
        .chat
        .push_assistant(AssistantItem {
            content: "visible answer".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    let direct_res = h_direct
        .handle
        .switch_model_with_recovery("anthropic", "claude-msg")
        .await
        .expect("foreign reasoning with assistant text must DirectFit");
    assert_eq!(direct_res.fit_status, ModelSwitchFitStatus::DirectFit);
    assert_eq!(responses_server.received_requests().await.unwrap().len(), 0);
    h_direct.handle.shutdown().await.unwrap();

    // 7b. Current-scope Responses BackendToolCall { summary: None } -> Messages compacts Verbatim
    //     on current Responses model, strips BackendToolCall from retained history, commits Messages.
    let h = spawn_harness(
        vec![resp_route.clone(), msg_route.clone()],
        resp_route.clone(),
    )
    .await;
    h.chat
        .push_indexed_user_message("search web".into(), 1)
        .await
        .unwrap();
    h.chat
        .push_item(ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: resp_scope,
            id: "btc-1".into(),
            name: "web_search".into(),
            raw: ProviderRawItem::new(r#"{"type":"web_search_call","id":"btc-1"}"#.into()).unwrap(),
            summary: None,
        }))
        .await
        .unwrap();
    h.chat
        .push_assistant(AssistantItem {
            content: "done searching".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    let compact_res = h
        .handle
        .switch_model_with_recovery("anthropic", "claude-msg")
        .await
        .expect("Responses BackendToolCall -> Messages must compact and switch");
    assert_eq!(compact_res.fit_status, ModelSwitchFitStatus::Compacted);
    assert_eq!(responses_server.received_requests().await.unwrap().len(), 1);
    let post_items = h.chat.model_context_items().await.unwrap();
    assert!(
        post_items
            .iter()
            .all(|item| !matches!(item, ConversationItem::BackendToolCall(_))),
        "BackendToolCall must be stripped from retained target history"
    );
    let follow = submit_prompt(&h.handle, "p-msg", "next question").await;
    assert_eq!(
        follow,
        TurnOutcome::Completed {
            final_text: "messages-ok".into()
        }
    );
    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rejects_unconvertible_reasoning_only_and_summaryless_backend_tool_call_before_compaction(
) {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
        .expect(0)
        .mount(&server)
        .await;

    let current_route = make_route(
        "cur",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "cur-model",
            &format!("{}/v1", server.uri()),
            (64_000, true),
            (2_048, true),
            true,
        ),
    );
    let target_route = make_route(
        "tgt",
        make_endpoint(
            ApiBackend::Messages,
            "tgt-model",
            &format!("{}/v1", server.uri()),
            (64_000, true),
            (2_048, true),
            true,
        ),
    );
    let third_scope = ProviderScope::new(ApiBackend::Responses, "third", "third-model");

    // 7c. Third-provider encrypted-only sole Reasoning.
    let h_reason = spawn_harness(
        vec![current_route.clone(), target_route.clone()],
        current_route.clone(),
    )
    .await;
    h_reason
        .chat
        .push_indexed_user_message("u1".into(), 1)
        .await
        .unwrap();
    h_reason
        .chat
        .push_item(ConversationItem::Reasoning(ReasoningItem {
            scope: third_scope.clone(),
            text: None,
            encrypted: Some("opaque".into()),
            id: Some("rs-3rd".into()),
            raw: None,
            duration_ms: None,
        }))
        .await
        .unwrap();
    h_reason
        .chat
        .push_indexed_user_message("u2".into(), 2)
        .await
        .unwrap();
    let err_r = h_reason
        .handle
        .switch_model_with_recovery("tgt", "tgt-model")
        .await
        .expect_err("third-provider encrypted sole reasoning must reject before compaction");
    assert!(matches!(err_r, ModelSwitchError::ModelUnchanged { .. }));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    h_reason.handle.shutdown().await.unwrap();

    // 7d. Third-provider BackendToolCall { summary: None }.
    let h_btc = spawn_harness(vec![current_route.clone(), target_route], current_route).await;
    h_btc
        .chat
        .push_indexed_user_message("u1".into(), 1)
        .await
        .unwrap();
    h_btc
        .chat
        .push_item(ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: third_scope,
            id: "btc-3rd".into(),
            name: "web_search".into(),
            raw: ProviderRawItem::new(r#"{"type":"web_search_call"}"#.into()).unwrap(),
            summary: None,
        }))
        .await
        .unwrap();
    let err_b = h_btc
        .handle
        .switch_model_with_recovery("tgt", "tgt-model")
        .await
        .expect_err("third-provider summaryless BackendToolCall must reject before compaction");
    assert!(matches!(err_b, ModelSwitchError::ModelUnchanged { .. }));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    let disk = std::fs::read_to_string(h_btc.handle.session_path()).unwrap();
    assert!(!disk.contains("[Backend tool call:"));
    h_btc.handle.shutdown().await.unwrap();
}

// ============================================================================
// Scenario 8: Oversized summary & summarizer failures leave history/model unchanged
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rejects_when_compacted_candidate_still_exceeds_target_budget() {
    let old_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                // Huge summary exceeding target B = 2_200.
                .set_body_string(chat_sse(&summary_body("bloated-word", 3_000))),
        )
        .expect(1)
        .mount(&old_server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", old_server.uri()),
            (200_000, true),
            (16_384, true),
            true,
        ),
    );
    let target_route = make_route(
        "target",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "target-model",
            "https://target.invalid/v1",
            (2_500, true),
            (300, true),
            true,
        ),
    );

    let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
    push_turns(&h.chat, 4, 2_000).await;
    let epoch_before = h.chat.history_epoch().await.unwrap();
    let items_before = h.chat.items().await.unwrap();

    let err = h
        .handle
        .switch_model_with_recovery("target", "target-model")
        .await
        .expect_err("oversized summary must reject");
    assert!(matches!(err, ModelSwitchError::ModelUnchanged { .. }));
    assert_eq!(old_server.received_requests().await.unwrap().len(), 1);
    assert_eq!(h.chat.history_epoch().await.unwrap(), epoch_before);
    assert_eq!(h.chat.items().await.unwrap().len(), items_before.len());
    assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_leaves_history_and_model_unchanged_on_summarizer_failure() {
    for (label, response) in [
        (
            "max-tokens",
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse_with_usage(
                    &summary_body("truncated", 20),
                    "length",
                    100,
                    50,
                )),
        ),
        (
            "empty-summary",
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse("   ")),
        ),
        (
            "http-500",
            ResponseTemplate::new(500).set_body_string("upstream error"),
        ),
    ] {
        let old_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(response)
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
        push_turns(&h.chat, 4, 2_000).await;
        let epoch_before = h.chat.history_epoch().await.unwrap();

        let err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err(&format!("{label} must fail cleanly"));
        assert!(
            matches!(err, ModelSwitchError::ModelUnchanged { .. }),
            "{label}: {err:?}"
        );
        assert_eq!(h.chat.history_epoch().await.unwrap(), epoch_before);
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
        assert!(route_items(&h.handle).await.is_empty());
        h.handle.shutdown().await.unwrap();
    }
}

// ============================================================================
// Scenario 9: Cancellation before compaction, after compaction, and after claim
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_cancel_before_and_after_compaction_commit_preserves_old_route_and_commit_wins_after_claim(
) {
    // 9a. Cancel while summarizer request is in flight -> ModelUnchanged("cancelled"), uncompacted, old route.
    {
        let old_server = MockServer::builder().start().await;
        let req_gate = MockGate::new();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                req_gate.responder(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat_sse(&summary_body("never-committed", 20))),
                ),
            )
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
        push_turns(&h.chat, 4, 2_000).await;
        let epoch_before = h.chat.history_epoch().await.unwrap();

        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), req_gate.wait_started())
            .await
            .expect("summarizer request started");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        req_gate.release();

        let switch_res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap();
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(
            switch_res,
            Err(ModelSwitchError::ModelUnchanged {
                reason: "cancelled".into()
            })
        );
        assert_eq!(h.chat.history_epoch().await.unwrap(), epoch_before);
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
        h.handle.shutdown().await.unwrap();
    }

    // 9b. Cancel at AfterCompactBeforeRouteCommit -> CompactedModelUnchanged("cancelled"),
    //     history compacted on disk, old route active, no target RouteItem written.
    {
        let old_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body("cancel-after-compact", 20))),
            )
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
        push_turns(&h.chat, 4, 2_000).await;
        let epoch_before = h.chat.history_epoch().await.unwrap();

        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::AfterCompactBeforeRouteCommit {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            },
        ));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .expect("paused after compact");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        release.notify_one();

        let switch_res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap();
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(
            switch_res,
            Err(ModelSwitchError::CompactedModelUnchanged {
                reason: "cancelled".into()
            })
        );
        assert!(h.chat.history_epoch().await.unwrap() > epoch_before);
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
        assert!(route_items(&h.handle).await.is_empty());

        let path = h.handle.session_path();
        h.handle.shutdown().await.unwrap();
        h.chat.shutdown_history().await.unwrap();
        let reopened = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let items = reopened.items().await.unwrap();
        assert!(items.iter().any(|i| matches!(
            i,
            ConversationItem::SystemReminder(r) if r.content.contains("cancel-after-compact")
        )));
        assert!(items
            .iter()
            .all(|i| !matches!(i, ConversationItem::Route(_))));
        reopened.shutdown_history().await.unwrap();
    }

    // 9c. Late Cancel after RouteItem commit claim does NOT roll back committed switch (Ok wins).
    {
        let old_server = MockServer::builder().start().await;
        let target_server = MockServer::builder().start().await;
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let mid_route = make_route(
            "mid",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "mid-model",
                &format!("{}/v1", old_server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", target_server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(
            vec![old_route.clone(), mid_route, target_route.clone()],
            old_route,
        )
        .await;
        // First switch upgrades JSONL to v3 so subsequent RouteItem append hits WriterPause::HistoryWrite.
        h.handle
            .switch_model_with_recovery("mid", "mid-model")
            .await
            .unwrap();

        let gate =
            arm_writer_pause_for_test(&h.handle.session_path(), WriterPause::HistoryStreamWrite);
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), gate.wait_entered())
            .await
            .expect("HistoryStreamWrite entered after commit claim");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        gate.release();

        let res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap()
            .expect("commit already claimed so Ok must win");
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(res.model_id, "target-model");
        assert_eq!(h.sampler.current_endpoint(), target_route.endpoint);
        assert_eq!(
            route_items(&h.handle)
                .await
                .last()
                .map(|r| r.model.as_str()),
            Some("target-model")
        );
        h.handle.shutdown().await.unwrap();
    }
}

// ============================================================================
// Scenario 10: Rejected endpoint rollback vs unconfirmed sampling_blocked
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rolls_back_route_item_when_sampler_rejects_endpoint_after_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            "https://old.invalid/v1",
            (200_000, true),
            (4_096, true),
            true,
        ),
    );
    let (sampler, probe) = scripted_handle_with_limits(
        vec![
            sampler::ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    summary_body("rollback-after-compact", 20),
                    Vec::<protocol::ToolCall>::new(),
                ),
            }]),
            sampler::ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    "prompt-on-old-still-works",
                    Vec::<protocol::ToolCall>::new(),
                ),
            }]),
        ],
        200_000,
        4_096,
    );
    let target_route = make_route(
        "target",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "target-model",
            "https://target.invalid/v1",
            (3_000, true),
            (300, true),
            true,
        ),
    );
    let live_route = Arc::new(Mutex::new(old_route.clone()));
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler.clone(),
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "old",
            "old-model",
        ))
        .with_route_catalog(vec![old_route.clone(), target_route], ThinkingLevel::Medium)
        .with_route_slots(old_route.clone(), live_route)
        .with_active_route(old_route.clone())
        .with_tool_scope(ToolScope::AllowSet(Default::default()))
        .with_skills(SkillsConfig {
            enabled: false,
            ..Default::default()
        })
        .with_small_model(SmallModelRoute::UnavailableInConnection {
            provider: "disabled".into(),
            model: "none".into(),
        })
        .with_agents_md(false),
    );
    handle
        .set_route("old".into(), "old-model".into())
        .await
        .unwrap();
    push_turns(&chat, 4, 2_000).await;

    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
    let err = handle
        .switch_model_with_recovery("target", "target-model")
        .await
        .expect_err("rejected target endpoint after compaction must roll back");
    assert!(matches!(
        err,
        ModelSwitchError::CompactedModelUnchanged { .. }
    ));
    assert_eq!(sampler.model(), "old-model");
    let rows = route_items(&handle).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].model, "target-model");
    assert_eq!(rows[1].model, "old-model");

    // sampling_blocked == false -> follow-up prompt succeeds on old model!
    let follow = submit_prompt(&handle, "after-rollback", "still works").await;
    assert_eq!(
        follow,
        TurnOutcome::Completed {
            final_text: "prompt-on-old-still-works".into()
        }
    );

    // Reopening JSONL restores compacted history on old route.
    let session_path = handle.session_path();
    handle.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();
    let reopened = ChatStateHandle::load(session_path, "sys".into())
        .await
        .unwrap();
    let items = reopened.items().await.unwrap();
    assert!(items.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r) if r.content.contains("rollback-after-compact")
    )));
    assert_eq!(
        items
            .iter()
            .filter_map(|i| match i {
                ConversationItem::Route(r) => Some(r.model.as_str()),
                _ => None,
            })
            .next_back(),
        Some("old-model")
    );
    reopened.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_blocks_sampling_when_compaction_or_route_commit_is_unconfirmed() {
    // Fault 1: commit_compact post-rename reopen fault -> UnconfirmedSamplingBlocked
    {
        let old_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body("unconfirmed-compact", 20))),
            )
            .expect(1)
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;
        push_turns(&h.chat, 4, 2_000).await;

        // Post-rename double reopen failure makes commit_compact return PersistenceFailed.
        persist_fault::fail_reopen_after_rewrite_for(h.handle.session_path());
        persist_fault::fail_reopen_after_rewrite_for(h.handle.session_path());

        let err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("unconfirmed compact must block sampling");
        assert!(matches!(
            err,
            ModelSwitchError::UnconfirmedSamplingBlocked { .. }
        ));
        let blocked_turn = submit_prompt(&h.handle, "p-blocked", "hello").await;
        assert!(matches!(blocked_turn, TurnOutcome::Error { .. }));
        assert_eq!(old_server.received_requests().await.unwrap().len(), 1);
        h.handle.shutdown().await.unwrap();
    }

    // Fault 2: append_route PersistenceFailed inside prepare_route_usage -> UnconfirmedSamplingBlocked
    {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
            .expect(0)
            .mount(&server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;
        persist_fault::fail_route_save_after(h.handle.session_path(), 0);
        let err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("append_route PersistenceFailed must block sampling");
        assert!(matches!(
            err,
            ModelSwitchError::UnconfirmedSamplingBlocked { .. }
        ));
        let blocked_turn = submit_prompt(&h.handle, "p-blocked-route", "hello").await;
        assert!(matches!(blocked_turn, TurnOutcome::Error { .. }));
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        h.handle.shutdown().await.unwrap();
    }

    // Fault 3: try_update_route_endpoint Unconfirmed -> UnconfirmedSamplingBlocked
    {
        let server = MockServer::builder().start().await;
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;
        h.handle.set_next_route_endpoint_unconfirmed_for_test();
        let err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("unconfirmed sampler endpoint must block sampling");
        assert!(matches!(
            err,
            ModelSwitchError::UnconfirmedSamplingBlocked { .. }
        ));
        let blocked_turn = submit_prompt(&h.handle, "p-blocked-ep", "hello").await;
        assert!(matches!(blocked_turn, TurnOutcome::Error { .. }));
        h.handle.shutdown().await.unwrap();
    }

    // Fault 4: failed refresh publication -> UnconfirmedSamplingBlocked
    {
        let dir = tempfile::tempdir().unwrap();
        let producer = Arc::new(Mutex::new(None));
        let chat = ChatStateHandle::spawn_with_writer(
            dir.path().join("session.jsonl"),
            FlipPolicyOnModelWriter {
                model: "target-model".into(),
                producer: Arc::clone(&producer),
            },
            "sys".into(),
        )
        .await
        .unwrap();
        let budget = protocol::ContentBudget::new(256, 8 * 1024 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 64,
                retained_growth: 0,
            })
            .unwrap();
        let policy = EventDeliveryPolicy::ReliablePrepared(budget, admission);
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                "https://old.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness_with_chat(
            dir,
            chat,
            vec![old_route.clone(), target_route],
            old_route,
            Some(policy),
        )
        .await;
        *producer.lock().unwrap() = Some(h.handle.frozen_event_sender_for_test().unwrap());
        let err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("failed refresh publication must block sampling");
        assert!(matches!(
            err,
            ModelSwitchError::UnconfirmedSamplingBlocked { .. }
        ));
        let blocked_turn = submit_prompt(&h.handle, "p-blocked-pub", "hello").await;
        assert!(matches!(blocked_turn, TurnOutcome::Error { .. }));
        h.handle.shutdown().await.unwrap();
    }

    // Fault 5: failed compensating RouteItem rollback after endpoint rejection -> UnconfirmedSamplingBlocked
    {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn_with_writer(
            dir.path().join("session.jsonl"),
            FailRouteWriter {
                needle: "\"model\":\"old-model\"".into(),
                armed: true,
            },
            "sys".into(),
        )
        .await
        .unwrap();
        let (sampler, probe) = scripted_handle_with_limits(Vec::new(), 64_000, 1_024);
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                "https://old.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let live_route = Arc::new(Mutex::new(old_route.clone()));
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(ProviderScope::new(
                ApiBackend::ChatCompletions,
                "old",
                "old-model",
            ))
            .with_route_catalog(vec![old_route.clone(), target_route], ThinkingLevel::Medium)
            .with_route_slots(old_route.clone(), live_route)
            .with_active_route(old_route)
            .with_tool_scope(ToolScope::AllowSet(Default::default()))
            .with_skills(SkillsConfig {
                enabled: false,
                ..Default::default()
            })
            .with_small_model(SmallModelRoute::UnavailableInConnection {
                provider: "disabled".into(),
                model: "none".into(),
            })
            .with_agents_md(false),
        );
        probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
        let err = handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("failed compensating rollback must block sampling");
        assert!(matches!(
            err,
            ModelSwitchError::UnconfirmedSamplingBlocked { .. }
        ));
        let blocked_turn = submit_prompt(&handle, "p-blocked-comp", "hello").await;
        assert!(matches!(blocked_turn, TurnOutcome::Error { .. }));
        handle.shutdown().await.unwrap();
    }

    // Fault 6: v3/v4 session short append IO failure (ChatError::Io) during RouteItem commit ->
    // UnconfirmedSamplingBlocked, sampling_blocked == true, and queued prompt remains paused.
    {
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                "https://old.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let mid_route = make_route(
            "mid",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "mid-model",
                "https://mid.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), mid_route, target_route], old_route).await;
        // First route switch upgrades JSONL to SchemaV3/V4 so next RouteItem append uses persistence.append.
        h.handle
            .switch_model_with_recovery("mid", "mid-model")
            .await
            .unwrap();

        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::InsideCommitGateBeforeDecision {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            },
        ));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .expect("inside commit gate before short append fault");

        let (q_tx, mut q_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Prompt {
            prompt_id: "q-short-append".into(),
            text: "queued-during-short-append".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: q_tx,
            accepted_to: None,
            client_submission: None,
        });
        persist_fault::fail_short_append_for(h.handle.session_path());
        release.notify_one();

        let err = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap()
            .expect_err("short append IO error on v3/v4 route save must block sampling");
        assert!(matches!(
            err,
            ModelSwitchError::UnconfirmedSamplingBlocked { .. }
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            q_rx.try_recv().is_err(),
            "queued prompt must stay paused when short append sets sampling_blocked"
        );
        let blocked_turn = submit_prompt(&h.handle, "p-blocked-short", "hello").await;
        assert!(matches!(blocked_turn, TurnOutcome::Error { .. }));
        h.handle.shutdown().await.unwrap();
    }
}

// ============================================================================
// Scenario 11: Commit gate detects post-compaction notice overflow, config/window
//              drift, and serializes concurrent notices cleanly
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_commit_gate_rejects_post_compaction_overflow_notice_and_config_drift_and_preserves_queued_notice(
) {
    // 11a. Large BackgroundTaskNotice appended at AfterCompactBeforeRouteCommit overflows B.
    {
        let old_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body("post-compact-notice", 20))),
            )
            .expect(1)
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
        push_turns(&h.chat, 4, 2_000).await;

        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::AfterCompactBeforeRouteCommit {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            },
        ));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .expect("paused before gate");

        h.chat
            .append_background_task_notice(BackgroundTaskNoticeDraft {
                delivery_id: "bg-huge".into(),
                entries: Vec::new(),
                remaining_pending: 0,
                summary: format!("late huge notice {}", "n".repeat(14_000)),
            })
            .await
            .unwrap();
        release.notify_one();

        let res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            res,
            Err(ModelSwitchError::CompactedModelUnchanged { .. })
        ));
        assert!(route_items(&h.handle).await.is_empty());
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
        let items = h.chat.items().await.unwrap();
        assert!(items.iter().any(|i| matches!(
            i,
            ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == "bg-huge"
        )));
        h.handle.shutdown().await.unwrap();
    }

    // 11b. Mutating discovered target window (shrinking W below compacted size, or O >= W)
    //      and config_revision drift at AfterCompactBeforeRouteCommit are rejected by commit gate.
    {
        let old_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body("window-drift", 25))),
            )
            .expect(2)
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (sampler::DEFAULT_CONTEXT_WINDOW, false),
                (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
                true,
            ),
        );
        let h = spawn_harness(
            vec![old_route.clone(), target_route.clone()],
            old_route.clone(),
        )
        .await;
        push_turns(&h.chat, 8, 4_000).await;
        // Start with cached discovered W = 8_000 so preflight compacts.
        h.handle.set_discovered_route_window_for_test(
            "target",
            "target-model",
            Some(8_000),
            Some(400),
        );

        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::AfterCompactBeforeRouteCommit {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            },
        ));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .unwrap();
        // Background discovery shrinks W below compacted size!
        h.handle.set_discovered_route_window_for_test(
            "target",
            "target-model",
            Some(200),
            Some(50),
        );
        release.notify_one();
        let res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            res,
            Err(ModelSwitchError::CompactedModelUnchanged { .. })
        ));
        assert!(route_items(&h.handle).await.is_empty());

        // Second check: config_revision drift while paused after compaction.
        push_turns(&h.chat, 8, 4_000).await;
        h.handle.set_discovered_route_window_for_test(
            "target",
            "target-model",
            Some(8_000),
            Some(400),
        );
        let paused2 = Arc::new(Notify::new());
        let release2 = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::AfterCompactBeforeRouteCommit {
                started: Arc::clone(&paused2),
                release: Arc::clone(&release2),
            },
        ));
        let switch_rx2 = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused2.notified())
            .await
            .unwrap();
        h.handle.bump_config_revision_for_test();
        release2.notify_one();
        let res2 = timeout(Duration::from_secs(3), switch_rx2)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            res2,
            Err(ModelSwitchError::CompactedModelUnchanged { .. })
        ));
        assert!(route_items(&h.handle).await.is_empty());
        h.handle.shutdown().await.unwrap();
    }

    // 11c. InsideCommitGateBeforeDecision (<200ms hold): concurrent append_background_task_notice
    //      waits behind RouteItem commit, switch returns Ok, notice persists after RouteItem once.
    {
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                "https://old.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;

        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::InsideCommitGateBeforeDecision {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            },
        ));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .expect("inside commit gate");

        let chat_clone = h.chat.clone();
        let notice_fut = tokio::spawn(async move {
            chat_clone
                .append_background_task_notice(BackgroundTaskNoticeDraft {
                    delivery_id: "bg-concurrent".into(),
                    entries: Vec::new(),
                    remaining_pending: 0,
                    summary: "finished cleanly".into(),
                })
                .await
        });
        // Brief (<200ms) yield so notice request enters ChatActor's mailbox while RouteUsageAdmission holds cmd_rx.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!notice_fut.is_finished(), "notice must wait behind gate");
        release.notify_one();

        let switch_res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap()
            .expect("switch must commit");
        assert_eq!(switch_res.fit_status, ModelSwitchFitStatus::DirectFit);
        let receipt = timeout(Duration::from_secs(3), notice_fut)
            .await
            .unwrap()
            .unwrap()
            .expect("queued notice must resolve Ok");
        assert!(receipt.notice_seq > 0);

        let items = h.chat.items().await.unwrap();
        let route_pos = items
            .iter()
            .position(|i| matches!(i, ConversationItem::Route(r) if r.model == "target-model"))
            .expect("RouteItem persisted");
        let notice_positions: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(idx, i)| match i {
                ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == "bg-concurrent" => {
                    Some(idx)
                }
                _ => None,
            })
            .collect();
        assert_eq!(notice_positions.len(), 1, "notice must deduplicate once");
        assert!(
            notice_positions[0] > route_pos,
            "notice ({}) must persist after RouteItem ({route_pos})",
            notice_positions[0]
        );
        h.handle.shutdown().await.unwrap();
    }
}

// ============================================================================
// Scenario 12: Busy rejection, prompt queueing, shutdown/drop permit release,
//              and unchanged SessionHandle::set_route
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_rejects_busy_operations_queues_prompts_without_preemption_and_preserves_set_route()
{
    // 12a. Active turn / active manual /compact rejects switch_model_with_recovery with ModelUnchanged.
    {
        let server = MockServer::builder().start().await;
        let turn_gate = MockGate::new();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                turn_gate.responder(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat_sse("turn-done")),
                ),
            )
            .mount(&server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;

        let handle_prompt = Arc::clone(&h.handle);
        let prompt_task =
            tokio::spawn(async move { submit_prompt(&handle_prompt, "active-1", "running").await });
        timeout(Duration::from_secs(3), turn_gate.wait_started())
            .await
            .unwrap();

        let busy_err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("active turn must reject switch");
        assert!(matches!(busy_err, ModelSwitchError::ModelUnchanged { .. }));
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);

        // Also queue a follow-up prompt while turn is active, then verify queued-prompt state rejects switch too.
        let (queued_tx, queued_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Prompt {
            prompt_id: "queued-during-turn".into(),
            text: "queued-while-turn".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: queued_tx,
            accepted_to: None,
            client_submission: None,
        });
        let queued_busy_err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("queued prompt must reject switch");
        assert!(matches!(
            queued_busy_err,
            ModelSwitchError::ModelUnchanged { .. }
        ));

        turn_gate.release();
        let _ = prompt_task.await.unwrap();
        let _ = queued_rx.await.unwrap();
        h.handle.shutdown().await.unwrap();
    }

    // 12a-2. Active manual /compact rejects switch_model_with_recovery with ModelUnchanged.
    {
        let server = MockServer::builder().start().await;
        let compact_gate = MockGate::new();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                compact_gate.responder(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat_sse(&summary_body("manual-compact-busy", 20))),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
        push_turns(&h.chat, 3, 200).await;

        let (compact_tx, compact_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: compact_tx,
        });
        timeout(Duration::from_secs(3), compact_gate.wait_started())
            .await
            .unwrap();

        let err = h
            .handle
            .switch_model_with_recovery("target", "target-model")
            .await
            .expect_err("active manual compact must reject switch");
        assert!(matches!(err, ModelSwitchError::ModelUnchanged { .. }));
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);

        compact_gate.release();
        let _ = compact_rx.await.unwrap();
        h.handle.shutdown().await.unwrap();
    }

    // 12b. Mid-switch compaction: busy commands return Err; prompts queue (with images)
    //      and dispatch in FIFO order to target on Ok!
    {
        let old_server = MockServer::builder().start().await;
        let target_server = MockServer::builder().start().await;
        let compact_gate = MockGate::new();

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                compact_gate.responder(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat_sse(&summary_body("mid-switch-queue", 20))),
                ),
            )
            .expect(1)
            .mount(&old_server)
            .await;

        let target_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let target_seen_clone = Arc::clone(&target_seen);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |req: &Request| {
                let body_str = String::from_utf8_lossy(&req.body).to_string();
                target_seen_clone.lock().unwrap().push(body_str.clone());
                let reply = if body_str.contains("queued-2") {
                    "reply-2"
                } else {
                    "reply-1"
                };
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(reply))
            })
            .expect(2)
            .mount(&target_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let mut target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", target_server.uri()),
                (32_000, true),
                (1_024, true),
                true,
            ),
        );
        target_route.reasoning = true;
        target_route
            .thinking_map
            .insert(ThinkingLevel::High, "high".into());

        let mut h = spawn_harness(vec![old_route.clone(), target_route.clone()], old_route).await;
        push_turns(&h.chat, 10, 14_000).await;

        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), compact_gate.wait_started())
            .await
            .unwrap();

        // Busy commands must fail while switch is in flight.
        let (busy_compact_tx, busy_compact_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: busy_compact_tx,
        });
        assert!(busy_compact_rx.await.unwrap().is_err());
        assert!(h
            .handle
            .replace_routes(vec![target_route.clone()], ThinkingLevel::Medium)
            .await
            .is_err());
        assert!(h.handle.set_effort(ThinkingLevel::High).await.is_err());
        assert!(h.handle.set_effort_auto(true).await.is_err());
        assert!(matches!(
            h.handle
                .switch_model_with_recovery("target", "target-model")
                .await,
            Err(ModelSwitchError::ModelUnchanged { .. })
        ));

        // Rewind & ReloadResources also return busy/error mid-switch.
        let (rw_tx, rw_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Rewind {
            target: None,
            respond_to: rw_tx,
        });
        assert!(!rw_rx.await.unwrap().message.is_empty());
        let reload = h.handle.submit_reload_resources();
        assert!(reload.completion.await.unwrap().is_err());

        // Queue two prompts while switch compaction is running (one with an image attachment!).
        let img_path = h.dir.path().join("queued.png");
        let valid_png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0xE0, 0x51, 0xB2, 0x00, 0x00, 0x00, 0xA4, 0x00, 0x67, 0x98, 0xD0, 0xE0,
            0x98, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&img_path, valid_png).unwrap();
        let (p1_tx, p1_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Prompt {
            prompt_id: "q1".into(),
            text: "queued-1 [image]".into(),
            image_spans: vec![ImageSpan {
                id: "img-1".into(),
                start: 9,
                end: 16,
                placeholder: "[image]".into(),
                image: ImageRef::path(img_path.to_string_lossy().to_string()),
            }],
            route: FollowUpRoute::Queue,
            respond_to: p1_tx,
            accepted_to: None,
            client_submission: None,
        });
        let (p2_tx, p2_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Prompt {
            prompt_id: "q2".into(),
            text: "queued-2".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: p2_tx,
            accepted_to: None,
            client_submission: None,
        });

        // Neither prompt may dispatch before switch completes.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(target_server.received_requests().await.unwrap().len(), 0);

        compact_gate.release();
        let switch_res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap()
            .expect("switch must commit");
        assert_eq!(switch_res.fit_status, ModelSwitchFitStatus::Compacted);

        let out1 = timeout(Duration::from_secs(3), p1_rx)
            .await
            .unwrap()
            .unwrap();
        let out2 = timeout(Duration::from_secs(3), p2_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            out1,
            TurnOutcome::Completed {
                final_text: "reply-1".into()
            }
        );
        assert_eq!(
            out2,
            TurnOutcome::Completed {
                final_text: "reply-2".into()
            }
        );
        {
            let seen = target_seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert!(seen[0].contains("queued-1") && !seen[0].contains("queued-2"));
            assert!(seen[1].contains("queued-2"));
        }

        // Drain OperationStarted/Finished(Compacting) check.
        let mut ops = Vec::new();
        while let Ok(ev) = h.events.try_recv() {
            match ev {
                SessionEvent::OperationStarted {
                    operation: SessionOperation::Compacting,
                } => ops.push("start"),
                SessionEvent::OperationFinished {
                    operation: SessionOperation::Compacting,
                } => ops.push("finish"),
                _ => {}
            }
            h.events.finish_write();
        }
        assert_eq!(ops, vec!["start", "finish"]);
        h.handle.shutdown().await.unwrap();
    }

    // 12b-2. Known Err from switch compaction dispatches queued prompts to the old route in FIFO order.
    {
        let old_server = MockServer::builder().start().await;
        let compact_gate = MockGate::new();
        let old_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("<summary_request>"))
            .respond_with(
                compact_gate.responder(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat_sse(&summary_body("too-big", 1_500))),
                ),
            )
            .expect(1)
            .mount(&old_server)
            .await;
        let old_bodies_clone = Arc::clone(&old_bodies);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("run-on-old"))
            .respond_with(move |req: &Request| {
                let body = String::from_utf8_lossy(&req.body).to_string();
                old_bodies_clone.lock().unwrap().push(body);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse("old-route-reply"))
            })
            .expect(1)
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route.clone()).await;
        push_turns(&h.chat, 4, 2_000).await;

        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), compact_gate.wait_started())
            .await
            .unwrap();

        let (q_tx, q_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Prompt {
            prompt_id: "q-old-fallback".into(),
            text: "run-on-old".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: q_tx,
            accepted_to: None,
            client_submission: None,
        });
        compact_gate.release();

        let switch_res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            switch_res,
            Err(ModelSwitchError::ModelUnchanged { .. })
        ));
        let q_out = timeout(Duration::from_secs(3), q_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            q_out,
            TurnOutcome::Completed {
                final_text: "old-route-reply".into()
            }
        );
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
        assert!(old_bodies
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("run-on-old")));
        h.handle.shutdown().await.unwrap();
    }

    // 12c. Shutdown during in-flight switch cancels compaction cleanly & releases permit;
    //      sampling_blocked == true keeps queued prompts paused.
    {
        let old_server = MockServer::builder().start().await;
        let compact_gate = MockGate::new();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                compact_gate.responder(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat_sse(&summary_body("never", 20))),
                ),
            )
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                "https://target.invalid/v1",
                (3_000, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;
        push_turns(&h.chat, 4, 2_000).await;

        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), compact_gate.wait_started())
            .await
            .unwrap();
        let probe = h.handle.actor_exit_probe();
        let shut_handle = Arc::clone(&h.handle);
        let shut_task = tokio::spawn(async move { shut_handle.shutdown().await });
        compact_gate.release();

        timeout(Duration::from_secs(3), shut_task)
            .await
            .unwrap()
            .unwrap()
            .expect("shutdown during in-flight switch must succeed cleanly");
        assert!(probe.exited());
        assert!(matches!(switch_rx.await, Ok(Err(_)) | Err(_)));
    }

    // 12d. Queued prompt stays paused (does not auto-dispatch) when switch ends with UnconfirmedSamplingBlocked.
    {
        let server = MockServer::builder().start().await;
        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let target_route = make_route(
            "target",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "target-model",
                &format!("{}/v1", server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), target_route], old_route).await;
        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle.set_model_switch_test_pause(Some(
            ModelSwitchTestPause::InsideCommitGateBeforeDecision {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            },
        ));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("target", "target-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .unwrap();
        h.handle.set_next_route_endpoint_unconfirmed_for_test();
        let (q_tx, mut q_rx) = oneshot::channel();
        h.handle.send(SessionCommand::Prompt {
            prompt_id: "q-paused".into(),
            text: "should stay paused".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: q_tx,
            accepted_to: None,
            client_submission: None,
        });
        release.notify_one();
        let res = timeout(Duration::from_secs(3), switch_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            res,
            Err(ModelSwitchError::UnconfirmedSamplingBlocked { .. })
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            q_rx.try_recv().is_err(),
            "queued prompt must stay paused when sampling_blocked == true"
        );
        h.handle.shutdown().await.unwrap();
    }

    // 12e. SessionHandle::set_route on oversized context still switches directly without preflight compaction.
    {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("never")))
            .expect(0)
            .mount(&server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", server.uri()),
                (200_000, true),
                (4_096, true),
                true,
            ),
        );
        let tiny_target = make_route(
            "tiny",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "tiny-model",
                &format!("{}/v1", server.uri()),
                (1_000, true),
                (100, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), tiny_target.clone()], old_route).await;
        push_turns(&h.chat, 4, 2_000).await;
        h.handle
            .set_route("tiny".into(), "tiny-model".into())
            .await
            .expect("legacy set_route must still switch directly");
        assert_eq!(h.sampler.current_endpoint(), tiny_target.endpoint);
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        h.handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_with_excluded_last_turn_anchors_compaction_on_last_visible_turn() {
    let old_server = MockServer::builder().start().await;
    let target_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("<summary_request>"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(chat_sse(&summary_body("excluded-last-turn-summary", 30))),
        )
        .expect(1)
        .mount(&old_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("on-small-target")))
        .expect(1)
        .mount(&target_server)
        .await;

    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", old_server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    let small_route = make_route(
        "small",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "small-model",
            &format!("{}/v1", target_server.uri()),
            (1_500, true),
            (300, true),
            true,
        ),
    );
    let h = spawn_harness(vec![old_route.clone(), small_route], old_route).await;

    // 1. Seed an older visible turn (must be compacted away), a last visible user turn (must be
    //    preserved as anchor by both preflight and compaction), and an oversized excluded last turn.
    let p1 = h.chat.reserve_prompt_index().await.unwrap();
    h.chat
        .push_indexed_user_message(format!("older turn 1: {}", "o".repeat(3_000)), p1)
        .await
        .unwrap();
    h.chat
        .push_assistant(AssistantItem {
            content: format!("older reply 1: {}", "a".repeat(3_000)),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    let p2 = h.chat.reserve_prompt_index().await.unwrap();
    h.chat
        .push_indexed_user_message(format!("last visible prompt: {}", "v".repeat(200)), p2)
        .await
        .unwrap();
    h.chat
        .push_assistant(AssistantItem {
            content: format!("last visible reply: {}", "r".repeat(200)),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    let p3 = h.chat.reserve_prompt_index().await.unwrap();
    h.chat
        .push_indexed_user_message(format!("excluded last prompt: {}", "e".repeat(4_000)), p3)
        .await
        .unwrap();
    h.chat
        .push_assistant(AssistantItem {
            content: format!("excluded last reply: {}", "x".repeat(4_000)),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    h.chat.associate_prompt_id("turn-p3", p3).await.unwrap();
    h.chat
        .exclude_turn_from_model_context("turn-p3")
        .await
        .unwrap();

    let res = timeout(
        Duration::from_secs(5),
        h.handle
            .start_switch_model_with_recovery("small", "small-model")
            .unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        res,
        Ok(ModelSwitchSuccess {
            route_name: "small".into(),
            model_id: "small-model".into(),
            fit_status: ModelSwitchFitStatus::Compacted,
        })
    );
    assert!(
        h.chat
            .excluded_prompt_indexes()
            .await
            .unwrap()
            .contains(&p3),
        "excluded prompt boundary must survive compaction"
    );

    let visible = h.chat.model_context_items().await.unwrap();
    assert!(
        visible.iter().any(|item| matches!(
            item,
            ConversationItem::User(u) if u.content.contains("last visible prompt")
        )),
        "compaction must preserve the last visible user turn as anchor: {visible:?}"
    );
    assert!(
        visible.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.compaction_summary
        )),
        "compaction summary must stay visible after omit_excluded_turns: {visible:?}"
    );
    assert!(visible.iter().all(|item| match item {
        ConversationItem::User(u) => {
            !u.content.contains("older turn 1") && !u.content.contains("excluded last prompt")
        }
        ConversationItem::Assistant(a) => !a.content.contains("excluded last reply"),
        _ => true,
    }));

    let outcome = submit_prompt(&h.handle, "follow-after-excl", "follow up").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "on-small-target".into()
        }
    );
    let target_reqs = target_server.received_requests().await.unwrap();
    assert_eq!(target_reqs.len(), 1);
    let body = String::from_utf8_lossy(&target_reqs[0].body);
    assert!(body.contains("last visible prompt"));
    assert!(body.contains("excluded-last-turn-summary"));
    assert!(!body.contains("older turn 1"));
    assert!(!body.contains("excluded last prompt"));
    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_with_excluded_last_turn_handles_concurrent_notices_before_compaction_commit() {
    // 1. Concurrent notice within strict target budget B arrives during BeforeCompactionCommit
    //    while last turn is excluded -> spliced ahead of excluded turn and sent to target model.
    {
        let old_server = MockServer::builder().start().await;
        let target_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("<summary_request>"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(chat_sse(&summary_body("excl-concurrent-small", 30))),
            )
            .expect(1)
            .mount(&old_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("on-small-target")))
            .expect(1)
            .mount(&target_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let small_route = make_route(
            "small",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "small-model",
                &format!("{}/v1", target_server.uri()),
                (1_500, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), small_route], old_route).await;

        let p1 = h.chat.reserve_prompt_index().await.unwrap();
        h.chat
            .push_indexed_user_message(format!("older turn 1: {}", "o".repeat(3_000)), p1)
            .await
            .unwrap();
        h.chat
            .push_assistant(AssistantItem {
                content: format!("older reply 1: {}", "a".repeat(3_000)),
                tool_calls: Vec::new(),
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        let p2 = h.chat.reserve_prompt_index().await.unwrap();
        h.chat
            .push_indexed_user_message(format!("last visible prompt: {}", "v".repeat(200)), p2)
            .await
            .unwrap();
        h.chat
            .push_assistant(AssistantItem {
                content: format!("last visible reply: {}", "r".repeat(200)),
                tool_calls: Vec::new(),
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        let p3 = h.chat.reserve_prompt_index().await.unwrap();
        h.chat
            .push_indexed_user_message(format!("excluded last prompt: {}", "e".repeat(4_000)), p3)
            .await
            .unwrap();
        h.chat
            .push_assistant(AssistantItem {
                content: format!("excluded last reply: {}", "x".repeat(4_000)),
                tool_calls: Vec::new(),
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        h.chat.associate_prompt_id("turn-p3", p3).await.unwrap();
        h.chat
            .exclude_turn_from_model_context("turn-p3")
            .await
            .unwrap();

        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle
            .set_model_switch_test_pause(Some(ModelSwitchTestPause::BeforeCompactionCommit {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            }));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("small", "small-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .expect("paused before compaction commit");

        h.chat
            .append_background_task_notice(BackgroundTaskNoticeDraft {
                delivery_id: "bg-concurrent-small".into(),
                entries: Vec::new(),
                remaining_pending: 0,
                summary: "concurrent bg task notice visible post-switch".into(),
            })
            .await
            .unwrap();
        release.notify_one();

        let res = timeout(Duration::from_secs(5), switch_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            res,
            Ok(ModelSwitchSuccess {
                route_name: "small".into(),
                model_id: "small-model".into(),
                fit_status: ModelSwitchFitStatus::Compacted,
            })
        );

        let visible = h.chat.model_context_items().await.unwrap();
        assert!(visible.iter().any(|item| matches!(
            item,
            ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == "bg-concurrent-small"
        )));

        let outcome = submit_prompt(&h.handle, "follow-after-concurrent", "follow up").await;
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: "on-small-target".into()
            }
        );
        let target_reqs = target_server.received_requests().await.unwrap();
        assert_eq!(target_reqs.len(), 1);
        let body = String::from_utf8_lossy(&target_reqs[0].body);
        assert!(body.contains("concurrent bg task notice visible post-switch"));
        assert!(!body.contains("excluded last prompt"));
        h.handle.shutdown().await.unwrap();
    }

    // 2. Oversized concurrent notice arriving during BeforeCompactionCommit while last turn is
    //    excluded must be counted against strict target budget B and rejected at commit_compact.
    {
        let old_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("<summary_request>"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(chat_sse(&summary_body("excl-concurrent-overflow", 30))),
            )
            .expect(1)
            .mount(&old_server)
            .await;

        let old_route = make_route(
            "old",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "old-model",
                &format!("{}/v1", old_server.uri()),
                (64_000, true),
                (1_024, true),
                true,
            ),
        );
        let small_route = make_route(
            "small",
            make_endpoint(
                ApiBackend::ChatCompletions,
                "small-model",
                "https://target.invalid/v1",
                (1_500, true),
                (300, true),
                true,
            ),
        );
        let h = spawn_harness(vec![old_route.clone(), small_route], old_route.clone()).await;

        let p1 = h.chat.reserve_prompt_index().await.unwrap();
        h.chat
            .push_indexed_user_message(format!("older turn 1: {}", "o".repeat(3_000)), p1)
            .await
            .unwrap();
        h.chat
            .push_assistant(AssistantItem {
                content: format!("older reply 1: {}", "a".repeat(3_000)),
                tool_calls: Vec::new(),
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        let p2 = h.chat.reserve_prompt_index().await.unwrap();
        h.chat
            .push_indexed_user_message(format!("last visible prompt: {}", "v".repeat(200)), p2)
            .await
            .unwrap();
        h.chat
            .push_assistant(AssistantItem {
                content: format!("last visible reply: {}", "r".repeat(200)),
                tool_calls: Vec::new(),
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        let p3 = h.chat.reserve_prompt_index().await.unwrap();
        h.chat
            .push_indexed_user_message(format!("excluded last prompt: {}", "e".repeat(4_000)), p3)
            .await
            .unwrap();
        h.chat
            .push_assistant(AssistantItem {
                content: format!("excluded last reply: {}", "x".repeat(4_000)),
                tool_calls: Vec::new(),
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        h.chat.associate_prompt_id("turn-p3", p3).await.unwrap();
        h.chat
            .exclude_turn_from_model_context("turn-p3")
            .await
            .unwrap();

        let epoch_before = h.chat.history_epoch().await.unwrap();
        let paused = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.handle
            .set_model_switch_test_pause(Some(ModelSwitchTestPause::BeforeCompactionCommit {
                started: Arc::clone(&paused),
                release: Arc::clone(&release),
            }));
        let switch_rx = h
            .handle
            .start_switch_model_with_recovery("small", "small-model")
            .unwrap();
        timeout(Duration::from_secs(3), paused.notified())
            .await
            .expect("paused before compaction commit");

        h.chat
            .append_background_task_notice(BackgroundTaskNoticeDraft {
                delivery_id: "bg-concurrent-huge".into(),
                entries: Vec::new(),
                remaining_pending: 0,
                summary: format!("late huge concurrent notice {}", "n".repeat(12_000)),
            })
            .await
            .unwrap();
        release.notify_one();

        let res = timeout(Duration::from_secs(5), switch_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(res, Err(ModelSwitchError::ModelUnchanged { .. })),
            "overflowing concurrent notice must fail commit_compact with ModelUnchanged, got {res:?}"
        );
        assert_eq!(h.chat.history_epoch().await.unwrap(), epoch_before);
        assert!(route_items(&h.handle).await.is_empty());
        assert_eq!(h.sampler.current_endpoint(), old_route.endpoint);
        let items = h.chat.items().await.unwrap();
        assert!(items.iter().any(|i| matches!(
            i,
            ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == "bg-concurrent-huge"
        )));
        h.handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_discovery_promotes_unknown_window_to_direct_fit() {
    let server = MockServer::builder().start().await;
    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", server.uri()),
            (64_000, true),
            (1_024, true),
            true,
        ),
    );
    let unknown_route = make_route(
        "unknown",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "unknown-model",
            &format!("{}/v1", server.uri()),
            (sampler::DEFAULT_CONTEXT_WINDOW, false),
            (sampler::DEFAULT_MAX_COMPLETION_TOKENS, false),
            true,
        ),
    );
    let h = spawn_harness(vec![old_route.clone(), unknown_route], old_route).await;
    push_turns(&h.chat, 1, 200).await;

    let paused = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.handle.set_model_switch_test_pause(Some(
        ModelSwitchTestPause::AfterCompactBeforeRouteCommit {
            started: Arc::clone(&paused),
            release: Arc::clone(&release),
        },
    ));
    let switch_rx = h
        .handle
        .start_switch_model_with_recovery("unknown", "unknown-model")
        .unwrap();
    timeout(Duration::from_secs(3), paused.notified())
        .await
        .unwrap();
    h.handle.set_discovered_route_window_for_test(
        "unknown",
        "unknown-model",
        Some(32_000),
        Some(1_024),
    );
    release.notify_one();

    let res = timeout(Duration::from_secs(3), switch_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        res,
        Ok(ModelSwitchSuccess {
            route_name: "unknown".into(),
            model_id: "unknown-model".into(),
            fit_status: ModelSwitchFitStatus::DirectFit,
        })
    );
    h.handle.shutdown().await.unwrap();
}
