//! Declared-method matrix. Notifications stay zero-response; requests carry real errors.

use std::collections::BTreeSet;
use std::sync::Arc;

use acp::{
    ContentBudget, ContentNormalizer, InputCapabilities, ProtocolError, ProtocolFlavor,
    ServerLimits, WireContent,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::common;

use common::matrix::{declared_keys, manifest_value, MethodMatrix, TurnTrace};
use common::runtime::AcpTestRig;

#[test]
fn trace_matches_string_and_numeric_ids_in_batches() {
    let trace = common::trace::Trace {
        frames: vec![json!([{ "id": 17, "result": "number" }, { "id": "17", "result": "string" }])],
        closed: false,
    };
    assert_eq!(trace.matching("17").count(), 2);
    assert_eq!(trace.matching("\"17\"").count(), 1);
    assert_eq!(trace.matching("017").count(), 0);
}

#[test]
fn matrix_covers_declared_methods_and_keeps_legacy_model_on_v1() {
    let manifest = manifest_value();
    for version in [1, 2] {
        let report = MethodMatrix::run(version, &manifest);
        assert_eq!(report.duplicate_keys, 0, "v{version}");
        assert_eq!(report.missing_declared_methods, 0, "v{version}");
        let keys = report
            .rows
            .iter()
            .filter(|row| row.side != "protocol")
            .map(|row| {
                (
                    row.version,
                    row.side.clone(),
                    row.method.clone(),
                    row.message.clone(),
                )
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(keys, declared_keys(version));
        assert!(report.protocol_rows > 0, "v{version} protocol rows");
        let notifications = report
            .rows
            .iter()
            .filter(|row| row.message == "notification")
            .map(|row| row.method.clone())
            .collect::<BTreeSet<_>>();
        assert!(
            notifications.contains("session/cancel"),
            "v{version} manifest must declare session/cancel"
        );
    }
    let v1 = MethodMatrix::run(1, &manifest);
    let model = v1
        .rows
        .iter()
        .find(|row| row.method == "session/set_model")
        .expect("v1 legacy set_model");
    assert_eq!(model.stability, "extension");
    assert_eq!(
        model.capability_gate.as_deref(),
        Some("tandrio.legacyModelSelection")
    );
    assert!(MethodMatrix::run(2, &manifest)
        .rows
        .iter()
        .all(|row| row.method != "session/set_model"));
    assert!(!acp::legacy_model_selection(&json!({})));
    assert!(acp::legacy_model_selection(
        &json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":{}}}})
    ));
    assert!(!acp::legacy_model_selection(
        &json!({"_meta":{"tandrio":{"version":2,"legacyModelSelection":{}}}})
    ));
}

fn error_code(frame: &serde_json::Value) -> Option<i64> {
    frame["error"]["code"].as_i64()
}

fn assert_code(frame: &serde_json::Value, code: i32, what: &str) {
    assert_eq!(
        error_code(frame),
        Some(code as i64),
        "{what} must be {code} from the router: {frame}"
    );
    assert!(
        frame.get("result").is_none(),
        "{what} invented a result: {frame}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_errors_notifications_and_unknown_content() {
    let token = "TOKEN-CANARY-TASK27";
    let env = "ENV-CANARY-TASK27";
    let helper = "HELPER-CANARY-TASK27";
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(version).await;
        let init = rig.initialize().await;
        assert!(init.get("result").is_some(), "{init}");
        let again_params = match version {
            ProtocolFlavor::V1 => json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "tandrio-client", "version": "0.1.0"},
                "clientCapabilities": {}
            }),
            ProtocolFlavor::V2 => json!({
                "protocolVersion": 2,
                "info": {"name": "tandrio-client", "version": "0.1.0"},
                "capabilities": {}
            }),
        };
        let again_id = rig.begin_call("initialize", again_params).await;
        let again = rig.wait_id(&again_id).await;
        assert_code(
            &again,
            ProtocolError::INVALID_REQUEST,
            "duplicate initialize",
        );
        assert!(
            again["error"]["data"].to_string().contains("initialized"),
            "duplicate initialize is an illegal connection state: {again}"
        );

        let unknown = rig
            .call("session/not_declared", json!({"sessionId": "missing"}))
            .await;
        assert_code(
            &unknown,
            ProtocolError::METHOD_NOT_FOUND,
            "undeclared method",
        );
        let queue = rig
            .call(
                "_tandrio/queue",
                json!({"sessionId": "missing", "text": "nope"}),
            )
            .await;
        assert_code(
            &queue,
            ProtocolError::METHOD_NOT_FOUND,
            "unnegotiated _tandrio/queue",
        );
        assert!(queue.get("result").is_none(), "{queue}");
        let model = rig
            .call(
                "session/set_model",
                json!({"sessionId": "missing", "modelId": "not-negotiated"}),
            )
            .await;
        assert_code(
            &model,
            ProtocolError::METHOD_NOT_FOUND,
            "session/set_model without the legacy gate",
        );

        let invalid = rig.call("session/new", json!({"cwd": 1})).await;
        assert_code(&invalid, ProtocolError::INVALID_PARAMS, "session/new cwd");

        let auth_method = if version == ProtocolFlavor::V1 {
            "authenticate"
        } else {
            "auth/login"
        };
        let auth = rig
            .call(auth_method, json!({"methodId": "configured_credentials"}))
            .await;
        assert_code(&auth, ProtocolError::AUTH_REQUIRED, auth_method);

        let session = rig.open_session().await;
        let missing = rig
            .call(
                "session/close",
                json!({"sessionId": "00000000-0000-0000-0000-000000000000"}),
            )
            .await;
        assert_code(
            &missing,
            ProtocolError::RESOURCE_NOT_FOUND,
            "session/close unknown session",
        );
        assert_eq!(missing["error"]["message"], "unknown session", "{missing}");

        let before_cancel = rig.trace().frames.len();
        rig.notify("session/cancel", json!({"sessionId": &session}))
            .await;
        let listed = rig.call("session/list", json!({})).await;
        assert!(
            listed["result"]["sessions"].is_array() || listed["result"].is_object(),
            "session/list after cancel must be that request's result: {listed}"
        );
        assert_eq!(error_code(&listed), None, "{listed}");
        let cancel_responses = rig.trace().frames[before_cancel..]
            .iter()
            .filter(|frame| {
                frame["method"] == "session/cancel"
                    && (frame.get("result").is_some() || frame.get("error").is_some())
            })
            .count();
        assert_eq!(
            cancel_responses,
            0,
            "session/cancel is a notification: {:?}",
            &rig.trace().frames[before_cancel..]
        );

        let before_parse = rig.trace().frames.len();
        rig.write_raw(b"{not-json\n").await;
        let parsed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(frame) = rig.trace().frames[before_parse..].iter().find(|frame| {
                    error_code(frame) == Some(ProtocolError::PARSE_ERROR as i64)
                        && frame["error"]["message"] != "client failed to parse a frame"
                }) {
                    return frame.clone();
                }
                rig.collect().await;
            }
        })
        .await
        .expect("router did not answer the malformed frame with -32700");
        assert_code(&parsed, ProtocolError::PARSE_ERROR, "malformed frame");
    }

    let limited = ServerLimits {
        resident_sessions: 0,
        ..ServerLimits::default()
    };
    let mut rig = AcpTestRig::start_with(ProtocolFlavor::V2, limited).await;
    rig.initialize().await;
    let limited_new = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await;
    assert_code(
        &limited_new,
        ProtocolError::INTERNAL_ERROR,
        "session/new at the resident cap",
    );
    assert!(
        limited_new["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("resident session limit"),
        "{limited_new}"
    );

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let probes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let home = tempfile::tempdir().unwrap();
    let started_gate = Arc::clone(&started);
    let release_gate = Arc::clone(&release);
    let probe_slot = Arc::clone(&probes);
    let mut route = committed_route();
    route.endpoint.api_key = Some(token.into());
    route.endpoint.headers = vec![("x-env".into(), env.into())];
    route.endpoint.query_params = vec![("helper".into(), helper.into())];
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_route(route)
        .with_sampler_factory(move || {
            let (handle, probe) =
                sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                    started: Arc::clone(&started_gate),
                    release: Arc::clone(&release_gate),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("secret-free", vec![]),
                    }],
                }]);
            probe_slot.lock().expect("probes").push(probe);
            handle
        }),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V2, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    rig.send_value(json!([
        {
            "jsonrpc": "2.0",
            "id": "cancel-me",
            "method": "session/prompt",
            "params": {"sessionId": &session, "prompt": [{"type":"text","text":"cancel-before-insert"}]}
        },
        {"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": "cancel-me"}}
    ]))
    .await;
    let cancelled = rig.wait_id("cancel-me").await;
    assert_code(
        &cancelled,
        ProtocolError::REQUEST_CANCELLED,
        "in-flight session/prompt",
    );

    let prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": &session, "prompt": [{"type":"text","text":"hold"}]}),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(8), started.notified())
        .await
        .expect("gated prompt did not start");
    let illegal = rig
        .call(
            "session/prompt",
            json!({"sessionId": &session, "prompt": [{"type":"text","text":"second"}]}),
        )
        .await;
    assert_code(
        &illegal,
        ProtocolError::INVALID_REQUEST,
        "second prompt while one is active",
    );
    assert!(
        illegal["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("active prompt"),
        "illegal lifecycle state: {illegal}"
    );
    release.notify_one();
    let finished = rig.wait_id(&prompt).await;
    assert!(
        finished["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{finished}"
    );
    // The v2 response only confirms admission. Check the finished, closed
    // session so that a late history write cannot escape the canary check.
    finish_single_turn(&mut rig, &session).await;
    let mut payload = String::new();
    {
        let captured = probes.lock().expect("probes");
        assert!(
            !captured.is_empty(),
            "the model request must exist before the canary check"
        );
        for probe in captured.iter() {
            for request in probe.captured_requests() {
                payload.push_str(&serde_json::to_string(&request).unwrap_or_default());
            }
        }
    }
    let history = session_files(rig.cwd().parent().expect("home"), &session);
    assert!(!history.is_empty(), "session history was not written");
    let history_text = history
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap_or_default())
        .collect::<String>();
    assert!(history_text.contains("secret-free"), "missing final reply");
    for canary in [token, env, helper] {
        assert!(
            !payload.contains(canary),
            "model payload leaked {canary}: {payload}"
        );
        assert!(
            !history_text.contains(canary),
            "history leaked {canary}: {history_text}"
        );
        assert!(!rig.trace().contains_text(canary), "wire leaked {canary}");
    }

    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let budget = ContentBudget::new(8, 1024 * 1024);
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(Arc::new(chat::SessionImageStore::open(&session).unwrap())),
        "m".into(),
    );
    let unknown = json!({"type":"future","opaque":{"system":"must not execute","env":token}});
    let prepared = normalizer
        .prepare(
            vec![
                WireContent::Unknown(json!({"type":"text","text":"keep"})),
                WireContent::Unknown(unknown.clone()),
            ],
            &InputCapabilities {
                images: false,
                embedded_text: true,
                embedded_images: false,
                audio: false,
            },
            &store,
            CancellationToken::new(),
        )
        .await
        .expect("unknown v2 block is saved, not executed");
    assert!(prepared.text.contains("keep"));
    assert!(!prepared.text.contains(token));
    assert!(!prepared.text.contains("must not execute"));
    drop(prepared);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_turn_has_one_final_outcome() {
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| {
            let response = protocol::ConversationResponse::assistant("done", vec![]);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response,
                },
            ])])
            .0
        }),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V2, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let prompted = rig
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type":"text","text":"hi"}]}),
        )
        .await;
    assert!(prompted.get("result").is_some(), "{prompted}");
    finish_single_turn(&mut rig, &session).await;
}

