use crate::common;
use acp::ProtocolFlavor;
use common::runtime::AcpTestRig;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_native_binding_fails_before_v1_replay() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let call = protocol::ToolCall {
                id: "provider-a".into(),
                name: "unknown_tool".into(),
                arguments: "{}".into(),
            };
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("", vec![call]),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("done", vec![]),
                }]),
            ])
            .0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let result = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "batch"}]}),
        )
        .await;
    assert!(result.get("result").is_some());
    let handle = handles.lock().unwrap()[0].clone();
    let result = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(result.get("result").is_some());
    let path = chat::projection_path(&handle.session_path());
    let rows = std::fs::read_to_string(&path).unwrap();
    let mut injected = false;
    let mutated: Vec<_> = rows
        .lines()
        .map(|line| {
            let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
            if !injected
                && row["payload"]["acpPublic"] == 1
                && row["payload"]["update"]["sessionUpdate"] == "tool_call"
            {
                row["payload"]["nativeProjection"] = serde_json::Value::Null;
                injected = true;
            }
            serde_json::to_string(&row).unwrap()
        })
        .collect();
    assert!(injected);
    std::fs::write(&path, mutated.join("\n") + "\n").unwrap();
    let before = rig.trace().frames.len();
    let result = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(result.get("error").is_some());
    assert!(rig.trace().frames[before..]
        .iter()
        .all(|frame| frame["method"] != "session/update"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_history_crosses_both_protocols_with_typed_tools_plans_and_shared_message_identity()
{
    for (source, target) in [
        (ProtocolFlavor::V1, ProtocolFlavor::V2),
        (ProtocolFlavor::V2, ProtocolFlavor::V1),
    ] {
        let home = tempfile::tempdir().unwrap();
        let storage = acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let factory=std::sync::Arc::new(acp::ShellSessionFactory::new(storage.clone()).with_sampler_factory(||{
            let mut response=protocol::ConversationResponse::assistant("firstsecond",vec![]);response.stop_reason=Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::ReasoningDelta{request_id:String::new(),text:"cross-thought".into()},sampler::SamplingEvent::Completed{request_id:String::new(),response:protocol::ConversationResponse::assistant("",vec![protocol::ToolCall{id:"repeated-provider-call".into(),name:"todo_write".into(),arguments:r#"{"todos":[{"id":"1","content":"Cross plan","status":"pending"}]}"#.into()}])}]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::TextDelta{request_id:String::new(),text:"first".into()},sampler::SamplingEvent::TextDelta{request_id:String::new(),text:"second".into()},sampler::SamplingEvent::Completed{request_id:String::new(),response}])
            ]).0
        }));
        let mut origin =
            AcpTestRig::start_with_factory(source, acp::ServerLimits::default(), factory, home)
                .await;
        origin.initialize().await;
        let id = origin.open_session().await;
        let cwd = origin.cwd().to_path_buf();
        let result = origin
            .call(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"cross-version"}]}),
            )
            .await;
        assert!(result.get("result").is_some(), "{result}");
        while origin.gateway().lifecycle().session(&id).unwrap().is_busy() {
            tokio::task::yield_now().await;
        }
        let closed = origin.call("session/close", json!({"sessionId":id})).await;
        assert!(closed.get("result").is_some(), "{closed}");
        let mut restored = AcpTestRig::start_with_factory(
            target,
            acp::ServerLimits::default(),
            std::sync::Arc::new(acp::ShellSessionFactory::new(storage)),
            tempfile::tempdir().unwrap(),
        )
        .await;
        restored.initialize().await;
        let result = restored
            .call(
                if target == ProtocolFlavor::V1 {
                    "session/load"
                } else {
                    "session/resume"
                },
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
            )
            .await;
        assert!(result.get("result").is_some(), "{result}");
        let updates: Vec<_> = restored
            .trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "session/update")
            .map(|frame| frame["params"]["update"].clone())
            .collect();
        for update in &updates {
            if target == ProtocolFlavor::V2 {
                serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(
                    update.clone(),
                )
                .unwrap();
            } else {
                serde_json::from_value::<agent_client_protocol::schema::v1::SessionUpdate>(
                    update.clone(),
                )
                .unwrap();
            }
        }
        assert!(
            updates
                .iter()
                .any(|u| u.to_string().contains("cross-thought")),
            "{updates:?}"
        );
        assert!(
            updates.iter().any(|u| u.to_string().contains("Cross plan")),
            "{updates:?}"
        );
        let tools: Vec<_> = updates
            .iter()
            .filter(|u| u.get("toolCallId").is_some())
            .collect();
        assert!(!tools.is_empty(), "{updates:?}");
        assert_eq!(
            tools[0]["sessionUpdate"],
            if target == ProtocolFlavor::V2 {
                "tool_call_update"
            } else {
                "tool_call"
            }
        );
        if target == ProtocolFlavor::V2 {
            assert!(matches!(
                serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(
                    tools[0].clone()
                )
                .unwrap(),
                agent_client_protocol::schema::v2::SessionUpdate::ToolCallUpdate(_)
            ));
            let plan = updates
                .iter()
                .find(|u| u["sessionUpdate"] == "plan_update")
                .unwrap();
            assert!(matches!(
                serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(
                    plan.clone()
                )
                .unwrap(),
                agent_client_protocol::schema::v2::SessionUpdate::PlanUpdate(_)
            ));
        } else {
            assert!(matches!(
                serde_json::from_value::<agent_client_protocol::schema::v1::SessionUpdate>(
                    tools[0].clone()
                )
                .unwrap(),
                agent_client_protocol::schema::v1::SessionUpdate::ToolCall(_)
            ));
            let plan = updates
                .iter()
                .find(|u| u["sessionUpdate"] == "plan")
                .unwrap();
            assert!(matches!(
                serde_json::from_value::<agent_client_protocol::schema::v1::SessionUpdate>(
                    plan.clone()
                )
                .unwrap(),
                agent_client_protocol::schema::v1::SessionUpdate::Plan(_)
            ));
        }
        if target == ProtocolFlavor::V2 {
            let messages: Vec<_> = updates
                .iter()
                .filter(|u| {
                    matches!(
                        u["sessionUpdate"].as_str(),
                        Some("agent_message" | "agent_message_chunk")
                    )
                })
                .collect();
            assert!(!messages.is_empty(), "{updates:?}");
            let identity = &messages[0]["messageId"];
            assert!(identity
                .as_str()
                .is_some_and(|s| s.starts_with("assistant:")));
            assert!(
                messages.iter().all(|u| &u["messageId"] == identity),
                "{messages:?}"
            );
            assert!(updates.iter().any(|u| u["sessionUpdate"] == "plan_update"
                && u["plan"]["planId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())));
        }
    }
}

async fn start(flavor: ProtocolFlavor) -> AcpTestRig {
    let home = tempfile::tempdir().unwrap();
    let route = shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "tandrio".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "tandrio".into(),
            context_window: 64000,
            max_completion_tokens: 4096,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: Default::default(),
    };
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_route(route)
        .with_sampler_factory(|| {
            let mut response = protocol::ConversationResponse::assistant("", vec![]);
            response.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "assistant-public".into(),
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response,
                },
            ])])
            .0
        }),
    );
    AcpTestRig::start_with_factory(flavor, acp::ServerLimits::default(), factory, home).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn load_replays_raw_blocks_before_response_and_resume_does_not_replay() {
    let mut rig = start(ProtocolFlavor::V1).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let blocks = json!([{"type":"text","text":"history-public-message"},{"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="},{"type":"resource","resource":{"uri":"test://embedded","mimeType":"text/plain","text":"embedded-public"}},{"type":"resource_link","uri":"test://link","name":"public-link"},{"type":"_future_block","opaque":"preserve-me"}]);
    let prompt = rig
        .call("session/prompt", json!({"sessionId":id,"prompt":blocks}))
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");
    let before = rig.trace().frames.len();
    let cwd = rig.cwd().to_path_buf();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded["result"]["configOptions"].is_array(), "{loaded}");
    let frames = &rig.trace().frames[before..];
    let response = frames.iter().position(|f| f["id"] == loaded["id"]).unwrap();
    let message = frames
        .iter()
        .position(|f| f["params"]["update"]["content"]["text"] == "history-public-message")
        .unwrap();
    let future = frames
        .iter()
        .position(|f| f["params"]["update"]["content"]["opaque"] == "preserve-me")
        .unwrap();
    assert!(message < future && future < response, "{frames:?}");
    let replayed: Vec<_> = frames
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .map(|frame| frame["params"]["update"]["content"].clone())
        .collect();
    assert_eq!(
        replayed,
        blocks.as_array().unwrap().clone(),
        "all original blocks must replay in source order"
    );
    let before = rig.trace().frames.len();
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let unexpected: Vec<_> = rig.trace().frames[before..]
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| {
            frame["params"]["update"]["sessionUpdate"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .filter(|kind| {
            !matches!(
                kind.as_str(),
                "session_info_update"
                    | "usage_update"
                    | "available_commands_update"
                    | "config_option_update"
                    | "current_mode_update"
            )
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "resume must not replay history: {unexpected:?}"
    );
    let next = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"after-resume"}]}),
        )
        .await;
    assert!(
        next.get("result").is_some(),
        "resumed prompt must use a fresh persistent ID: {next}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_replay_start_is_ordered_and_retains_user_message_id() {
    let mut rig = start(ProtocolFlavor::V2).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"v2-history"}]}),
        )
        .await;
    let message_id = prompt["result"]["messageId"].clone();
    assert!(message_id.is_string(), "{prompt}");
    rig.collect().await;
    // Observe the actual foreground release after the written idle update.
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while cell.is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(cell);
    let before = rig.trace().frames.len();
    let cwd = rig.cwd().to_path_buf();
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let frames = &rig.trace().frames[before..];
    let replay = frames
        .iter()
        .position(|f| f["params"]["update"]["messageId"] == message_id)
        .unwrap();
    let response = frames
        .iter()
        .position(|f| f["id"] == resumed["id"])
        .unwrap();
    assert!(replay < response);
    let invalid = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"_unsupported"}}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], -32602);
    let next = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"next-v2"}]}),
        )
        .await;
    assert!(next["result"]["messageId"].is_string(), "{next}");
    assert_ne!(
        next["result"]["messageId"], message_id,
        "resumed prompts cannot reuse the old stable identity"
    );
    rig.close_session(&id).await;
}

