use acp::{ConfigCapabilities, ConfigView};
use protocol::{ApiBackend, AuthScheme, ThinkingLevel};
use sampler::EndpointUpdate;
use shell::{CommittedConfig, PermissionMode, RouteSnapshot};
use std::collections::BTreeMap;

fn snapshot() -> CommittedConfig {
    let endpoint = EndpointUpdate {
        base_url: "https://example.test/v1".into(),
        api_key: None,
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: vec![],
        query_params: vec![],
        model: "same/model".into(),
        context_window: 32000,
        max_completion_tokens: 4000,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        include_stream_options: true,
        accepts_images: false,
    };
    let route = RouteSnapshot {
        route_name: "provider/a".into(),
        model_id: "same/model".into(),
        endpoint,
        reasoning: true,
        startup_thinking: Some(ThinkingLevel::High),
        thinking_map: BTreeMap::from([
            (ThinkingLevel::Low, "low".into()),
            (ThinkingLevel::High, "high".into()),
        ]),
    };
    let mut other = route.clone();
    other.route_name = "provider/b".into();
    CommittedConfig {
        revision: 0,
        active_turn: None,
        route: route.clone(),
        routes: vec![route, other],
        effort: Some(ThinkingLevel::High),
        mode: PermissionMode::Default,
        context_window: 32000,
        max_output: 4000,
        compact_threshold: 85,
        unavailable_providers: std::collections::BTreeSet::new(),
    }
}
#[test]
fn real_options_have_provider_qualified_values_and_preserve_current_dependencies() {
    let view = ConfigView::from_runtime(&snapshot(), ConfigCapabilities::default());
    assert_eq!(view.v1_options.len(), 4);
    let wire = serde_json::to_value(&view.v1_options).unwrap();
    assert_eq!(wire[0]["currentValue"], "[\"provider/a\",\"same/model\"]");
    assert_ne!(
        wire[0]["options"][0]["value"],
        wire[0]["options"][1]["value"]
    );
    assert_eq!(wire[2]["currentValue"], "high");
    assert_eq!(wire[3]["currentValue"], "85");
    assert_eq!(wire[3]["options"].as_array().unwrap().len(), 11);
    for option in wire.as_array().unwrap() {
        assert_eq!(option["type"], "select");
    }
    let v2 = serde_json::to_value(&view.v2_options).unwrap();
    assert_eq!(v2[0]["configId"], "model");
    assert!(v2[0].get("id").is_none());
}
#[test]
fn disabling_the_active_provider_does_not_switch_or_relist_it() {
    let mut snapshot = snapshot();
    snapshot.unavailable_providers.insert("provider/a".into());
    let view = ConfigView::from_runtime(&snapshot, ConfigCapabilities::default());
    let wire = serde_json::to_value(&view.v1_options).unwrap();
    assert_eq!(wire[0]["currentValue"], "[\"provider/a\",\"same/model\"]");
    let options = wire[0]["options"].as_array().unwrap();
    assert!(options
        .iter()
        .all(|option| option["value"] != "[\"provider/a\",\"same/model\"]"));
    assert!(options
        .iter()
        .any(|option| option["value"] == "[\"provider/b\",\"same/model\"]"));
}
#[test]
fn unimplemented_window_values_are_not_advertised() {
    let view = ConfigView::from_runtime(&snapshot(), ConfigCapabilities::default());
    let wire = serde_json::to_string(&view.v1_options).unwrap();
    assert!(!wire.contains("context-window"));
    assert!(!wire.contains("max-output"));
    assert!(ConfigView::change("context-window", "9999999").is_err());
}
#[test]
fn malformed_provider_route_and_unknown_option_are_rejected() {
    assert!(ConfigView::change("model", "same/model").is_err());
    assert!(ConfigView::change("model", "[\"a\",\"b\",\"c\"]").is_err());
    assert!(ConfigView::change("effort", "invented").is_err());
    assert!(ConfigView::change("mode", "admin").is_err());
}
#[test]
fn old_current_threshold_can_still_be_selected() {
    let mut state = snapshot();
    state.compact_threshold = 5;
    let view = ConfigView::from_runtime(&state, ConfigCapabilities::default());
    let wire = serde_json::to_value(&view.v1_options).unwrap();
    assert!(wire[3]["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["value"] == "5"));
    assert!(ConfigView::change("auto-compact", "5").is_ok());
}

#[test]
fn legacy_model_types_are_separate_and_provider_qualified() {
    use agent_client_protocol::JsonRpcMessage;
    let request: acp::LegacySetModelRequest = serde_json::from_str(include_str!(
        "fixtures/legacy-config/set_model_request.json"
    ))
    .unwrap();
    assert!(acp::LegacySetModelRequest::matches_method(
        "session/set_model"
    ));
    assert!(!acp::LegacySetModelRequest::matches_method(
        "session/set_config_option"
    ));
    assert!(
        matches!(acp::legacy_model_change(&request.model_id).unwrap(),shell::SessionConfigChange::Route {provider,model} if provider=="provider/a" && model=="same/model")
    );
    let state = acp::LegacyModelState::from_runtime(&snapshot());
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/legacy-config/model_state.json")).unwrap();
    assert_eq!(serde_json::to_value(state).unwrap(), fixture);
    assert!(acp::legacy_model_change("[\"provider/a\",\"same/model\"]").is_err());
}
#[test]
fn legacy_requires_explicit_versioned_negotiation() {
    use serde_json::json;
    assert!(!acp::legacy_model_selection(&json!({})));
    assert!(!acp::legacy_model_selection(
        &json!({"_meta":{"nanobuild":{"version":1,"legacyModelSelection":true}}})
    ));
    assert!(acp::legacy_model_selection(
        &json!({"_meta":{"nanobuild":{"version":1,"legacyModelSelection":{}}}})
    ));
}

mod common;
use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use common::runtime::AcpTestRig;
use serde_json::{json, Value};
use std::sync::Arc;

async fn config_rig(
    version: ProtocolFlavor,
    scripts: Vec<sampler::ScriptedResponse>,
) -> AcpTestRig {
    config_rig_with_caps(version, scripts, json!({})).await
}
async fn config_rig_with_caps(
    version: ProtocolFlavor,
    scripts: Vec<sampler::ScriptedResponse>,
    capabilities: Value,
) -> AcpTestRig {
    let home = tempfile::tempdir().unwrap();
    let mut state = snapshot();
    state.route.endpoint.accepts_images = true;
    let scripts = Arc::new(std::sync::Mutex::new(Some(scripts)));
    let factory = ShellSessionFactory::new(SessionStorageLayout {
        root: home.path().into(),
    })
    .with_route(state.route)
    .with_sampler_factory(move || {
        sampler::scripted_handle(scripts.lock().unwrap().take().unwrap_or_default()).0
    });
    let mut rig =
        AcpTestRig::start_with_factory(version, ServerLimits::default(), Arc::new(factory), home)
            .await;
    rig.set_client_capabilities(capabilities);
    assert!(rig.initialize().await["result"].is_object());
    rig
}
async fn open_response(rig: &mut AcpTestRig) -> Value {
    rig.call(
        "session/new",
        json!({"cwd":rig.cwd().display().to_string(),"mcpServers":[]}),
    )
    .await
}
fn mode_value(options: &Value, version: ProtocolFlavor) -> Value {
    let key = if version == ProtocolFlavor::V1 {
        "id"
    } else {
        "configId"
    };
    options
        .as_array()
        .expect("full config options")
        .iter()
        .find(|o| o[key] == "mode")
        .unwrap()["currentValue"]
        .clone()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wire_new_and_idle_config_notifications_are_real_for_both_versions() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = config_rig(version, vec![]).await;
        let opened = open_response(&mut rig).await;
        let session = opened["result"]["sessionId"].as_str().unwrap();
        assert_eq!(
            mode_value(&opened["result"]["configOptions"], version),
            "default"
        );
        assert_eq!(
            opened["result"].get("modes").is_some(),
            version == ProtocolFlavor::V1
        );
        let response = rig
            .call(
                "session/set_config_option",
                json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            )
            .await;
        assert_eq!(
            mode_value(&response["result"]["configOptions"], version),
            "accept-edits"
        );
        rig.collect().await;
        let config_updates: Vec<_> = rig
            .trace()
            .frames
            .iter()
            .filter(|f| f["params"]["update"]["sessionUpdate"] == "config_option_update")
            .collect();
        assert_eq!(
            config_updates.len(),
            1,
            "idle config must notify once without needing prompt"
        );
        assert_eq!(
            mode_value(
                &config_updates[0]["params"]["update"]["configOptions"],
                version
            ),
            "accept-edits"
        );
        let bad=rig.call("session/set_config_option",json!({"sessionId":session,"configId":"model","type":"id","value":"[\"missing\",\"x\"]"})).await;
        assert!(bad["error"].is_object());
        let wrong_type = rig
            .call(
                "session/set_config_option",
                json!({"sessionId":session,"configId":"mode","type":"boolean","value":true}),
            )
            .await;
        assert!(wrong_type["error"].is_object());
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wire_v1_legacy_mode_uses_same_config_and_legacy_model_is_gated() {
    let mut rig = config_rig(ProtocolFlavor::V1, vec![]).await;
    let session = rig.open_session().await;
    let response = rig
        .call(
            "session/set_mode",
            json!({"sessionId":session,"modeId":"accept-edits"}),
        )
        .await;
    assert!(response["result"].is_object(), "{response}");
    rig.collect().await;
    assert!(rig
        .trace()
        .frames
        .iter()
        .any(
            |f| f["params"]["update"]["sessionUpdate"] == "current_mode_update"
                && f["params"]["update"]["currentModeId"] == "accept-edits"
        ));
    let legacy = rig
        .call(
            "session/set_model",
            json!({"sessionId":session,"modelId":acp::legacy_model_id("provider/a","same/model")}),
        )
        .await;
    assert_eq!(legacy["error"]["code"], -32601);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wire_queued_config_fifo_and_cancel_precede_completion() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let scripts = vec![sampler::ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("done", vec![]),
            }],
        }];
        let mut rig = config_rig(version, scripts).await;
        let session = rig.open_session().await;
        rig.begin_call_id(
            "prompt",
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"go"}]}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        rig.begin_call_id(
            "config-first",
            "session/set_config_option",
            json!({"sessionId":session,"configId":"auto-compact","type":"id","value":"90"}),
        )
        .await;
        rig.begin_call_id(
            "config-second",
            "session/set_config_option",
            json!({"sessionId":session,"configId":"auto-compact","type":"id","value":"80"}),
        )
        .await;
        rig.begin_call_id(
            "config-cancel",
            "session/set_config_option",
            json!({"sessionId":session,"configId":"effort","type":"id","value":"low"}),
        )
        .await;
        rig.notify("$/cancel_request", json!({"requestId":"config-cancel"}))
            .await;
        let cancelled = rig.wait_id("config-cancel").await;
        assert_eq!(cancelled["error"]["code"], -32800);
        release.notify_one();
        let first = rig.wait_id("config-first").await;
        let second = rig.wait_id("config-second").await;
        for (response, expected) in [(first, "90"), (second, "80")] {
            let key = if version == ProtocolFlavor::V1 {
                "id"
            } else {
                "configId"
            };
            assert_eq!(
                response["result"]["configOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|o| o[key] == "auto-compact")
                    .unwrap()["currentValue"],
                expected
            );
        }
        rig.wait_id("prompt").await;
        rig.collect().await;
        let frames = &rig.trace().frames;
        let update = frames
            .iter()
            .rposition(|f| f["params"]["update"]["sessionUpdate"] == "config_option_update")
            .unwrap();
        if version == ProtocolFlavor::V1 {
            assert!(update < frames.iter().position(|f| f["id"] == "prompt").unwrap());
        } else {
            assert!(
                update
                    < frames
                        .iter()
                        .rposition(|f| f["params"]["update"]["state"] == "idle")
                        .unwrap()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wire_negotiated_legacy_model_has_independent_state_and_real_commit() {
    let mut rig = config_rig_with_caps(
        ProtocolFlavor::V1,
        vec![],
        json!({"_meta":{"nanobuild":{"version":1,"legacyModelSelection":{}}}}),
    )
    .await;
    let opened = open_response(&mut rig).await;
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let state = &opened["result"]["_meta"]["nanobuild"]["models"];
    let id = state["currentModelId"]
        .as_str()
        .expect("negotiated legacy model state");
    assert!(id.starts_with("nb1:"));
    assert!(!state["availableModels"].as_array().unwrap().is_empty());
    let response = rig
        .call(
            "session/set_model",
            json!({"sessionId":session,"modelId":id}),
        )
        .await;
    assert!(response["result"].is_object(), "{response}");
    let invalid = rig
        .call(
            "session/set_model",
            json!({"sessionId":session,"modelId":"raw-model"}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], -32602);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wire_idle_update_is_not_replayed_by_next_prompt() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let script = sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        }]);
        let mut rig = config_rig(version, vec![script]).await;
        let session = rig.open_session().await;
        let response = rig
            .call(
                "session/set_config_option",
                json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            )
            .await;
        assert!(response["result"].is_object());
        rig.call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"go"}]}),
        )
        .await;
        rig.collect().await;
        assert_eq!(rig.trace().frames.iter().filter(|frame|frame["params"]["update"]["sessionUpdate"]=="config_option_update").count(),1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wire_same_batch_prompt_keeps_config_pending_until_worker_stops() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let script = sampler::ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("done", vec![]),
            }],
        };
        let mut rig = config_rig(version, vec![script]).await;
        let session = rig.open_session().await;
        rig.send_value(json!([
            {"jsonrpc":"2.0","id":"batch-prompt","method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"go"},{"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}]}},
            {"jsonrpc":"2.0","id":"batch-config","method":"session/set_config_option","params":{"sessionId":session,"configId":"effort","type":"id","value":"low"}}
        ])).await;
        tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        rig.collect().await;
        let premature = rig
            .trace()
            .frames
            .iter()
            .any(|frame| frame["id"] == "batch-config");
        release.notify_one();
        let config = rig.wait_id("batch-config").await;
        assert!(config["result"].is_object(), "{config}");
        assert!(
            !premature,
            "same batch config must follow the admitted prompt's sampling snapshot"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_v2_config_notification_never_allows_normal_idle() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let first = sampler::ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("first", vec![]),
        }],
    };
    let mut rig = config_rig(ProtocolFlavor::V2, vec![first]).await;
    let session = rig.open_session().await;
    rig.call(
        "session/prompt",
        json!({"sessionId":session,"prompt":[{"type":"text","text":"go"}]}),
    )
    .await;
    started.notified().await;
    acp::reject_next_config_update_for(session.clone());
    rig.begin_call_id(
        "fail-notify-config",
        "session/set_config_option",
        json!({"sessionId":session,"configId":"effort","type":"id","value":"low"}),
    )
    .await;
    rig.collect().await;
    release.notify_one();
    rig.wait_id("fail-notify-config").await;
    rig.collect().await;
    assert!(
        !rig.trace()
            .frames
            .iter()
            .any(|frame| frame["params"]["update"]["state"] == "idle"),
        "a rejected committed config notification must not be followed by a normal idle"
    );
    assert!(rig.trace().closed,"config notification failure must close the connection rather than lose the committed update");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_config_reply_waits_for_required_notification_write() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = config_rig(version, vec![]).await;
        let session = rig.open_session().await;
        rig.gate().pause();
        rig.begin_call_id(
            "idle-barrier",
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
        )
        .await;
        let admitted = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            rig.response_ticket("idle-barrier"),
        )
        .await;
        rig.gate().resume();
        let response = rig.wait_id("idle-barrier").await;
        assert!(response["result"].is_object());
        assert!(
            admitted.is_err(),
            "the idle config response must own and await its required notification tickets"
        );
    }
}

