//! Authenticated ACP turns must not replay one endpoint's opaque state to another.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use acp::{
    AuthError, CredentialSource, CredentialState, ProtocolFlavor, ServerLimits,
    SessionStorageLayout, ShellSessionFactory,
};
use protocol::{ApiBackend, AuthScheme, ConversationItem, ProviderScope};
use sampler::{EndpointUpdate, SamplerConfig};
use serde_json::{json, Value};
use shell::RouteSnapshot;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

use crate::common;
use common::runtime::AcpTestRig;

struct Source(Mutex<CredentialState>);
impl CredentialSource for Source {
    fn reload(&self, provider: &str) -> Result<CredentialState, AuthError> {
        if provider != "named" {
            return Err(AuthError::InvalidProvider);
        }
        Ok(self.0.lock().unwrap().clone())
    }
    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        Ok(vec!["named".into()])
    }
}
fn config(url: &str) -> SamplerConfig {
    SamplerConfig {
        base_url: url.into(),
        api_key: Some("test-key".into()),
        model: "m".into(),
        api_backend: ApiBackend::Responses,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![],
        context_window: 64000,
        context_window_overridden: true,
        max_completion_tokens: 2048,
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
        provider_scope: ProviderScope::new(ApiBackend::Responses, "named", "m"),
    }
}
fn route(cfg: &SamplerConfig) -> RouteSnapshot {
    RouteSnapshot {
        route_name: "named".into(),
        model_id: "m".into(),
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
        endpoint: EndpointUpdate {
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
            api_backend: cfg.api_backend,
            auth_scheme: cfg.auth_scheme,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: cfg.model.clone(),
            context_window: cfg.context_window,
            max_completion_tokens: cfg.max_completion_tokens,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
    }
}
async fn provider(marker: &'static str) -> (String, Arc<Mutex<Vec<Value>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(value) => value,
                Err(_) => return,
            };
            let captured = captured.clone();
            tokio::spawn(async move {
                let mut input = Vec::new();
                let (end, length) = loop {
                    let mut buf = [0; 4096];
                    let count = stream.read(&mut buf).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    input.extend_from_slice(&buf[..count]);
                    if let Some(end) = input.windows(4).position(|window| window == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&input[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        break (end + 4, length);
                    }
                };
                while input.len() < end + length {
                    let mut buf = [0; 4096];
                    let count = stream.read(&mut buf).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    input.extend_from_slice(&buf[..count]);
                }
                let authorization =
                    String::from_utf8_lossy(&input[..end])
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("authorization")
                                .then(|| value.trim().to_owned())
                        });
                let body: Value = serde_json::from_slice(&input[end..end + length]).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(json!({"authorization":authorization,"body":body}));
                let reason = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"reasoning-1","encrypted_content":marker,"summary":[]}});
                let delta = json!({"type":"response.output_text.delta","delta":"done"});
                let done = json!({"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":1}}});
                let body = format!("event: response.output_item.done\ndata: {reason}\n\nevent: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {done}\n\n");
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    (url, requests, task)
}

fn primary_requests(requests: &Mutex<Vec<Value>>) -> Vec<Value> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| {
            !entry["body"]["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("Generate a concise title"))
        })
        .cloned()
        .collect()
}

async fn prompt(rig: &mut AcpTestRig, flavor: ProtocolFlavor, session: &str, body: &str) {
    let start = rig.trace().frames.len();
    let reply = rig
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":body}]}),
        )
        .await;
    assert!(reply.get("error").is_none(), "{reply}");
    if flavor == ProtocolFlavor::V1 {
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        return;
    }
    let id = reply["result"]["messageId"]
        .as_str()
        .expect("actual v2 message id")
        .to_owned();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frames = &rig.trace().frames[start..];
            let user = frames.iter().position(|frame| {
                frame["params"]["sessionId"] == session
                    && frame["params"]["update"]["sessionUpdate"] == "user_message"
                    && frame["params"]["update"]["messageId"] == id
            });
            if user.is_some_and(|user| {
                frames[user + 1..].iter().any(|frame| {
                    frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "state_update"
                        && frame["params"]["update"]["state"] == "idle"
                        && frame["params"]["update"]["stopReason"] == "end_turn"
                })
            }) {
                return;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("v2 message reached actual end_turn");
}