#[tokio::test]
async fn replay_retains_thought_tool_plan_without_sampling_or_permission() {
    let home = tempfile::tempdir().unwrap();
    let probes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<sampler::ScriptedProbe>::new()));
    let captured = probes.clone();
    let factory=std::sync::Arc::new(acp::ShellSessionFactory::new(acp::SessionStorageLayout{root:home.path().to_path_buf()}).with_sampler_factory(move ||{
        let mut final_response=protocol::ConversationResponse::assistant("done",vec![]);final_response.stop_reason=Some(protocol::StopReason::Stop);
        let (handle,probe)=sampler::scripted_handle(vec![
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::ReasoningDelta{request_id:String::new(),text:"public-thought".into()},sampler::SamplingEvent::Completed{request_id:String::new(),response:protocol::ConversationResponse::assistant("",vec![protocol::ToolCall{id:"todo-public".into(),name:"todo_write".into(),arguments:r#"{"todos":[{"id":"1","content":"Public plan","status":"pending"}]}"#.into()}])}]),
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::TextDelta{request_id:String::new(),text:"done".into()},sampler::SamplingEvent::Completed{request_id:String::new(),response:final_response}]),
        ]);captured.lock().unwrap().push(probe);handle
    }));
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"inspect"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");
    let relevant = |frames: &[serde_json::Value]| -> Vec<serde_json::Value> {
        frames
            .iter()
            .filter_map(|frame| {
                let update = &frame["params"]["update"];
                matches!(
                    update["sessionUpdate"].as_str(),
                    Some("agent_thought_chunk" | "tool_call" | "tool_call_update" | "plan")
                )
                .then(|| update.clone())
            })
            .collect()
    };
    let original = relevant(&rig.trace().frames);
    assert!(original
        .iter()
        .any(|u| u["sessionUpdate"] == "agent_thought_chunk"));
    assert!(original.iter().any(|u| u["sessionUpdate"] == "plan"));
    let before = rig.trace().frames.len();
    let cwd = rig.cwd().to_path_buf();
    let load_id = rig
        .begin_call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    let loaded = rig.wait_id(&load_id).await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    assert_eq!(relevant(&rig.trace().frames[before..]), original);
    assert!(!rig.trace().frames[before..]
        .iter()
        .any(|frame| frame["method"] == "session/request_permission"));
    assert_eq!(
        probes.lock().unwrap()[1]
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "replay must never resample or execute tools"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_writer_barrier_excludes_prompt_and_second_restore() {
    let mut rig = start(ProtocolFlavor::V1).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"ordered-history"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some());
    let cwd = rig.cwd().to_path_buf();
    rig.gate().pause();
    let load = rig
        .begin_call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.outbox_queued_bytes() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let concurrent = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"must-not-enter-replay"}]}),
        )
        .await;
    let second = rig
        .begin_call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    let _ = rig.response_ticket(&concurrent).await;
    let _ = rig.response_ticket(&second).await;
    rig.gate().resume();
    assert!(rig.wait_id(&concurrent).await.get("error").is_some());
    assert!(rig.wait_id(&second).await.get("error").is_some());
    assert!(rig.wait_id(&load).await.get("result").is_some());
    assert!(!rig.trace().contains_text("must-not-enter-replay"));
}

struct LegacyFactory {
    shell: acp::ShellSessionFactory,
    handles: std::sync::Arc<std::sync::Mutex<Vec<std::sync::Arc<shell::SessionHandle>>>>,
}