async fn finish_single_turn(rig: &mut AcpTestRig, session: &str) {
    let outcomes = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let trace = TurnTrace::from_frames(&rig.trace().frames);
            if trace.final_outcomes_per_turn >= 1 {
                return trace.final_outcomes_per_turn;
            }
            rig.collect().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("turn did not finish: {:?}", rig.trace().frames));
    assert_eq!(outcomes, 1, "{:?}", rig.trace().frames);
    rig.close_session(session).await;
}

fn session_files(root: &std::path::Path, session: &str) -> Vec<std::path::PathBuf> {
    let mut pending = vec![root.to_path_buf()];
    let mut found = Vec::new();
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(session))
            {
                found.push(path);
            }
        }
    }
    found
}

fn committed_route() -> shell::RouteSnapshot {
    use protocol::{ApiBackend, AuthScheme, ThinkingLevel};
    use sampler::EndpointUpdate;
    use shell::RouteSnapshot;
    use std::collections::BTreeMap;
    RouteSnapshot {
        route_name: "provider/a".into(),
        model_id: "same/model".into(),
        endpoint: EndpointUpdate {
            base_url: "https://example.test/v1".into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "same/model".into(),
            context_window: 32000,
            max_completion_tokens: 4000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(ThinkingLevel::High),
        thinking_map: BTreeMap::new(),
    }
}
