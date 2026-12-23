use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat::ChatStateHandle;
use protocol::{
    ApiBackend, AssistantItem, AuthScheme, BackendToolCallItem, ConversationItem, ProviderRawItem,
    ProviderScope, ReasoningItem, ThinkingLevel,
};
use sampler::{EndpointUpdate, SamplerConfig};
use shell::{
    sampler_config_from_route, AgentHost, FollowUpRoute, RouteSnapshot, SessionCommand,
    SessionEventReceiver, SessionHandle, SessionWiring, SkillsConfig, SmallModelRoute, ToolScope,
    TurnOutcome,
};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tools::AtomicPermission;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn make_endpoint(
    backend: ApiBackend,
    model: &str,
    base_url: &str,
    context_window: u64,
    max_completion_tokens: u32,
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
        max_completion_tokens,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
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
    let chunk = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
    });
    let done = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30}
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

fn responses_sse(text: &str) -> String {
    let event = serde_json::json!({
        "type": "response.completed",
        "response": {
            "id": "resp-1",
            "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}],
            "usage": {"input_tokens": 20, "output_tokens": 10, "total_tokens": 30}
        }
    });
    format!("event: response.completed\ndata: {event}\n\n")
}

fn messages_sse(text: &str) -> String {
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": text}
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

fn summary_body() -> String {
    format!(
        "<summary>ordinary compaction summary with enough detail to continue. {}</summary>",
        "continued context detail. ".repeat(32)
    )
}

struct Harness {
    handle: Arc<SessionHandle>,
    chat: ChatStateHandle,
    _dir: tempfile::TempDir,
    _events: SessionEventReceiver,
}

async fn spawn_harness(routes: Vec<RouteSnapshot>, active: RouteSnapshot) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let mut cfg: SamplerConfig = sampler_config_from_route(&active, 85).unwrap();
    cfg.provider_scope = ProviderScope::new(
        active.endpoint.api_backend,
        active.route_name.clone(),
        active.model_id.clone(),
    );
    let sampler = sampler::SamplerHandle::spawn(cfg);
    let live_route = Arc::new(Mutex::new(active.clone()));
    let wiring = SessionWiring::new(ProviderScope::new(
        active.endpoint.api_backend,
        active.route_name.clone(),
        active.model_id.clone(),
    ))
    .with_route_catalog(routes, ThinkingLevel::Medium)
    .with_route_slots(active.clone(), live_route)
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
    let handle = Arc::new(AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    ));
    let mut events = handle.subscribe().unwrap();
    handle.config_snapshot().await.unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    Harness {
        handle,
        chat,
        _dir: dir,
        _events: events,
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
    timeout(Duration::from_secs(5), rx).await.unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_route_receipt_commits_without_a_summary_request() {
    let old_server = MockServer::builder().start().await;
    let target_server = MockServer::builder().start().await;
    let old_route = make_route(
        "old",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "old-model",
            &format!("{}/v1", old_server.uri()),
            200_000,
            16_384,
            true,
        ),
    );
    let target_route = make_route(
        "target",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "target-32k",
            &format!("{}/v1", target_server.uri()),
            64_000,
            4_800,
            true,
        ),
    );
    let h = spawn_harness(vec![old_route.clone(), target_route.clone()], old_route).await;

    let before = h.chat.items().await.unwrap();
    h.handle
        .set_route("target".into(), "target-32k".into())
        .await
        .unwrap();
    assert!(old_server.received_requests().await.unwrap().is_empty());
    assert!(target_server.received_requests().await.unwrap().is_empty());
    let after = h.chat.items().await.unwrap();
    assert_eq!(&after[..before.len()], &before[..]);
    assert_eq!(after.len(), before.len() + 1);
    push_turns(&h.chat, 10, 6_000).await;

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_mock = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_request: &Request| {
            if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse(&summary_body()))
            } else {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(chat_sse("target-ok"))
            }
        })
        .mount(&target_server)
        .await;

    let (compact_tx, compact_rx) = oneshot::channel();
    h.handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    assert!(timeout(Duration::from_secs(5), compact_rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap());
    let outcome = submit_prompt(&h.handle, "follow-up", "continue after direct switch").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "target-ok".into()
        }
    );
    assert_eq!(old_server.received_requests().await.unwrap().len(), 0);
    let posts = target_server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.method == "POST")
        .collect::<Vec<_>>();
    assert_eq!(
        posts.len(),
        2,
        "ordinary compaction and the real turn both use the target"
    );
    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_route_receipt_keeps_provider_disabled_and_unknown_model_errors() {
    let server = MockServer::builder().start().await;
    let route = make_route(
        "enabled",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "model-a",
            &format!("{}/v1", server.uri()),
            64_000,
            2_048,
            true,
        ),
    );
    let h = spawn_harness(vec![route.clone()], route).await;
    assert_eq!(
        h.handle
            .set_route("missing".into(), "model".into())
            .await
            .unwrap_err(),
        "unknown model"
    );
    h.handle
        .set_route("disabled".into(), "model".into())
        .await
        .unwrap_err();
    assert!(server.received_requests().await.unwrap().is_empty());
    h.handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_provider_real_requests_keep_text_and_drop_old_raw_items() {
    let responses_server = MockServer::builder().start().await;
    let messages_server = MockServer::builder().start().await;
    let chat_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_string(responses_sse("responses-ok")))
        .mount(&responses_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(messages_sse("messages-ok")))
        .mount(&messages_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(chat_sse("chat-ok")))
        .mount(&chat_server)
        .await;

    let responses_route = make_route(
        "responses",
        make_endpoint(
            ApiBackend::Responses,
            "resp-model",
            &format!("{}/v1", responses_server.uri()),
            64_000,
            2_048,
            true,
        ),
    );
    let messages_route = make_route(
        "messages",
        make_endpoint(
            ApiBackend::Messages,
            "msg-model",
            &format!("{}/v1", messages_server.uri()),
            64_000,
            2_048,
            true,
        ),
    );
    let chat_route = make_route(
        "chat",
        make_endpoint(
            ApiBackend::ChatCompletions,
            "chat-model",
            &format!("{}/v1", chat_server.uri()),
            64_000,
            2_048,
            true,
        ),
    );
    let h = spawn_harness(
        vec![
            responses_route.clone(),
            messages_route.clone(),
            chat_route.clone(),
        ],
        responses_route,
    )
    .await;
    h.chat
        .push_indexed_user_message("retained body".into(), 1)
        .await
        .unwrap();
    h.chat
        .push_item(ConversationItem::Reasoning(ReasoningItem {
            scope: ProviderScope::new(ApiBackend::Responses, "responses", "resp-model"),
            text: Some("OLD_REASONING_SECRET".into()),
            encrypted: Some("OLD_ENCRYPTED_SECRET".into()),
            id: Some("reasoning-1".into()),
            raw: None,
            duration_ms: None,
        }))
        .await
        .unwrap();
    h.chat
        .push_item(ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: ProviderScope::new(ApiBackend::Responses, "responses", "resp-model"),
            id: "backend-1".into(),
            name: "web_search".into(),
            raw: ProviderRawItem::new(r#"{"payload":"OLD_BACKEND_RAW"}"#.into()).unwrap(),
            summary: Some("retained backend summary".into()),
        }))
        .await
        .unwrap();
    assert_eq!(
        submit_prompt(&h.handle, "responses-turn", "first").await,
        TurnOutcome::Completed {
            final_text: "responses-ok".into()
        }
    );
    let original =
        String::from_utf8_lossy(&responses_server.received_requests().await.unwrap()[0].body)
            .into_owned();
    for sentinel in [
        "OLD_REASONING_SECRET",
        "OLD_ENCRYPTED_SECRET",
        "OLD_BACKEND_RAW",
    ] {
        assert!(
            original.contains(sentinel),
            "original Responses request must contain {sentinel}"
        );
    }

    h.handle
        .set_route("messages".into(), "msg-model".into())
        .await
        .unwrap();
    assert_eq!(
        submit_prompt(&h.handle, "messages-turn", "messages next").await,
        TurnOutcome::Completed {
            final_text: "messages-ok".into()
        }
    );
    let messages_posts = messages_server.received_requests().await.unwrap();
    assert_eq!(messages_posts.len(), 1);
    let messages_body = String::from_utf8_lossy(&messages_posts[0].body);
    assert!(messages_body.contains("retained body"));
    for sentinel in [
        "OLD_REASONING_SECRET",
        "OLD_ENCRYPTED_SECRET",
        "OLD_BACKEND_RAW",
    ] {
        assert!(
            !messages_body.contains(sentinel),
            "Messages request must drop {sentinel}"
        );
    }

    h.handle
        .set_route("chat".into(), "chat-model".into())
        .await
        .unwrap();
    assert_eq!(
        submit_prompt(&h.handle, "chat-turn", "chat next").await,
        TurnOutcome::Completed {
            final_text: "chat-ok".into()
        }
    );
    let chat_posts = chat_server.received_requests().await.unwrap();
    assert_eq!(chat_posts.len(), 1);
    let chat_body = String::from_utf8_lossy(&chat_posts[0].body);
    assert!(chat_body.contains("retained body"));
    for sentinel in [
        "OLD_REASONING_SECRET",
        "OLD_ENCRYPTED_SECRET",
        "OLD_BACKEND_RAW",
    ] {
        assert!(
            !chat_body.contains(sentinel),
            "Chat Completions request must drop {sentinel}"
        );
    }
    h.handle.shutdown().await.unwrap();
}