#[tokio::test]
async fn partial_public_journal_does_not_hide_native_committed_same_turn_suffix() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "native-committed-answer".into(),
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "native-committed-answer",
                        vec![],
                    ),
                },
            ])])
            .0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let response = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"crash-prefix"}]}),
        )
        .await;
    assert!(response.get("result").is_some());
    let handle = handles.lock().unwrap()[0].clone();
    handle
        .push_item(protocol::ConversationItem::tool_result(
            "committed-tool",
            "native-committed-tool-result",
        ))
        .await
        .unwrap();
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some());
    let path = chat::projection_path(&handle.session_path());
    let lines = std::fs::read_to_string(&path).unwrap();
    let prefix = lines
        .lines()
        .filter(|line| !line.contains("acpTurnComplete"))
        .map(|line| {
            if line.contains("agent_message_chunk") {
                line.replace("native-committed-answer", "native-")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&path, prefix).unwrap();
    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let frames = &rig.trace().frames[before..];
    let text = frames
        .iter()
        .filter_map(|f| f["params"]["update"]["content"]["text"].as_str())
        .collect::<String>();
    assert!(text.contains("native-committed-answer"), "{frames:?}");
    assert!(
        frames
            .iter()
            .any(|f| f.to_string().contains("native-committed-tool-result")),
        "{frames:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_multi_sample_repeated_text_and_call_ids_merge_by_persistent_identity() {
    partial_multi_history(true, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_tool_terminal_precedes_retained_later_assistant() {
    partial_multi_history(false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_middle_assistant_precedes_retained_later_assistant() {
    partial_multi_history(false, true).await;
}
async fn partial_multi_history(remove_third: bool, remove_second: bool) {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let mut scripts = Vec::new();
            for index in 0..3 {
                let calls = if index < 2 {
                    vec![protocol::ToolCall {
                        id: "same-provider-call".into(),
                        name: "todo_write".into(),
                        arguments:
                            r#"{"todos":[{"id":"1","content":"same plan","status":"pending"}]}"#
                                .into(),
                    }]
                } else {
                    vec![]
                };
                let mut response = protocol::ConversationResponse::assistant("same", calls);
                if index == 2 {
                    response.stop_reason = Some(protocol::StopReason::Stop);
                }
                scripts.push(sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "same".into(),
                    },
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response,
                    },
                ]));
            }
            sampler::scripted_handle(scripts).0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"three samples"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some());
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while rig.gateway().lifecycle().session(&id).unwrap().is_busy() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let handle = handles.lock().unwrap()[0].clone();
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some());
    let path = chat::projection_path(&handle.session_path());
    let rows = std::fs::read_to_string(&path).unwrap();
    let assistant_ids = std::fs::read_to_string(handle.session_path())
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["type"] == "assistant" && row["display"]["id"].is_string())
        .map(|row| {
            row["display"]["id"]
                .as_str()
                .expect("actual committed native identity")
                .to_string()
        })
        .collect::<Vec<_>>();
    let mut tool_ids = Vec::new();
    let mut output = Vec::new();
    let parsed = rows
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    for row in &parsed {
        let payload = &row["payload"];
        if payload["nativeProjection"]["kind"] == "tool" {
            tool_ids.push(
                payload["nativeProjection"]["displayId"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
    }
    let mut altered = 0;
    let mut removed = 0;
    let mut removed_tool = 0;
    let mut second_tool_seen = false;
    for mut row in parsed {
        let payload = &row["payload"];
        if payload["acpTurnComplete"] == 1 {
            continue;
        }
        if payload["update"]["sessionUpdate"] == "agent_message" {
            let message = payload["update"]["messageId"].as_str().unwrap();
            if remove_third && assistant_ids.get(2).is_some_and(|id| id == message) {
                removed += 1;
                continue;
            }
            if assistant_ids.get(1).is_some_and(|id| id == message) {
                altered += 1;
                if remove_second {
                    continue;
                }
                row["payload"]["update"]["content"][0]["text"] = json!("sa");
            }
        }
        if row["payload"]["update"]["status"] == "completed"
            && tool_ids
                .get(1)
                .is_some_and(|id| row["payload"]["update"]["toolCallId"] == *id)
        {
            removed_tool += 1;
            continue;
        }
        if !remove_third
            && tool_ids
                .get(1)
                .is_some_and(|id| row["payload"]["update"]["toolCallId"] == *id)
        {
            if second_tool_seen {
                continue;
            }
            second_tool_seen = true;
        }
        output.push(serde_json::to_string(&row).unwrap());
    }
    assert_eq!(assistant_ids.len(), 3);
    assert_eq!(tool_ids.len(), 2);
    assert_eq!(
        (altered, removed, removed_tool),
        (1, usize::from(remove_third), 1),
        "fixture must modify the intended public records"
    );
    assert_ne!(tool_ids[0], tool_ids[1]);
    std::fs::write(&path, output.join("\n") + "\n").unwrap();
    let before = rig.trace().frames.len();
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let mut messages = std::collections::HashMap::<String, String>::new();
    let mut complete_tools = std::collections::HashSet::new();
    let replayed = &rig.trace().frames[before..];
    let repaired_second = replayed
        .iter()
        .position(|frame| {
            frame["params"]["update"]["messageId"] == assistant_ids[1]
                && frame["params"]["update"]["sessionUpdate"]
                    == if remove_second {
                        "agent_message"
                    } else {
                        "agent_message_chunk"
                    }
        })
        .unwrap();
    let second_tool = replayed
        .iter()
        .position(|frame| frame["params"]["update"]["toolCallId"] == tool_ids[1])
        .unwrap();
    assert!(
        repaired_second < second_tool,
        "native missing suffix must stay before its following tool activity"
    );
    if !remove_third {
        let third = replayed
            .iter()
            .position(|frame| frame["params"]["update"]["messageId"] == assistant_ids[2])
            .unwrap();
        let second_done = replayed
            .iter()
            .position(|frame| {
                frame["params"]["update"]["toolCallId"] == tool_ids[1]
                    && frame["params"]["update"]["status"] == "completed"
            })
            .unwrap();
        assert!(
            second_done < third,
            "missing native tool terminal must precede retained later assistant"
        );
        assert!(
            repaired_second < third,
            "missing middle assistant must precede retained later assistant"
        );
    }
    for frame in &rig.trace().frames[before..] {
        let update = &frame["params"]["update"];
        if let Some(id) = update["messageId"].as_str() {
            if assistant_ids.iter().any(|expected| expected == id) {
                if update["sessionUpdate"] == "agent_message" {
                    messages.insert(
                        id.into(),
                        update["content"][0]["text"].as_str().unwrap().to_string(),
                    );
                } else if update["sessionUpdate"] == "agent_message_chunk" {
                    messages
                        .entry(id.into())
                        .or_default()
                        .push_str(update["content"]["text"].as_str().unwrap());
                }
            }
        }
        if update["status"] == "completed" {
            complete_tools.insert(update["toolCallId"].as_str().unwrap().to_string());
        }
    }
    for id in assistant_ids {
        assert_eq!(
            messages.get(&id).map(String::as_str),
            Some("same"),
            "{messages:?}"
        );
    }
    for id in tool_ids {
        assert!(
            complete_tools.contains(&id),
            "missing completed native result for {id}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_final_body_keeps_public_thought_and_plan_predecessors_in_order() {
    for (multiple, backlog) in [(false, false), (true, false), (true, true)] {
        let home = tempfile::tempdir().unwrap();
        let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let second_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let second_release = std::sync::Arc::new(tokio::sync::Notify::new());
        let factory_started = second_started.clone();
        let factory_release = second_release.clone();
        let factory = std::sync::Arc::new(LegacyFactory {
            shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout { root: home.path().into() })
                .with_sampler_factory(move || {
                    let mut scripts = Vec::new();
                    for index in 0..if multiple { 2 } else { 1 } {
                        let calls = if multiple && index == 0 {
                            vec![protocol::ToolCall {
                                id: "same-call".into(), name: "todo_write".into(),
                                arguments: r#"{"todos":[{"id":"1","content":"public predecessor plan","status":"pending"}]}"#.into(),
                            }]
                        } else { vec![] };
                        let mut response = protocol::ConversationResponse::assistant("same", calls);
                        if !multiple || index == 1 { response.stop_reason = Some(protocol::StopReason::Stop); }
                        let scripted = sampler::ScriptedResponse::Events(vec![
                            sampler::SamplingEvent::ReasoningDelta { request_id: String::new(), text: format!("public-thought-{index}") },
                            sampler::SamplingEvent::TextDelta { request_id: String::new(), text: "same".into() },
                            sampler::SamplingEvent::Completed { request_id: String::new(), response },
                        ]);
                        scripts.push(if backlog && index == 1 {
                            sampler::ScriptedResponse::AtRequestStart {
                                started: factory_started.clone(), release: factory_release.clone(),
                                response: Box::new(scripted),
                            }
                        } else { scripted });
                    }
                    sampler::scripted_handle(scripts).0
                }),
            handles: handles.clone(),
        });
        let mut rig = AcpTestRig::start_with_factory(
            ProtocolFlavor::V1,
            acp::ServerLimits::default(),
            factory,
            home,
        )
        .await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let cwd = rig.cwd().to_path_buf();
        if backlog {
            let source_handle = handles.lock().unwrap()[0].clone();
            let store = chat::ClientContentStore::open(&source_handle.session_path()).unwrap();
            let staged=store.stage(vec![json!({"type":"text","text":"persist real public thought before missing final body"})]).await.unwrap();
            let prepared = store.publish_ready(staged).await.unwrap();
            let meta = protocol::ClientMessageMeta {
                message_id: "backlogged-native-turn".into(),
                content_ref: prepared.content_ref().clone(),
                history_epoch: 0,
            };
            let submission = shell::ClientSubmission::new(prepared, meta);
            rig.gate().pause();
            let (reply, mut receipt) = tokio::sync::oneshot::channel();
            handles.lock().unwrap()[0].send(shell::SessionCommand::Prompt {
                prompt_id: "backlogged-native-turn".into(),
                text: "persist real public thought before missing final body".into(),
                image_spans: vec![],
                route: shell::session::FollowUpRoute::Queue,
                respond_to: reply,
                accepted_to: None,
                client_submission: Some(submission),
            });
            // The first tool's output prefix must not be bypassed while its
            // physical writer is paused.
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while rig.queued_bytes() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("first output did not reach the paused writer");
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), &mut receipt)
                    .await
                    .is_err(),
                "native turn must wait for the first tool's physical prefix"
            );
            assert!(handles.lock().unwrap()[0].pending_event_content_bytes() > 0);
            rig.gate().resume();
            // Once the first physical barrier settles, pause before the second
            // sampler emits. Its actual completed events then accumulate behind
            // the writer and still exercise delayed history projection.
            tokio::time::timeout(std::time::Duration::from_secs(3), second_started.notified())
                .await
                .expect("second sample was not reached after the first prefix was written");
            rig.gate().pause();
            second_release.notify_one();
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), &mut receipt)
                .await
                .expect("second sample did not complete")
                .unwrap();
            assert!(matches!(outcome, shell::TurnOutcome::Completed { .. }));
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while rig.queued_bytes() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("second sample did not reach the paused writer");
            assert!(
                handles.lock().unwrap()[0].pending_event_content_bytes() > 0,
                "completed second sample must remain retained behind the paused writer"
            );
            rig.gate().resume();
            for _ in 0..2 {
                rig.wait_update("agent_message_chunk").await;
            }
        } else {
            let result=rig.call("session/prompt",json!({"sessionId":id,"prompt":[{"type":"text","text":"persist real public thought before missing final body"}]})).await;
            assert!(result.get("result").is_some(), "{result}");
        }
        let closed = rig.call("session/close", json!({"sessionId":id})).await;
        assert!(closed.get("result").is_some(), "{closed}");
        let path = chat::projection_path(&handles.lock().unwrap()[0].session_path());
        let mut removed = 0;
        let original_rows = std::fs::read_to_string(&path).unwrap();
        let kept = original_rows
            .lines()
            .filter_map(|line| {
                let row: serde_json::Value = serde_json::from_str(line).unwrap();
                if row["payload"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                    removed += 1;
                    None
                } else if row["payload"]["acpTurnComplete"] == 1 {
                    None
                } else {
                    Some(line.to_string())
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(removed, if multiple { 2 } else { 1 });
        std::fs::write(&path, kept.join("\n") + "\n").unwrap();
        let persisted = kept
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let thoughts = persisted
            .iter()
            .filter(|row| row["payload"]["update"]["sessionUpdate"] == "agent_thought_chunk")
            .collect::<Vec<_>>();
        assert_eq!(thoughts.len(), if multiple { 2 } else { 1 });
        for (ordinal, row) in thoughts.iter().enumerate() {
            assert_eq!(
                row["payload"]["beforeAssistantOrdinal"], ordinal as u64,
                "producer boundary must survive consumer backlog"
            );
        }
        let mut previous = None;
        for _ in 0..2 {
            let before = rig.trace().frames.len();
            let loaded = rig
                .call(
                    "session/load",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(loaded.get("result").is_some(), "{loaded}");
            let updates = rig.trace().frames[before..]
                .iter()
                .filter(|f| f["method"] == "session/update")
                .map(|f| f["params"]["update"].clone())
                .collect::<Vec<_>>();
            for update in &updates {
                let known: agent_client_protocol::schema::v1::SessionUpdate =
                    serde_json::from_value(update.clone()).unwrap();
                if update["sessionUpdate"] == "agent_thought_chunk" {
                    assert!(matches!(
                        known,
                        agent_client_protocol::schema::v1::SessionUpdate::AgentThoughtChunk(_)
                    ));
                }
            }
            let answers = updates
                .iter()
                .enumerate()
                .filter(|(_, u)| {
                    u["sessionUpdate"] == "agent_message_chunk" && u["content"]["text"] == "same"
                })
                .map(|(i, _)| i)
                .collect::<Vec<_>>();
            assert_eq!(answers.len(), if multiple { 2 } else { 1 });
            let thought0 = updates
                .iter()
                .position(|u| {
                    u["sessionUpdate"] == "agent_thought_chunk"
                        && u["content"]["text"] == "public-thought-0"
                })
                .unwrap();
            assert!(
                thought0 < answers[0],
                "public thought must precede its native body: {updates:?}"
            );
            if multiple {
                let thought1 = updates
                    .iter()
                    .position(|u| {
                        u["sessionUpdate"] == "agent_thought_chunk"
                            && u["content"]["text"] == "public-thought-1"
                    })
                    .unwrap();
                let plan = updates
                    .iter()
                    .position(|u| u["sessionUpdate"] == "plan")
                    .unwrap();
                assert!(answers[0]<thought1&&thought1<answers[1],"future sampling thought must stay between its actual native bodies: {updates:?}");
                assert!(answers[0]<plan&&plan<answers[1],"plan source occurs after first native tool call and before final body: {updates:?}");
            }
            if let Some(previous) = previous {
                assert_eq!(
                    updates, previous,
                    "repeated load must preserve public order and IDs"
                );
            }
            previous = Some(updates);
            let closed = rig.call("session/close", json!({"sessionId":id})).await;
            assert!(closed.get("result").is_some(), "{closed}");
        }
        if !multiple {
            let native = std::fs::read_to_string(handles.lock().unwrap()[0].session_path())
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|row| row["type"] == "assistant" && row["display"]["source"].is_object())
                .unwrap();
            let source: protocol::DisplaySource =
                serde_json::from_value(native["display"]["source"].clone()).unwrap();
            chat::ProjectionJournal::open(&handles.lock().unwrap()[0].session_path()).unwrap().append_public(protocol::DisplayKind::Plan,source,json!({"acpPublic":1,"flavor":1,"displayId":null,"beforeAssistantOrdinal":1,"update":{"sessionUpdate":"plan","entries":[{"content":"public background plan after final native","priority":"medium","status":"pending"}]}})).unwrap();
            let before = rig.trace().frames.len();
            let loaded = rig
                .call(
                    "session/load",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(loaded.get("result").is_some(),"producer boundary after last native is a proven successor, not ambiguous: {loaded}");
            let frames = &rig.trace().frames[before..];
            let answer = frames
                .iter()
                .position(|frame| frame["params"]["update"]["content"]["text"] == "same")
                .unwrap();
            let later = frames
                .iter()
                .position(|frame| {
                    frame
                        .to_string()
                        .contains("public background plan after final native")
                })
                .unwrap();
            assert!(answer < later);
            let closed = rig.call("session/close", json!({"sessionId":id})).await;
            assert!(closed.get("result").is_some());
            let ambiguous = std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .map(|line| {
                    let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                    if let Some(payload) = row
                        .get_mut("payload")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        payload.remove("beforeAssistantOrdinal");
                    }
                    serde_json::to_string(&row).unwrap()
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            std::fs::write(&path, &ambiguous).unwrap();
            let native_path = handles.lock().unwrap()[0].session_path();
            let native_before = std::fs::read(&native_path).unwrap();
            let before = rig.trace().frames.len();
            let rejected = rig
                .call(
                    "session/load",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(
                rejected.get("error").is_some() && rejected.to_string().contains("ambiguous"),
                "{rejected}"
            );
            assert!(
                !rig.trace().frames[before..]
                    .iter()
                    .any(|frame| frame["method"] == "session/update"),
                "ambiguous history must reject before any replay emission"
            );
            assert_eq!(std::fs::read(&native_path).unwrap(), native_before);
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                ambiguous,
                "unknown raw public rows must remain available"
            );
            let before = rig.trace().frames.len();
            let resumed = rig
                .call(
                    "session/resume",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(
                resumed.get("result").is_some(),
                "non-replay v1 resume remains available: {resumed}"
            );
            let unexpected: Vec<_> = rig.trace().frames[before..]
                .iter()
                .filter(|frame| frame["method"] == "session/update")
                .map(|frame| {
                    frame["params"]["update"]["sessionUpdate"]
                        .as_str()
                        .unwrap_or("")
                        .to_string()
                })
                .filter(|kind| {
                    !matches!(
                        kind.as_str(),
                        "session_info_update"
                            | "usage_update"
                            | "available_commands_update"
                            | "config_option_update"
                            | "current_mode_update"
                    )
                })
                .collect();
            assert!(
                unexpected.is_empty(),
                "resume must not replay history: {unexpected:?}"
            );
            let closed = rig.call("session/close", json!({"sessionId":id})).await;
            assert!(closed.get("result").is_some());
            // A complete old public history already proves the thought/body order.
            let complete_old = original_rows
                .lines()
                .map(|line| {
                    let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                    if let Some(payload) = row
                        .get_mut("payload")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        payload.remove("beforeAssistantOrdinal");
                    }
                    serde_json::to_string(&row).unwrap()
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            std::fs::write(&path, complete_old).unwrap();
            let loaded = rig
                .call(
                    "session/load",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await;
            assert!(
                loaded.get("result").is_some(),
                "complete old public history must still load: {loaded}"
            );
            let closed = rig.call("session/close", json!({"sessionId":id})).await;
            assert!(closed.get("result").is_some());
        }
    }
}

#[tokio::test]
async fn partial_body_keeps_public_thought_between_prefix_and_native_suffix() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let mut response = protocol::ConversationResponse::assistant("presuffix", vec![]);
            response.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::ReasoningDelta {
                    request_id: String::new(),
                    text: "leading".into(),
                },
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "pre".into(),
                },
                sampler::SamplingEvent::ReasoningDelta {
                    request_id: String::new(),
                    text: "middle".into(),
                },
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "suffix".into(),
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response,
                },
            ])])
            .0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let result = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"interleaved public source"}]}),
        )
        .await;
    assert!(result.get("result").is_some());
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some());
    let path = chat::projection_path(&handles.lock().unwrap()[0].session_path());
    let mut removed = 0;
    let kept = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            if row["payload"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && row["payload"]["update"]["content"]["text"] == "suffix"
            {
                removed += 1;
                None
            } else {
                Some(line.to_string())
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(removed, 1);
    std::fs::write(&path, kept.join("\n") + "\n").unwrap();
    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let texts = rig.trace().frames[before..]
        .iter()
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .filter(|text| ["leading", "pre", "middle", "suffix"].contains(text))
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec!["leading", "pre", "middle", "suffix"],
        "thought already after public prefix must precede repaired native suffix"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_first_replay_barrier_holds_history_budget_until_actual_write() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    for index in 0..20 {
        handle
            .push_item(protocol::ConversationItem::assistant(
                format!("persisted-{index}"),
                vec![],
            ))
            .await
            .unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.queued_bytes() != 0 || handle.pending_event_content_bytes() != 0 {
            rig.collect().await;
        }
    })
    .await
    .expect("startup events must drain before the replay");
    let baseline = rig.content_bytes();
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    rig.gate().pause();
    let replay = tokio::spawn(async move {
        acp::HistoryProjector::new(ProtocolFlavor::V1)
            .replay(&cell, acp::ReplayStart::Start)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.queued_bytes() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pinned = rig.content_bytes();
    assert!(
        pinned > baseline,
        "replay must hold credit beyond the live session baseline"
    );
    replay.abort();
    assert!(replay.await.err().unwrap().is_cancelled());
    assert!(
        rig.content_bytes() > baseline,
        "queued first batch must retain history reservation after replay future abort"
    );
    rig.gate().resume();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() >= pinned {
            rig.collect().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "replay credit retained after write: pinned={pinned}, current={}",
            rig.content_bytes()
        )
    });
    assert!(
        rig.trace()
            .frames
            .iter()
            .any(|frame| frame.to_string().contains("persisted-")),
        "the replay batch must reach the client"
    );
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("confirmed session close must release the remaining live owners");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_edit_display_replays_relative_partial_hunks_in_the_session_workspace() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        check_replayed_partial_edit(version, "edit_file", "update", "Update", "modify").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_write_create_with_hunks_replays_without_a_line_count() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        check_replayed_partial_edit(version, "write_file", "create", "Create", "add").await;
    }
}

