use acp::{
    AuthError, CatalogAccess, ConnectionAuth, CredentialSource, CredentialState,
    CONFIGURED_CREDENTIALS,
};
use protocol::{ApiBackend, AuthScheme, ProviderScope};
use sampler::{SamplerConfig, SamplingAccess, SamplingAccessError};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
struct Source(Mutex<BTreeMap<String, CredentialState>>);
impl CredentialSource for Source {
    fn reload(&self, id: &str) -> Result<CredentialState, AuthError> {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(AuthError::AuthRequired)
    }
}
fn config(id: &str) -> SamplerConfig {
    SamplerConfig {
        base_url: "https://configured.example/v1".into(),
        api_key: Some("CORE_KEY_CANARY".into()),
        model: "m".into(),
        api_backend: ApiBackend::ChatCompletions,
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
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, id, "m"),
    }
}
#[test]
fn login_is_real_scoped_and_logout_invalidates_future_permits_only() {
    let source = Arc::new(Source(Mutex::new(BTreeMap::from([(
        "named".into(),
        CredentialState::new("named", vec![config("named")]).unwrap(),
    )]))));
    let auth =
        ConnectionAuth::new(source.clone(), "named", Arc::new(CatalogAccess::default())).unwrap();
    let scope = config("named").provider_scope;
    assert!(matches!(
        auth.begin_turn(&scope),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert_eq!(
        auth.login("bad-method-SECRET_CANARY"),
        Err(AuthError::InvalidMethod)
    );
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let first = auth.begin_turn(&scope).unwrap();
    let generation = first.auth_generation();
    assert!(auth.is_current(&first));
    let mut changed = config("named");
    changed.api_key = Some("NEW_CORE_CANARY".into());
    source.0.lock().unwrap().insert(
        "named".into(),
        CredentialState::new("named", vec![changed]).unwrap(),
    );
    assert!(
        !auth.is_current(&first),
        "unobserved source rotation must reject late discovery publication"
    );
    let next = auth.begin_turn(&scope).unwrap();
    assert!(next.auth_generation() > generation);
    assert!(!auth.is_current(&first));
    auth.logout().unwrap();
    assert!(!auth.is_current(&next));
    assert!(matches!(
        auth.begin_turn(&scope),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert!(!format!("{auth:?}").contains("CANARY"));
}
#[test]
fn empty_or_missing_real_state_cannot_authenticate() {
    assert!(CredentialState::new("named", vec![]).is_err());
    let auth = ConnectionAuth::new(
        Arc::new(Source(Mutex::new(BTreeMap::new()))),
        "named",
        Arc::new(CatalogAccess::default()),
    )
    .unwrap();
    assert_eq!(
        auth.login(CONFIGURED_CREDENTIALS),
        Err(AuthError::AuthRequired)
    );
}

use crate::common;

use acp::{
    arm_auth_commit_gate, AuthError as WireAuthError, ShellSessionFactory, REDACTED_BASE_URL,
};
use common::runtime::AcpTestRig;
use sampler::{EndpointUpdate, SamplerHandle};
use shell::RouteSnapshot;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct MemSource(Mutex<BTreeMap<String, CredentialState>>);
impl CredentialSource for MemSource {
    fn reload(&self, id: &str) -> Result<CredentialState, WireAuthError> {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(WireAuthError::InvalidProvider)
    }
    fn known_providers(&self) -> Result<Vec<String>, WireAuthError> {
        Ok(self.0.lock().unwrap().keys().cloned().collect())
    }
}

fn anonymous_config() -> SamplerConfig {
    let mut config = config("local");
    config.api_key = None;
    config.auth_scheme = protocol::AuthScheme::None;
    config.base_url = "http://127.0.0.1:9/v1".into();
    config
}

async fn http_server(hits: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let mut buf = vec![0; 16 * 1024];
                let _ = socket.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n";
                hits.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}/v1")
}

fn live_route(url: &str) -> RouteSnapshot {
    RouteSnapshot {
        route_name: "named".into(),
        model_id: "m".into(),
        endpoint: EndpointUpdate {
            base_url: url.into(),
            api_key: Some("STALE_KEY".into()),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::Bearer,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "m".into(),
            context_window: 64000,
            max_completion_tokens: 2048,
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
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

async fn connected(
    source: Arc<dyn CredentialSource>,
    target: &str,
    route: Option<RouteSnapshot>,
) -> (AcpTestRig, Arc<acp::ConnectionAuth>) {
    let home = tempfile::tempdir().expect("home");
    let mut factory = ShellSessionFactory::new(acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    })
    .with_max_turns(1);
    if let Some(route) = route {
        factory = factory.with_route(route);
    }
    let factory = Arc::new(factory);
    let rig = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    let auth = rig.gateway().install_auth(source, target).unwrap();
    factory.install_sampling_access(auth.clone());
    (rig, auth)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authentication_and_provider_isolation() {
    let empty = Arc::new(MemSource(Mutex::new(BTreeMap::new())));
    let (mut missing, _) = connected(empty, "named", None).await;
    missing.initialize().await;
    let invalid_provider = missing
        .call(
            "authenticate",
            serde_json::json!({"methodId": "configured_credentials"}),
        )
        .await;
    // This source explicitly reports InvalidProvider, not missing credentials.
    assert_eq!(invalid_provider["error"]["code"], -32602);
    let bad_method = missing
        .call("authenticate", serde_json::json!({"methodId": "terminal"}))
        .await;
    assert_eq!(bad_method["error"]["code"], -32602);

    let anonymous = ConnectionAuth::new(
        Arc::new(MemSource(Mutex::new(BTreeMap::from([(
            "local".into(),
            CredentialState::new("local", vec![anonymous_config()]).unwrap(),
        )])))),
        "local",
        Arc::new(acp::CatalogAccess::default()),
    )
    .unwrap();
    anonymous.login(CONFIGURED_CREDENTIALS).unwrap();
    let anon_permit = anonymous
        .begin_turn(&anonymous_config().provider_scope)
        .unwrap();
    assert!(anon_permit.scope().provider_id == "local");

    let hits = Arc::new(AtomicUsize::new(0));
    let url = http_server(Arc::clone(&hits)).await;
    let mut live = config("named");
    live.base_url = url.clone();
    let source = Arc::new(MemSource(Mutex::new(BTreeMap::from([(
        "named".into(),
        CredentialState::new("named", vec![live.clone()]).unwrap(),
    )]))));
    let (mut rig, auth) = connected(source.clone(), "named", Some(live_route(&url))).await;
    rig.initialize().await;
    let initial_login = rig
        .call(
            "authenticate",
            serde_json::json!({"methodId": "configured_credentials"}),
        )
        .await;
    assert!(initial_login.get("result").is_some(), "{initial_login}");
    let session = rig.open_session().await;
    let revoked = rig.call("logout", serde_json::json!({})).await;
    assert!(revoked.get("result").is_some(), "{revoked}");
    let before_login = rig
        .call(
            "session/prompt",
            serde_json::json!({"sessionId": session, "prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
    assert_eq!(before_login["error"]["code"], -32000, "{before_login}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let logged_in = rig
        .call(
            "authenticate",
            serde_json::json!({"methodId": "configured_credentials"}),
        )
        .await;
    assert!(logged_in.get("result").is_some(), "{logged_in}");
    auth.begin_turn(&live.provider_scope)
        .expect("direct permit");
    let first = rig
        .call(
            "session/prompt",
            serde_json::json!({"sessionId": session, "prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "logged-in turn must sample: {first}"
    );
    let baseline = hits.load(Ordering::SeqCst);
    rig.call("logout", serde_json::json!({})).await;
    let _ = rig
        .call(
            "session/prompt",
            serde_json::json!({"sessionId": session, "prompt":[{"type":"text","text":"again"}]}),
        )
        .await;
    let after_logout = AfterLogout {
        new_model_requests: hits.load(Ordering::SeqCst).saturating_sub(baseline),
    };
    assert_eq!(after_logout.new_model_requests, 0);
    let child = SamplerHandle::spawn_with_access(live.clone(), auth.clone());
    assert!(child.begin_execution().is_err());

    let other_catalog = Arc::new(acp::CatalogAccess::default());
    let other = ConnectionAuth::new(source.clone(), "named", other_catalog.clone()).unwrap();
    other
        .replace_provider(
            "named",
            "chat_completions",
            "https://original.example/v1",
            vec![("authorization".into(), "ORIGINAL_HEADER".into())],
        )
        .unwrap();
    let original_headers = other_catalog.snapshot().overrides["named"]
        .headers
        .pairs()
        .to_vec();
    auth.replace_provider(
        "named",
        "messages",
        "https://replacement.example/v1",
        vec![("x-new".into(), "SECRET_KEY_CANARY".into())],
    )
    .unwrap();
    let other_connection = OtherConnection {
        provider_headers: other_catalog.snapshot().overrides["named"]
            .headers
            .pairs()
            .to_vec(),
    };
    assert_eq!(other_connection.provider_headers, original_headers);
    let secret_key = "SECRET_KEY_CANARY";
    let listed = rig.call("providers/list", serde_json::json!({})).await;
    let public_provider_list = listed.to_string();
    assert!(!public_provider_list.contains(secret_key));
    assert!(public_provider_list.contains(REDACTED_BASE_URL));
    auth.disable_provider("named").unwrap();
    assert!(auth.begin_turn(&live.provider_scope).is_err());
    assert!(!auth.has_grant("beta"));
}

struct AfterLogout {
    new_model_requests: usize,
}

struct OtherConnection {
    provider_headers: Vec<(String, String)>,
}

#[tokio::test]
async fn v1_and_v2_auth_cover_success_status_params_and_cancel() {
    if crate::run_isolated_child_if_parent(
        "TANDRIO_ISOLATED_ACP_AUTH_GATE",
        "auth::v1_and_v2_auth_cover_success_status_params_and_cancel",
    )
    .await
    {
        return;
    }
    let source = Arc::new(MemSource(Mutex::new(BTreeMap::from([(
        "named".into(),
        CredentialState::new("named", vec![config("named")]).unwrap(),
    )]))));
    let (mut v1, _) = connected(source.clone(), "named", None).await;
    let init = v1.initialize().await;
    assert!(init["result"]["authMethods"]
        .as_array()
        .unwrap()
        .iter()
        .any(|method| method["id"] == "configured_credentials"));
    assert!(init["result"]["authMethods"]
        .as_array()
        .unwrap()
        .iter()
        .all(|method| method["id"] != "terminal"));
    v1.set_client_capabilities(serde_json::json!({"auth":{"terminal":true}}));
    let success = v1
        .call(
            "authenticate",
            serde_json::json!({"methodId":"configured_credentials"}),
        )
        .await;
    assert!(success.get("result").is_some(), "{success}");
    let logout = v1.call("logout", serde_json::json!({})).await;
    assert!(logout.get("result").is_some(), "{logout}");
    let gate = arm_auth_commit_gate();
    let id = v1
        .begin_call(
            "authenticate",
            serde_json::json!({"methodId":"configured_credentials"}),
        )
        .await;
    gate.entered.notified().await;
    v1.notify("$/cancel_request", serde_json::json!({"requestId": id}))
        .await;
    let cancelled = v1.wait_id(&id).await;
    assert_eq!(cancelled["error"]["code"], -32800, "{cancelled}");

    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(ShellSessionFactory::new(acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    }));
    let mut v2 = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    let auth = v2.gateway().install_auth(source, "named").unwrap();
    factory.install_sampling_access(auth);
    v2.set_client_capabilities(serde_json::json!({"auth":{"terminal":{}}}));
    let init = v2.initialize().await;
    let methods = init["result"]["authMethods"].as_array().unwrap();
    assert!(
        methods.iter().all(|method| method["type"] != "terminal"),
        "terminal auth stays unpublished until the PTY proof enables it: {methods:?}"
    );
    let login = v2
        .call(
            "auth/login",
            serde_json::json!({"methodId":"configured_credentials"}),
        )
        .await;
    assert!(login.get("result").is_some(), "{login}");
    let bad = v2
        .call("auth/login", serde_json::json!({"methodId":"nope"}))
        .await;
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
    let logout = v2.call("auth/logout", serde_json::json!({})).await;
    assert!(logout.get("result").is_some(), "{logout}");
}

/// Same error split as `AppCredentialSource`: an id missing from the file and a
/// file id with no key are both `AuthRequired`, never `InvalidProvider`.
struct FileShapedSource {
    keyed: Mutex<BTreeMap<String, CredentialState>>,
    missing_key: Mutex<std::collections::BTreeSet<String>>,
}
impl CredentialSource for FileShapedSource {
    fn known_providers(&self) -> Result<Vec<String>, WireAuthError> {
        let mut ids: Vec<_> = self.keyed.lock().unwrap().keys().cloned().collect();
        ids.extend(self.missing_key.lock().unwrap().iter().cloned());
        ids.sort();
        ids.dedup();
        Ok(ids)
    }
    fn reload(&self, id: &str) -> Result<CredentialState, WireAuthError> {
        if self.missing_key.lock().unwrap().contains(id) {
            return Err(WireAuthError::AuthRequired);
        }
        self.keyed
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(WireAuthError::AuthRequired)
    }
}

async fn models_server(body: String, release: Option<Arc<tokio::sync::Notify>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            let release = release.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 4096];
                let _ = socket.read(&mut buf).await;
                if let Some(release) = release {
                    release.notified().await;
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}/v1")
}

#[tokio::test]
async fn absent_file_id_logs_in_from_current_discovery_missing_key_does_not() {
    let catalog = Arc::new(acp::CatalogAccess::default());
    let source = Arc::new(FileShapedSource {
        keyed: Mutex::new(BTreeMap::new()),
        missing_key: Mutex::new(["alpha".to_string()].into()),
    });
    let auth = ConnectionAuth::new(source, "startup", catalog.clone()).unwrap();
    let url = models_server(r#"{"data":[{"id":"gpt-real"}]}"#.into(), None).await;
    auth.replace_provider("alpha", "chat_completions", &url, vec![])
        .unwrap();
    let missing_key = auth.prepare_login(CONFIGURED_CREDENTIALS).await;
    assert_eq!(missing_key, Err(WireAuthError::AuthRequired));
    assert!(!auth.has_grant("alpha"));

    auth.logout().unwrap();
    let fresh_url = models_server(r#"{"data":[{"id":"gpt-real"}]}"#.into(), None).await;
    auth.replace_provider(
        "fresh",
        "chat_completions",
        &fresh_url,
        vec![("x-api-key".into(), "LIVE".into())],
    )
    .unwrap();
    auth.prepare_login(CONFIGURED_CREDENTIALS)
        .await
        .expect("absent id uses the current discovery");
    auth.commit_login("fresh").unwrap();
    let scope = protocol::ProviderScope::new(ApiBackend::ChatCompletions, "fresh", "gpt-real");
    auth.begin_turn(&scope)
        .expect("discovered model is the permit");

    let held = Arc::new(tokio::sync::Notify::new());
    let slow = models_server(
        r#"{"data":[{"id":"late-model"}]}"#.into(),
        Some(held.clone()),
    )
    .await;
    let late = Arc::new(
        ConnectionAuth::new(
            Arc::new(FileShapedSource {
                keyed: Mutex::new(BTreeMap::new()),
                missing_key: Mutex::new(std::collections::BTreeSet::new()),
            }),
            "startup",
            Arc::new(acp::CatalogAccess::default()),
        )
        .unwrap(),
    );
    late.replace_provider("late", "chat_completions", &slow, vec![])
        .unwrap();
    let auth_late = Arc::clone(&late);
    let task = tokio::spawn(async move { auth_late.prepare_login(CONFIGURED_CREDENTIALS).await });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    late.replace_provider("late", "messages", "https://replaced.example/v1", vec![])
        .unwrap();
    held.notify_waiters();
    let stale = task.await.unwrap();
    assert_eq!(stale, Err(WireAuthError::AuthRequired));
    assert!(!late.has_grant("late"));
}

#[tokio::test]
async fn prepare_login_preserves_source_errors_after_discovery() {
    struct ChangingSource {
        reloads: AtomicUsize,
        after_discovery: AuthError,
    }
    impl CredentialSource for ChangingSource {
        fn reload(&self, id: &str) -> Result<CredentialState, AuthError> {
            if id == "startup" {
                return Err(AuthError::AuthRequired);
            }
            assert_eq!(id, "fresh");
            if self.reloads.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(AuthError::AuthRequired)
            } else {
                Err(self.after_discovery)
            }
        }
    }
    let mut mismatches = Vec::new();
    for error in [AuthError::InvalidConfiguration, AuthError::Unavailable] {
        let source = Arc::new(ChangingSource {
            reloads: AtomicUsize::new(0),
            after_discovery: error,
        });
        let auth = ConnectionAuth::new(
            source.clone(),
            "startup",
            Arc::new(CatalogAccess::default()),
        )
        .unwrap();
        let url = models_server(r#"{"data":[{"id":"discovered-model"}]}"#.into(), None).await;
        auth.replace_provider("fresh", "chat_completions", &url, vec![])
            .unwrap();
        let result = auth.prepare_login(CONFIGURED_CREDENTIALS).await;
        assert_eq!(source.reloads.load(Ordering::SeqCst), 2);
        assert!(!auth.has_any_grant());
        if result != Err(error) {
            mismatches.push(format!("expected {error:?}, got {result:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

struct GatedTerminalHandoff {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl acp::TerminalAuthHandoff for GatedTerminalHandoff {
    fn issue(&self, _: &str, _: acp::ProtocolFlavor) -> Option<Vec<String>> {
        Some(vec![])
    }
    fn claim(
        &self,
        _: &str,
        _: acp::ProtocolFlavor,
    ) -> Result<bool, acp::TerminalAuthHandoffError> {
        self.entered.send(()).unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        Ok(true)
    }
    fn revoke(&self) -> Result<(), acp::TerminalAuthHandoffError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_handoff_cannot_restore_a_concurrent_logout() {
    for flavor in [acp::ProtocolFlavor::V1, acp::ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(flavor).await;
        let source = Arc::new(Source(Mutex::new(BTreeMap::from([(
            "named".into(),
            CredentialState::new("named", vec![config("named")]).unwrap(),
        )]))));
        let gateway = rig.gateway();
        let auth = gateway.install_auth(source, "named").unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        gateway.set_terminal_login_handoff(Arc::new(GatedTerminalHandoff {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        }));
        gateway.set_terminal_login_ready(true);
        let params = match flavor {
            acp::ProtocolFlavor::V1 => {
                serde_json::json!({"protocolVersion":1,"clientCapabilities":{"auth":{"terminal":true}}})
            }
            acp::ProtocolFlavor::V2 => {
                serde_json::json!({"protocolVersion":2,"info":{"name":"race","version":"1"},"capabilities":{"auth":{"terminal":{}}}})
            }
        };
        let initialize = rig.begin_call("initialize", params).await;
        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(std::time::Duration::from_secs(3))
        })
        .await
        .unwrap()
        .expect("handoff claim must pause before logout");
        // Exercise the same connection authority directly: the SDK may serialize
        // wire dispatch while initialize is still waiting for the handoff.
        auth.logout().unwrap();
        release_tx.send(()).unwrap();
        let initialized = rig.wait_id(&initialize).await;
        assert!(initialized.get("result").is_some(), "{initialized}");
        assert!(
            !auth.has_grant("named"),
            "a late handoff restored a revoked connection for {flavor:?}"
        );
        let listed = rig.call("session/list", serde_json::json!({})).await;
        assert_eq!(listed["error"]["code"], -32000, "{listed}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_directory_filters_unauthorized_ids_and_rejects_revoked_inflight_get() {
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls_srv = calls.clone();
    let entered_srv = entered.clone();
    let release_srv = release.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let calls_srv = calls_srv.clone();
            let entered_srv = entered_srv.clone();
            let release_srv = release_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 4096];
                let _ = socket.read(&mut buf).await;
                let call = calls_srv.fetch_add(1, Ordering::SeqCst);
                let body = if call == 0 {
                    r#"{"data":[{"id":"allowed-model","context_window":32000}]}"#
                } else if call == 1 {
                    r#"{"data":[{"id":"allowed-model","context_window":48000},{"id":"unauthorized-model","context_window":999999}]}"#
                } else {
                    entered_srv.notify_one();
                    release_srv.notified().await;
                    r#"{"data":[{"id":"allowed-model","context_window":64000}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let url = format!("http://127.0.0.1:{port}/v1");
    let catalog = Arc::new(CatalogAccess::default());
    let source = Arc::new(FileShapedSource {
        keyed: Mutex::new(BTreeMap::new()),
        missing_key: Mutex::new(std::collections::BTreeSet::new()),
    });
    let auth = Arc::new(ConnectionAuth::new(source, "startup", catalog.clone()).unwrap());
    let ids = auth
        .install_endpoint("fresh", "chat_completions", &url, vec![])
        .await
        .unwrap();
    assert_eq!(ids, vec!["allowed-model"]);
    auth.prepare_login(CONFIGURED_CREDENTIALS).await.unwrap();
    auth.commit_login("fresh").unwrap();

    let scope = ProviderScope::new(ApiBackend::ChatCompletions, "fresh", "allowed-model");
    let before_observed = catalog.snapshot().observed["fresh"];
    let permit = auth.begin_turn(&scope).unwrap();
    let refreshed = auth.refresh_directory(&permit).await.unwrap();
    assert_eq!(
        refreshed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["allowed-model"]
    );
    assert_eq!(refreshed[0].context_window, Some(48_000));
    // Must not rewrite shared connection catalog metadata.
    let after_snapshot = catalog.snapshot();
    assert_eq!(after_snapshot.models["fresh"], vec!["allowed-model"]);
    assert_eq!(
        after_snapshot.windows["fresh"]["allowed-model"].catalog,
        Some(32_000)
    );
    assert_eq!(after_snapshot.observed["fresh"], before_observed);

    // Revoke while refresh_directory GET is in flight.
    let auth_task = auth.clone();
    let handle = tokio::spawn(async move {
        let permit = auth_task.begin_turn(&scope).unwrap();
        auth_task.refresh_directory(&permit).await
    });
    entered.notified().await;
    auth.logout().unwrap();
    release.notify_one();
    let res = handle.await.unwrap();
    assert_eq!(res, Err("authentication required".to_string()));
    assert!(catalog.snapshot().windows.is_empty());
    assert!(catalog.snapshot().observed.is_empty());
    assert!(matches!(
        auth.begin_turn(&ProviderScope::new(
            ApiBackend::ChatCompletions,
            "fresh",
            "allowed-model"
        )),
        Err(SamplingAccessError::AuthRequired)
    ));
}