fn stored_session_path(root: &std::path::Path, session: &str) -> std::path::PathBuf {
    let mut dirs = vec![root.to_path_buf()];
    let name = format!("{session}.jsonl");
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path)
            } else if path.file_name().and_then(|n| n.to_str()) == Some(&name) {
                return path;
            }
        }
    }
    panic!("session file missing");
}
async fn unsynced_idle_commit_notifies_before_error(version: ProtocolFlavor) {
    let mut rig = config_rig(version, vec![]).await;
    let session = rig.open_session().await;
    let path = stored_session_path(rig.cwd().parent().unwrap(), &session);
    shell::config_save_fault::fail_directory_sync(path);
    let response = rig
        .call(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
        )
        .await;
    assert!(
        response["error"].is_object(),
        "postcommit durability failure must remain an explicit error"
    );
    assert!(response.to_string().contains("committed"), "{response}");
    rig.collect().await;
    let frames = &rig.trace().frames;
    let update = frames
        .iter()
        .position(|frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update")
        .expect("an idle committed-but-unsynced change must still notify its actual new options");
    assert_eq!(
        mode_value(
            &frames[update]["params"]["update"]["configOptions"],
            version
        ),
        "accept-edits"
    );
    let error = frames
        .iter()
        .position(|frame| frame["error"].is_object())
        .unwrap();
    assert!(
        update < error,
        "required committed config update must be written before its error response"
    );
    if version == ProtocolFlavor::V1 {
        assert!(frames
            .iter()
            .take(error)
            .any(
                |frame| frame["params"]["update"]["sessionUpdate"] == "current_mode_update"
                    && frame["params"]["update"]["currentModeId"] == "accept-edits"
            ));
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unsynced_idle_commit_still_notifies_actual_mode() {
    unsynced_idle_commit_notifies_before_error(ProtocolFlavor::V1).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_unsynced_idle_commit_still_notifies_actual_mode() {
    unsynced_idle_commit_notifies_before_error(ProtocolFlavor::V2).await;
}