async fn check_replayed_partial_edit(
    version: ProtocolFlavor,
    name: &str,
    kind: &str,
    label: &str,
    operation: &str,
) {
    use agent_client_protocol::schema::{v1, v2};
    let (cwd, value) = replay_edit_result(
        version,
        Some(name),
        json!({"type":"edit","data":{"path":"src/file","kind":kind,
        "hunks":[{"header":"@@ -8,1 +8,1 @@","lines":[
            {"kind":"delete","old_line":8,"text":"before"},
            {"kind":"insert","new_line":8,"text":"after"}]}],
        "additions":1,"deletions":1}}),
    )
    .await;
    if version == ProtocolFlavor::V2 {
        serde_json::from_value::<v2::ToolCallUpdate>(value.clone()).unwrap();
        assert_eq!(value["locations"][0]["path"], json!(cwd.join("src/file")));
        assert_eq!(
            value["content"][0],
            json!({"type":"diff","changes":[{"operation":operation,"path":cwd.join("src/file"),"fileType":"text"}]})
        );
        assert_eq!(
            value["content"][1]["content"]["text"],
            "@@ -8,1 +8,1 @@\n-before\n+after"
        );
        assert_eq!(value["content"][2]["content"]["text"], "updated");
        return;
    }
    let update: v1::ToolCallUpdate = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        update.fields.locations.unwrap()[0].path,
        cwd.join("src/file")
    );
    let text: Vec<_> = update
        .fields
        .content
        .unwrap()
        .into_iter()
        .map(|block| match block {
            v1::ToolCallContent::Content(content) => match content.content {
                v1::ContentBlock::Text(text) => text.text,
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        text,
        [
            format!("{label} {} (+1, -1)", cwd.join("src/file").display()),
            "@@ -8,1 +8,1 @@\n-before\n+after".into(),
            "updated".into()
        ]
    );
}

async fn replay_edit_result(
    version: ProtocolFlavor,
    name: Option<&str>,
    display: serde_json::Value,
) -> (std::path::PathBuf, serde_json::Value) {
    let mut rig = start(version).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    let handle = cell.handle();
    let cwd = handle.cwd();
    handle
        .push_item(protocol::ConversationItem::user("edit"))
        .await
        .unwrap();
    if let Some(name) = name {
        handle
            .push_item(protocol::ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "edit".into(),
                    name: name.into(),
                    arguments: "{}".into(),
                }],
            ))
            .await
            .unwrap();
    }
    let mut item = protocol::ConversationItem::tool_result("edit", "updated");
    let protocol::ConversationItem::ToolResult(result) = &mut item else {
        unreachable!()
    };
    result.display = Some(display);
    assert!(
        serde_json::from_value::<tools::ToolDisplayData>(result.display.clone().unwrap()).is_ok()
    );
    handle.push_item(item).await.unwrap();
    let before = rig.trace().frames.len();
    let loaded = match version {
        ProtocolFlavor::V1 => {
            rig.call(
                "session/load",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
            )
            .await
        }
        ProtocolFlavor::V2 => {
            rig.call(
                "session/resume",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
            )
            .await
        }
    };
    assert!(loaded.get("result").is_some(), "{loaded}");
    let trace = rig.trace();
    let value = trace.frames[before..]
        .iter()
        .map(|frame| &frame["params"]["update"])
        .find(|update| {
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
        })
        .expect("replayed edit result");
    (cwd, value.clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unrelated_edit_kinds_ignore_prior_existence_marker_in_history() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for (name, kind, label, operation) in [
            ("edit_file", "update", "Update", "modify"),
            ("write_file", "delete", "Delete", "delete"),
            ("write_file", "create", "Create", "add"),
        ] {
            let (cwd, update) = replay_edit_result(version, Some(name), json!({
                "type":"edit","data":{"path":"src/file","kind":kind,"prior_existence_unknown":true,
                    "hunks":[],"additions":0,"deletions":0}
            })).await;
            let path = cwd.join("src/file");
            assert_eq!(update["locations"][0]["path"], json!(path));
            let block = &update["content"][0];
            match version {
                ProtocolFlavor::V1 => assert_eq!(
                    block["content"]["text"],
                    format!("{label} {}", path.display())
                ),
                ProtocolFlavor::V2 => assert_eq!(
                    block,
                    &json!({"type":"diff","changes":[
                        {"operation":operation,"path":path,"fileType":"text"}
                    ]})
                ),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn protected_write_history_preserves_text_without_a_file_operation() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for name in [None, Some("write_file")] {
            let (cwd, value) = replay_edit_result(version, name, json!({
            "type":"edit","data":{"path":"src/file","kind":"update","prior_existence_unknown":true,
                "hunks":[],"additions":0,"deletions":0,"line_count":1,"preview":"replacement"}
        })).await;
            let path = cwd.join("src/file");
            assert_eq!(value["locations"][0]["path"], json!(path));
            let blocks = value["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 3);
            assert!(blocks.iter().all(|block| block["type"] == "content"));
            let summary = blocks[0]["content"]["text"].as_str().unwrap();
            assert!(summary.starts_with(&format!("Write {}", path.display())));
            assert_eq!(blocks[1]["content"]["text"], "replacement");
            assert_eq!(blocks[2]["content"]["text"], "updated");
        }
    }
}

#[tokio::test]
async fn legacy_repeated_provider_call_ids_gain_distinct_persistent_display_ids() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let handle = handles.lock().unwrap()[0].clone();
    for text in ["legacy-first", "legacy-second"] {
        handle
            .push_item(protocol::ConversationItem::user(text))
            .await
            .unwrap();
        handle
            .push_item(protocol::ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "same-provider-id".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ))
            .await
            .unwrap();
        handle
            .push_item(protocol::ConversationItem::tool_result(
                "same-provider-id",
                format!("{text}-result"),
            ))
            .await
            .unwrap();
    }
    let mut identities = Vec::new();
    for _ in 0..2 {
        let before = rig.trace().frames.len();
        let response = rig
            .call(
                "session/resume",
                json!({"sessionId":id,"cwd":cwd,"mcpServers":[],"replayFrom":{"type":"start"}}),
            )
            .await;
        assert!(response.get("result").is_some(), "{response}");
        let updates: Vec<_> = rig.trace().frames[before..]
            .iter()
            .filter(|f| f["method"] == "session/update")
            .map(|f| f["params"]["update"].clone())
            .collect();
        let tools: Vec<_> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "tool_call_update")
            .collect();
        assert_eq!(tools.len(), 4, "{updates:?}");
        assert_eq!(tools[0]["toolCallId"], tools[1]["toolCallId"]);
        assert_eq!(tools[2]["toolCallId"], tools[3]["toolCallId"]);
        assert_ne!(tools[0]["toolCallId"], tools[2]["toolCallId"]);
        assert_ne!(tools[0]["toolCallId"], "same-provider-id");
        identities.push(
            updates
                .iter()
                .filter_map(|u| u.get("toolCallId").or_else(|| u.get("messageId")))
                .cloned()
                .collect::<Vec<_>>(),
        );
        for update in updates {
            serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(update)
                .unwrap();
        }
    }
    assert_eq!(identities[0], identities[1]);
}
#[async_trait::async_trait]
impl acp::SessionFactory for LegacyFactory {
    async fn create(
        &self,
        start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        let runtime = acp::SessionFactory::create(&self.shell, start, bindings).await?;
        if self.handles.lock().unwrap().is_empty() {
            runtime
                .handle
                .push_item(protocol::ConversationItem::user("legacy-prefix"))
                .await
                .unwrap();
            runtime
                .handle
                .push_item(protocol::ConversationItem::assistant(
                    "legacy-answer",
                    vec![],
                ))
                .await
                .unwrap();
        }
        self.handles.lock().unwrap().push(runtime.handle.clone());
        Ok(runtime)
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        acp::SessionFactory::catalog(&self.shell, context).await
    }
}