async fn endpoint_replay_case(flavor: ProtocolFlavor) {
    let (old_url, old_requests, old_server) = provider("OLD_ENDPOINT_OPAQUE_CANARY").await;
    let (new_url, new_requests, new_server) = provider("NEW_ENDPOINT_OPAQUE_CANARY").await;
    let old_config = config(&old_url);
    let source = Arc::new(Source(Mutex::new(
        CredentialState::new("named", vec![old_config.clone()]).unwrap(),
    )));
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route(&old_config))
        .with_max_turns(1),
    );
    let mut rig =
        AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory.clone(), home)
            .await;
    let auth = rig.gateway().install_auth(source.clone(), "named").unwrap();
    factory.install_sampling_access(auth.clone());
    rig.initialize().await;
    let login_method = if flavor == ProtocolFlavor::V1 {
        "authenticate"
    } else {
        "auth/login"
    };
    let login = rig
        .call(login_method, json!({"methodId":"configured_credentials"}))
        .await;
    assert!(login.get("result").is_some(), "{login}");
    let session = rig.open_session().await;
    prompt(&mut rig, flavor, &session, "first").await;
    assert_eq!(
        primary_requests(&old_requests).len(),
        1,
        "the first turn reached the old endpoint"
    );
    let cell = rig.gateway().lifecycle().session(&session).unwrap();
    let history = cell.handle().items().await.unwrap();
    let prior = history
        .iter()
        .find_map(|item| match item {
            ConversationItem::Reasoning(reason)
                if reason.encrypted.as_deref() == Some("OLD_ENDPOINT_OPAQUE_CANARY") =>
            {
                Some(reason.clone())
            }
            _ => None,
        })
        .expect("actual old endpoint reasoning was persisted");
    let old_scope =
        sampler::derive_provider_scope(ApiBackend::Responses, None, "m", &old_url).unwrap();
    assert_eq!(
        prior.scope, old_scope,
        "persisted provider response must record the actual endpoint scope"
    );
    prompt(&mut rig, flavor, &session, "same endpoint").await;
    let old = primary_requests(&old_requests);
    assert_eq!(old.len(), 2);
    assert!(
        old[1].to_string().contains("OLD_ENDPOINT_OPAQUE_CANARY"),
        "same-endpoint opaque state remains replayable"
    );
    *source.0.lock().unwrap() = CredentialState::new("named", vec![config(&new_url)]).unwrap();
    prompt(&mut rig, flavor, &session, "new endpoint").await;
    let all_new = new_requests.lock().unwrap().clone();
    let requests = primary_requests(&new_requests);
    assert_eq!(requests.len(), 1, "the third turn reached the new endpoint");
    assert!(
        all_new
            .iter()
            .all(|req| !req.to_string().contains("OLD_ENDPOINT_OPAQUE_CANARY")),
        "the new endpoint received opaque state from the old endpoint"
    );
    let history = cell.handle().items().await.unwrap();
    let new_scope =
        sampler::derive_provider_scope(ApiBackend::Responses, None, "m", &new_url).unwrap();
    assert!(history.iter().any(|item| matches!(item, ConversationItem::Reasoning(reason)
        if reason.encrypted.as_deref() == Some("NEW_ENDPOINT_OPAQUE_CANARY") && reason.scope == new_scope)),
        "new provider response must be stored under its own endpoint scope");
    let closed = rig
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    rig.close_client().await;
    old_server.abort();
    new_server.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = old_server.await;
        let _ = new_server.await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_authenticated_endpoint_replay_is_scoped_to_the_actual_endpoint() {
    endpoint_replay_case(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_authenticated_endpoint_replay_is_scoped_to_the_actual_endpoint() {
    endpoint_replay_case(ProtocolFlavor::V2).await;
}

struct NamedSources(Mutex<BTreeMap<String, CredentialState>>);
impl CredentialSource for NamedSources {
    fn reload(&self, provider: &str) -> Result<CredentialState, AuthError> {
        self.0
            .lock()
            .unwrap()
            .get(provider)
            .cloned()
            .ok_or(AuthError::InvalidProvider)
    }
    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        Ok(self.0.lock().unwrap().keys().cloned().collect())
    }
}

async fn route_and_resume_case(flavor: ProtocolFlavor) {
    let (url, requests, server) = provider("SAME_ENDPOINT_STATE").await;
    let mut alpha = config(&url);
    alpha.api_key = Some("KEY_ALPHA".into());
    let mut beta = config(&url);
    beta.provider_scope.provider_id = "beta".into();
    beta.api_key = Some("KEY_BETA".into());
    let mut beta_route = route(&beta);
    beta_route.route_name = "beta".into();
    let source = Arc::new(NamedSources(Mutex::new(BTreeMap::from([
        (
            "named".into(),
            CredentialState::new("named", vec![alpha.clone()]).unwrap(),
        ),
        (
            "beta".into(),
            CredentialState::new("beta", vec![beta]).unwrap(),
        ),
    ]))));
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route(&alpha))
        .with_extra_routes(vec![beta_route])
        .with_max_turns(1),
    );
    let mut rig =
        AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory.clone(), home)
            .await;
    let auth = rig.gateway().install_auth(source, "named").unwrap();
    factory.install_sampling_access(auth.clone());
    rig.initialize().await;
    let method = if flavor == ProtocolFlavor::V1 {
        "authenticate"
    } else {
        "auth/login"
    };
    assert!(rig
        .call(method, json!({"methodId":"configured_credentials"}))
        .await
        .get("result")
        .is_some());
    auth.login_provider("configured_credentials", "beta")
        .unwrap();
    let session = rig.open_session().await;
    prompt(&mut rig, flavor, &session, "alpha").await;
    let changed = rig
        .call(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"model","type":"id","value":"[\"beta\",\"m\"]"}),
        )
        .await;
    assert!(changed.get("result").is_some(), "{changed}");
    prompt(&mut rig, flavor, &session, "beta").await;
    let before_close = primary_requests(&requests);
    assert_eq!(before_close.len(), 2);
    assert_eq!(before_close[0]["authorization"], "Bearer KEY_ALPHA");
    assert_eq!(before_close[1]["authorization"], "Bearer KEY_BETA");
    assert!(
        before_close[1]["body"]
            .to_string()
            .contains("SAME_ENDPOINT_STATE"),
        "the same backend and URL retain their replay identity"
    );
    let closed = rig
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    let reopen = if flavor == ProtocolFlavor::V1 {
        "session/load"
    } else {
        "session/resume"
    };
    let loaded = rig
        .call(
            reopen,
            json!({"sessionId":session,"cwd":rig.cwd(),"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    prompt(&mut rig, flavor, &session, "resume beta").await;
    let after_resume = primary_requests(&requests);
    assert_eq!(after_resume.len(), 3);
    assert_eq!(
        after_resume[2]["authorization"], "Bearer KEY_BETA",
        "resuming a route must restore its named authorization even when the endpoint is unchanged"
    );
    assert!(after_resume[2]["body"]
        .to_string()
        .contains("SAME_ENDPOINT_STATE"));
    let closed = rig
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    rig.close_client().await;
    server.abort();
    let _ = server.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_named_auth_survives_same_endpoint_route_switch_and_resume() {
    route_and_resume_case(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_named_auth_survives_same_endpoint_route_switch_and_resume() {
    route_and_resume_case(ProtocolFlavor::V2).await;
}