#[tokio::test]
async fn mixed_legacy_and_acp_history_keeps_prefix_and_suffix_in_order() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "acp-answer".into(),
                },
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("acp-answer", vec![]),
                },
            ])])
            .0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let prompted = rig
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"acp-middle"}]}),
        )
        .await;
    assert!(prompted.get("result").is_some(), "{prompted}");
    let handle = handles.lock().unwrap()[0].clone();
    handle
        .push_item(protocol::ConversationItem::user("legacy-suffix"))
        .await
        .unwrap();
    let before = rig.trace().frames.len();
    let cwd = rig.cwd().to_path_buf();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let texts: Vec<_> = rig.trace().frames[before..]
        .iter()
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(
        texts,
        vec![
            "legacy-prefix",
            "legacy-answer",
            "acp-middle",
            "acp-answer",
            "legacy-suffix"
        ]
    );
    assert!(
        !rig.trace().frames[before..]
            .iter()
            .any(|frame| frame.to_string().contains("_acpReplayTurn")),
        "internal associations are never wire fields"
    );
}

#[tokio::test]
async fn replay_rejects_shared_content_budget_before_unbounded_snapshot_and_refunds_it() {
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(storage.clone()).with_sampler_factory(|| {
            let scripts = (0..4)
                .map(|_| {
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("done", vec![]),
                    }])
                })
                .collect();
            sampler::scripted_handle(scripts).0
        }),
    );
    // Create real persisted client content with ordinary admission. The second
    // connection applies the deliberately tight replay limit independently.
    let mut seed = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    seed.initialize().await;
    let id = seed.open_session().await;
    for index in 0..4 {
        let prompted = seed.call("session/prompt", json!({"sessionId":id,"prompt":[{"type":"text","text":format!("message-{index}-{}", "x".repeat(8192))}]})).await;
        assert!(
            prompted.get("result").is_some(),
            "seed prompt {index}: {prompted}"
        );
    }
    let cwd = seed.cwd().to_path_buf();
    let closed = seed.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    let limited_factory = std::sync::Arc::new(acp::ShellSessionFactory::new(storage));
    let limits = acp::ServerLimits {
        content_resource_bytes: 512 * 1024,
        ..Default::default()
    };
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        limits,
        limited_factory,
        tempfile::tempdir().unwrap(),
    )
    .await;
    rig.initialize().await;
    let before = rig.trace().frames.len();
    let rejected = rig
        .call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert_eq!(
        rejected["error"]["message"], "history replay content budget exceeded",
        "{rejected}"
    );
    assert!(
        !rig.trace().frames[before..]
            .iter()
            .any(|frame| frame["method"] == "session/update"),
        "budget rejection precedes replay writes"
    );
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(
        resumed.get("result").is_some(),
        "no-replay resume remains usable: {resumed}"
    );
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all replay and live-session reservations must be refunded after close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_load_holds_session_until_error_reply_is_physically_written() {
    let mut rig = start(ProtocolFlavor::V1).await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    std::fs::write(chat::projection_path(&path), b"damaged-journal\n").unwrap();
    rig.gate().pause();
    let failed_id = rig
        .begin_call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    let failed_ticket = rig.response_ticket(&failed_id).await;
    assert!(rig.gateway_ticket_flush(failed_ticket).is_none());
    let pending_id = rig
        .begin_call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    let pending_ticket = rig.response_ticket(&pending_id).await;
    assert!(rig.gateway_ticket_flush(pending_ticket).is_none());
    rig.gate().resume();
    let failed = rig.wait_id(&failed_id).await;
    assert!(failed.get("error").is_some(), "{failed}");
    assert!(
        rig.gateway_ticket_flush(failed_ticket).is_some(),
        "error response must be physically written"
    );
    let pending = rig.wait_id(&pending_id).await;
    assert_eq!(
        pending["error"]["code"], -32600,
        "unwritten setup response must hold lifecycle authority: {pending}"
    );
    let resumed = rig
        .call(
            "session/resume",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(
        resumed.get("result").is_some(),
        "the confirmed error reply must release setup authority: {resumed}"
    );
    let closed = rig.call("session/close", json!({"sessionId":id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_native_tool_barrier_waits_for_real_write_then_continues() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    const PLAN_TEXT: &str = "idle plan";

    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let call = protocol::ToolCall {
                id: "idle-barrier-call".into(),
                name: "todo_write".into(),
                arguments: r#"{"todos":[{"id":"1","content":"idle plan","status":"pending"}]}"#
                    .into(),
            };
            let first = protocol::ConversationResponse::assistant("before tool", vec![call]);
            let mut second = protocol::ConversationResponse::assistant("after tool", vec![]);
            second.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "before tool".into(),
                    },
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: first,
                    },
                ]),
                sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "after tool".into(),
                    },
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: second,
                    },
                ]),
            ])
            .0
        }),
        handles: handles.clone(),
    });
    let writer = std::sync::Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some(PLAN_TEXT),
        update: Some("plan"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut rig = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    assert!(rig.initialize().await["result"].is_object());
    let id = rig.open_session().await;
    let handle = handles.lock().unwrap()[0].clone();
    let admission = handle
        .processing_admission()
        .expect("native events must use the prepared processing admission");
    tokio::time::timeout(Duration::from_secs(3), async {
        while admission.pending_claims_for_test() != 0 || rig.queued_bytes() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup events must drain before the native turn");
    let baseline = rig.content_bytes();

    let (reply, mut receipt) = tokio::sync::oneshot::channel();
    handle.send(shell::SessionCommand::Prompt {
        prompt_id: "idle-native-tool-barrier".into(),
        text: "exercise native output".into(),
        image_spans: vec![],
        route: shell::session::FollowUpRoute::Queue,
        respond_to: reply,
        accepted_to: None,
        client_submission: None,
    });
    let reached_writer = tokio::time::timeout(Duration::from_secs(3), writer.entered.notified())
        .await
        .is_ok();
    let early_outcome = if reached_writer {
        tokio::time::timeout(Duration::from_millis(100), &mut receipt)
            .await
            .ok()
    } else {
        None
    };
    // Processing claims remain observable after the receiver dequeues their events.
    let retained_claims = admission.pending_claims_for_test();
    let retained_bytes = rig.content_bytes().saturating_sub(baseline);
    let was_blocked = early_outcome.is_none();
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();

    let outcome = match early_outcome {
        Some(result) => Ok(result),
        None => tokio::time::timeout(Duration::from_secs(3), &mut receipt).await,
    };
    let close = tokio::time::timeout(
        Duration::from_secs(3),
        rig.call("session/close", json!({"sessionId":id})),
    )
    .await;

    assert!(
        reached_writer,
        "the plan frame did not reach the physical writer"
    );
    assert!(
        was_blocked,
        "the native turn completed while its plan frame was blocked"
    );
    assert!(
        retained_claims > 0 && retained_bytes > 0,
        "unwritten plan output must remain charged: claims={retained_claims}, bytes={retained_bytes}"
    );
    assert!(
        matches!(outcome, Ok(Ok(shell::TurnOutcome::Completed { .. }))),
        "the native turn must complete after releasing the physical writer"
    );
    let close_error = close
        .as_ref()
        .ok()
        .and_then(|response| response["error"]["code"].as_i64());
    assert!(
        matches!(close, Ok(ref response) if response.get("result").is_some()),
        "confirmed native turn must close successfully: error_code={close_error:?}"
    );
    assert!(
        rig.trace().frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            frame["method"] == "session/update"
                && update["sessionUpdate"] == "plan"
                && update["entries"].as_array().is_some_and(|entries| {
                    entries.iter().any(|entry| entry["content"] == PLAN_TEXT)
                })
        }),
        "the client must receive the plan frame that was blocked"
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while admission.pending_claims_for_test() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("confirmed close must retire the source claims");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_normal_duplicate_tool_call_ids_replay_preserves_selected_two_items_and_ids() {
    let home = tempfile::tempdir().unwrap();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let mut first = protocol::ConversationResponse::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"which":"first"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"which":"second"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "b".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"which":"third"}"#.into(),
                    },
                ],
            );
            first.stop_reason = Some(protocol::StopReason::ToolCalls);
            let mut second = protocol::ConversationResponse::assistant("done", vec![]);
            second.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: first,
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: second,
                }]),
            ])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "dup-normal"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");
    let live_calls: Vec<String> = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        live_calls.len(),
        2,
        "live must select 2 calls: {live_calls:?}"
    );
    assert_ne!(live_calls[0], live_calls[1]);

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");

    // 1. Direct load preserves the exact 2 live tool_call IDs.
    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let direct_calls: Vec<String> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(direct_calls, live_calls);

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");

    // 2. Remove public tool_call / tool_call_update rows from .projection to force native transcript replay.
    let proj_path = chat::projection_path(&path);
    let rows = std::fs::read_to_string(&proj_path).unwrap();
    let kept: Vec<String> = rows
        .lines()
        .filter(|line| {
            let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                return true;
            };
            !(row["payload"]["acpPublic"] == 1
                && matches!(
                    row["payload"]["update"]["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                ))
        })
        .map(str::to_string)
        .collect();
    std::fs::write(
        &proj_path,
        if kept.is_empty() {
            String::new()
        } else {
            kept.join("\n") + "\n"
        },
    )
    .unwrap();

    let before = rig.trace().frames.len();
    let reloaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(reloaded.get("result").is_some(), "{reloaded}");
    let replay_updates: Vec<_> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .map(|f| f["params"]["update"].clone())
        .collect();
    let replay_calls: Vec<String> = replay_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .map(|u| u["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        replay_calls, live_calls,
        "native replay must emit exact 2 selected tool_calls with live IDs: {replay_updates:?}"
    );
    let replay_results: Vec<String> = replay_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
        .map(|u| u["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        replay_results, live_calls,
        "native replay must bind tool_call_updates to exact live IDs: {replay_updates:?}"
    );

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_max_tokens_duplicate_tool_call_ids_replay_binds_each_result_to_distinct_display_id() {
    let home = tempfile::tempdir().unwrap();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let mut first = protocol::ConversationResponse::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"seq":1}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"seq":2}"#.into(),
                    },
                ],
            );
            first.stop_reason = Some(protocol::StopReason::MaxTokens);
            let mut second = protocol::ConversationResponse::assistant("done", vec![]);
            second.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: first,
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: second,
                }]),
            ])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "dup-max-tokens"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");

    let live_updates: Vec<_> = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["method"] == "session/update")
        .map(|f| f["params"]["update"].clone())
        .collect();
    let live_calls: Vec<String> = live_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .map(|u| u["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(live_calls.len(), 2, "{live_updates:?}");
    assert_ne!(live_calls[0], live_calls[1]);
    let live_results: Vec<String> = live_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "failed")
        .map(|u| u["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(live_results, live_calls, "{live_updates:?}");

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");

    let proj_path = chat::projection_path(&path);
    let rows = std::fs::read_to_string(&proj_path).unwrap();
    let kept: Vec<String> = rows
        .lines()
        .filter(|line| {
            let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                return true;
            };
            !(row["payload"]["acpPublic"] == 1
                && matches!(
                    row["payload"]["update"]["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                ))
        })
        .map(str::to_string)
        .collect();
    std::fs::write(
        &proj_path,
        if kept.is_empty() {
            String::new()
        } else {
            kept.join("\n") + "\n"
        },
    )
    .unwrap();

    let before = rig.trace().frames.len();
    let reloaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(reloaded.get("result").is_some(), "{reloaded}");
    let replay_updates: Vec<_> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .map(|f| f["params"]["update"].clone())
        .collect();
    let replay_calls: Vec<String> = replay_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .map(|u| u["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(replay_calls, live_calls, "{replay_updates:?}");
    let replay_results: Vec<String> = replay_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "failed")
        .map(|u| u["toolCallId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        replay_results, live_calls,
        "each max_tokens tool_call_update must bind to its distinct display_id: {replay_updates:?}"
    );

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_crash_after_commit_before_first_finalize_preserves_sequence_and_skips_fabrication() {
    let home = tempfile::tempdir().unwrap();
    let probes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<sampler::ScriptedProbe>::new()));
    let captured = probes.clone();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(move || {
            let call_idx = captured.lock().unwrap().len();
            let mut responses = Vec::new();
            if call_idx == 0 {
                let mut r1 = protocol::ConversationResponse::assistant(
                    "",
                    vec![
                        protocol::ToolCall {
                            id: "a".into(),
                            name: "unknown_tool".into(),
                            arguments: "{}".into(),
                        },
                        protocol::ToolCall {
                            id: "b".into(),
                            name: "unknown_tool".into(),
                            arguments: "{}".into(),
                        },
                    ],
                );
                r1.stop_reason = Some(protocol::StopReason::ToolCalls);
                responses.push(sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: r1,
                    },
                ]));
            } else {
                let mut r2 = protocol::ConversationResponse::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c".into(),
                        name: "unknown_tool".into(),
                        arguments: "{}".into(),
                    }],
                );
                r2.stop_reason = Some(protocol::StopReason::ToolCalls);
                let mut r3 = protocol::ConversationResponse::assistant("done", vec![]);
                r3.stop_reason = Some(protocol::StopReason::Stop);
                responses.push(sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: r2,
                    },
                ]));
                responses.push(sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: r3,
                    },
                ]));
            }
            let (handle, probe) = sampler::scripted_handle(responses);
            captured.lock().unwrap().push(probe);
            handle
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();

    chat::projection_fault::fail_reserve_verified_after(&path, 0);
    let prompt1 = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "crash-before-finalize"}]}),
        )
        .await;
    assert!(prompt1.get("error").is_some(), "{prompt1}");

    let live_tool_frames: Vec<_> = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| {
            matches!(
                f["params"]["update"]["sessionUpdate"].as_str(),
                Some("tool_call" | "tool_call_update")
            )
        })
        .collect();
    assert!(
        live_tool_frames.is_empty(),
        "no tool_call may publish before first finalize: {live_tool_frames:?}"
    );

    let closed1 = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed1.get("result").is_some(), "{closed1}");

    let disk_before = std::fs::read_to_string(&path).unwrap();
    assert!(disk_before.contains(r#""schema_version":4"#));
    assert!(disk_before.contains(r#""next_sequence":3"#));

    let before_load = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    assert_eq!(
        probes.lock().unwrap()[1]
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "load must not sample or re-execute"
    );
    let replay_frames = serde_json::to_string(&rig.trace().frames[before_load..]).unwrap();
    assert!(
        !replay_frames.contains("legacy-display-"),
        "v4 crash replay must not fabricate legacy display IDs: {replay_frames}"
    );

    let before_p2 = rig.trace().frames.len();
    let prompt2 = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "after-reload"}]}),
        )
        .await;
    assert!(prompt2.get("result").is_some(), "{prompt2}");
    let p2_calls: Vec<String> = rig.trace().frames[before_p2..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(p2_calls.len(), 1);
    assert!(
        p2_calls[0].ends_with(":3"),
        "next prompt must not reuse seq 1..2: {p2_calls:?}"
    );

    probes.lock().unwrap().clear();
    let closed2 = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed2.get("result").is_some(), "{closed2}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_max_tokens_second_item_finalize_io_failure_preserves_first_item_prefix() {
    let home = tempfile::tempdir().unwrap();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let mut first = protocol::ConversationResponse::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"part":1}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: r#"{"part":2}"#.into(),
                    },
                ],
            );
            first.stop_reason = Some(protocol::StopReason::MaxTokens);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: first,
                },
            ])])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();

    chat::projection_fault::fail_reserve_verified_after(&path, 1);
    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "max-tokens-partial-fail"}]}),
        )
        .await;
    assert!(prompt.get("error").is_some(), "{prompt}");

    let live_calls: Vec<String> = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        live_calls.len(),
        1,
        "item 2 must remain unpublished: {live_calls:?}"
    );
    let live_updates: Vec<String> = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| {
            f["params"]["update"]["sessionUpdate"] == "tool_call_update"
                && f["params"]["update"]["status"] == "failed"
        })
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(live_updates, live_calls);

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    let disk = std::fs::read_to_string(&path).unwrap();
    let result_lines: Vec<_> = disk
        .lines()
        .filter(|l| l.contains(r#""type":"tool_result""#))
        .collect();
    assert_eq!(result_lines.len(), 1, "{result_lines:?}");
    assert!(result_lines[0].contains(&live_calls[0]));

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_multi_assistant_same_turn_and_empty_provider_ids_replay_distinct() {
    let home = tempfile::tempdir().unwrap();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let s1 = protocol::ConversationResponse {
                items: vec![
                    protocol::ConversationItem::assistant(
                        "",
                        vec![
                            protocol::ToolCall {
                                id: "".into(),
                                name: "unknown_tool".into(),
                                arguments: r#"{"step":1}"#.into(),
                            },
                            protocol::ToolCall {
                                id: "same".into(),
                                name: "unknown_tool".into(),
                                arguments: r#"{"step":2}"#.into(),
                            },
                        ],
                    ),
                    protocol::ConversationItem::Reasoning(protocol::ReasoningItem {
                        scope: protocol::ProviderScope::new(
                            protocol::ApiBackend::ChatCompletions,
                            "test",
                            "m",
                        ),
                        text: Some("thinking".into()),
                        encrypted: None,
                        id: None,
                        raw: None,
                        duration_ms: None,
                    }),
                    protocol::ConversationItem::assistant(
                        "",
                        vec![
                            protocol::ToolCall {
                                id: "".into(),
                                name: "unknown_tool".into(),
                                arguments: r#"{"step":3}"#.into(),
                            },
                            protocol::ToolCall {
                                id: "same".into(),
                                name: "unknown_tool".into(),
                                arguments: r#"{"step":4}"#.into(),
                            },
                        ],
                    ),
                ],
                usage: None,
                stop_reason: Some(protocol::StopReason::ToolCalls),
            };
            let mut s2 = protocol::ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "same".into(),
                    name: "unknown_tool".into(),
                    arguments: r#"{"step":5}"#.into(),
                }],
            );
            s2.stop_reason = Some(protocol::StopReason::ToolCalls);
            let mut s3 = protocol::ConversationResponse::assistant("done", vec![]);
            s3.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: s1,
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: s2,
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: s3,
                }]),
            ])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();

    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "multi-assistant"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");

    let live_calls: Vec<String> = rig
        .trace()
        .frames
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(live_calls.len(), 4, "{live_calls:?}");
    let unique: std::collections::HashSet<_> = live_calls.iter().collect();
    assert_eq!(unique.len(), 4, "{live_calls:?}");

    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");

    let proj_path = chat::projection_path(&path);
    let filtered: Vec<String> = std::fs::read_to_string(&proj_path)
        .unwrap()
        .lines()
        .filter(|line| {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                return true;
            };
            let kind = v
                .get("payload")
                .and_then(|p| p.get("update"))
                .and_then(|u| u.get("sessionUpdate"))
                .and_then(|s| s.as_str());
            !matches!(kind, Some("tool_call" | "tool_call_update"))
        })
        .map(str::to_owned)
        .collect();
    std::fs::write(&proj_path, format!("{}\n", filtered.join("\n"))).unwrap();

    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let replay_calls: Vec<String> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let replay_results: Vec<String> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .filter(|f| f["params"]["update"]["sessionUpdate"] == "tool_call_update")
        .map(|f| {
            f["params"]["update"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(replay_calls, live_calls);
    assert_eq!(replay_results, live_calls);

    let closed2 = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed2.get("result").is_some(), "{closed2}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_tampered_acp_identity_fails_closed_before_replay_and_provider_request() {
    let home = tempfile::tempdir().unwrap();
    let probes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<sampler::ScriptedProbe>::new()));
    let captured = probes.clone();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(move || {
            let mut r1 = protocol::ConversationResponse::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "c1".into(),
                        name: "unknown_tool".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "c2".into(),
                        name: "unknown_tool".into(),
                        arguments: "{}".into(),
                    },
                ],
            );
            r1.stop_reason = Some(protocol::StopReason::ToolCalls);
            let mut r2 = protocol::ConversationResponse::assistant("done", vec![]);
            r2.stop_reason = Some(protocol::StopReason::Stop);
            let (handle, probe) = sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: r1,
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: r2,
                }]),
            ]);
            captured.lock().unwrap().push(probe);
            handle
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let path = rig
        .gateway()
        .lifecycle()
        .session(&id)
        .unwrap()
        .handle()
        .session_path();

    let prompt = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "tamper-test"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");

    probes.lock().unwrap().clear();
    let closed = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(closed.get("result").is_some(), "{closed}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Tamper first tool_result's acp_identity.display_id to match the second tool_result's display_id.
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let result_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains(r#""type":"tool_result""#))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(result_indices.len(), 2);
    let mut first_val: serde_json::Value = serde_json::from_str(&lines[result_indices[0]]).unwrap();
    let second_val: serde_json::Value = serde_json::from_str(&lines[result_indices[1]]).unwrap();
    first_val["acp_identity"]["display_id"] = second_val["acp_identity"]["display_id"].clone();
    lines[result_indices[0]] = serde_json::to_string(&first_val).unwrap();
    let tampered = format!("{}\n", lines.join("\n"));
    std::fs::write(&path, &tampered).unwrap();

    let before_load = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(
        loaded.get("error").is_some(),
        "tampered v4 must fail closed: {loaded}"
    );
    let emitted_updates: Vec<_> = rig.trace().frames[before_load..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .collect();
    assert!(
        emitted_updates.is_empty(),
        "fail-closed v4 load must emit zero replay updates: {emitted_updates:?}"
    );
    let total_submits: u32 = probes
        .lock()
        .unwrap()
        .iter()
        .map(|p| p.submits.load(std::sync::atomic::Ordering::SeqCst))
        .sum();
    assert_eq!(total_submits, 0);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), tampered);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v4_metadata_never_leaks_to_provider_requests() {
    let home = tempfile::tempdir().unwrap();
    let probes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<sampler::ScriptedProbe>::new()));
    let captured = probes.clone();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(move || {
            let call_idx = captured.lock().unwrap().len();
            let responses = if call_idx == 0 {
                let mut r1 = protocol::ConversationResponse::assistant(
                    "",
                    vec![
                        protocol::ToolCall {
                            id: "dup".into(),
                            name: "unknown_tool".into(),
                            arguments: "{}".into(),
                        },
                        protocol::ToolCall {
                            id: "dup".into(),
                            name: "unknown_tool".into(),
                            arguments: "{}".into(),
                        },
                    ],
                );
                r1.stop_reason = Some(protocol::StopReason::ToolCalls);
                let mut r2 = protocol::ConversationResponse::assistant("done1", vec![]);
                r2.stop_reason = Some(protocol::StopReason::Stop);
                vec![
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: r1,
                    }]),
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: r2,
                    }]),
                ]
            } else {
                let mut r3 = protocol::ConversationResponse::assistant("done2", vec![]);
                r3.stop_reason = Some(protocol::StopReason::Stop);
                vec![sampler::ScriptedResponse::Events(vec![
                    sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: r3,
                    },
                ])]
            };
            let (handle, probe) = sampler::scripted_handle(responses);
            captured.lock().unwrap().push(probe);
            handle
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();

    let p1 = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "first"}]}),
        )
        .await;
    assert!(p1.get("result").is_some(), "{p1}");
    let c1 = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(c1.get("result").is_some(), "{c1}");

    let l1 = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(l1.get("result").is_some(), "{l1}");
    let p2 = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "second"}]}),
        )
        .await;
    assert!(p2.get("result").is_some(), "{p2}");

    for probe in probes.lock().unwrap().iter() {
        let reqs = probe.requests.lock().unwrap();
        let serialized = serde_json::to_string(&*reqs).unwrap();
        for needle in [
            "identity_watermark",
            "tool_batch_identity",
            "acp_identity",
            "tool:v4:",
        ] {
            assert!(
                !serialized.contains(needle),
                "provider request leaked v4 metadata `{needle}`: {serialized}"
            );
        }
    }
    probes.lock().unwrap().clear();

    let c2 = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(c2.get("result").is_some(), "{c2}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v4_batch_unselected_duplicate_does_not_skew_replay_tool_ordinal() {
    let home = tempfile::tempdir().unwrap();
    let factory = std::sync::Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let mut r1 = protocol::ConversationResponse::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "unknown_tool".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "c3".into(),
                        name: "unknown_tool".into(),
                        arguments: "{}".into(),
                    },
                ],
            );
            r1.stop_reason = Some(protocol::StopReason::ToolCalls);
            let mut r2 = protocol::ConversationResponse::assistant("done", vec![]);
            r2.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: r1,
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: r2,
                }]),
            ])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let p1 = rig
        .call(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "go"}]}),
        )
        .await;
    assert!(p1.get("result").is_some(), "{p1}");
    let c1 = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(c1.get("result").is_some(), "{c1}");

    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let replayed: Vec<_> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .map(|f| &f["params"]["update"])
        .collect();
    let tool_calls: Vec<_> = replayed
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .collect();
    assert_eq!(tool_calls.len(), 2, "{replayed:?}");
    assert_ne!(tool_calls[0]["toolCallId"], tool_calls[1]["toolCallId"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_history_replay_unwraps_bridged_write_file_and_keeps_unclassified_write() {
    let home = tempfile::tempdir().unwrap();
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = std::sync::Arc::new(LegacyFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| {
            let mut r1 = protocol::ConversationResponse::assistant("done", vec![]);
            r1.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: r1,
                },
            ])])
            .0
        }),
        handles: handles.clone(),
    });
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let id = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let session_path = handles.lock().unwrap()[0].session_path();
    let close = rig.call("session/close", json!({"sessionId": id})).await;
    assert!(close.get("result").is_some(), "{close}");

    // Seed native chat items created outside ACP (e.g., CLI/TUI) with a bridged write_file whose
    // prior existence is unknown (`kind = "update"`, `prior_existence_unknown = true`).
    let handle = chat::ChatStateHandle::load(session_path, "sys".into())
        .await
        .unwrap();
    handle
        .push_item(protocol::ConversationItem::indexed_user("write it", 1))
        .await
        .unwrap();
    handle
        .push_item(protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "w-bridged".into(),
                name: "tool_call".into(),
                arguments: json!({
                    "name": "write_file",
                    "arguments": {"file_path": "foo.txt", "content": "hello\n"}
                })
                .to_string(),
            }],
        ))
        .await
        .unwrap();
    let mut display_val = serde_json::to_value(tools::ToolDisplayData::Edit(tools::EditDisplay {
        path: "foo.txt".into(),
        kind: tools::EditKind::Update,
        prior_existence_unknown: true,
        additions: 1,
        deletions: 0,
        line_count: Some(1),
        hunks: Vec::new(),
        preview: Some("hello\n".into()),
    }))
    .unwrap();
    display_val["executed_tool"] = json!({
        "version": 1,
        "name": "write_file",
        "origin": "builtin",
        "bridged": true
    });
    handle
        .push_item(protocol::ConversationItem::ToolResult(
            protocol::ToolResultItem {
                tool_call_id: "w-bridged".into(),
                content: "Wrote foo.txt".into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: Some(display_val),
                control: None,
            },
        ))
        .await
        .unwrap();
    handle.shutdown_history().await.unwrap();

    let before = rig.trace().frames.len();
    let loaded = rig
        .call(
            "session/resume",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": [], "replayFrom": {"type": "start"}}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let updates: Vec<_> = rig.trace().frames[before..]
        .iter()
        .filter(|f| f["method"] == "session/update")
        .map(|f| f["params"]["update"].clone())
        .collect();
    let tc = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "pending")
        .expect("replayed pending tool update");
    assert_eq!(tc["name"], "write_file", "{tc}");
    assert_eq!(tc["kind"], "edit", "{tc}");
    assert_eq!(tc["rawInput"]["file_path"], "foo.txt", "{tc}");
    let upd = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed")
        .expect("replayed completed tool update");
    let serialized_upd = serde_json::to_string(upd).unwrap();
    assert!(
        serialized_upd.contains("Write "),
        "bridged write_file with prior_existence_unknown must replay as Write, not diff Modify: {serialized_upd}"
    );
    assert!(
        !serialized_upd.contains("\"diff\""),
        "must not emit DiffChange::modify for unclassified write_file: {serialized_upd}"
    );
}
