use acp::{
    arm_auth_commit_gate, map_wire_api, CatalogAccess, ConnectionAuth, CredentialSource,
    ProviderOverlay, REDACTED_BASE_URL,
};
use protocol::{ApiBackend, ProviderScope};
use std::sync::Arc;
#[test]
fn replace_is_complete_and_disable_uses_the_shared_catalog() {
    let catalog = Arc::new(CatalogAccess::default());
    let overlay = ProviderOverlay::new(catalog.clone());
    overlay
        .replace(
            "named",
            "chat_completions",
            "https://provider.example/v1",
            vec![
                ("authorization".into(), "TOKEN_CANARY".into()),
                ("x-old".into(), "OLD_HEADER_CANARY".into()),
            ],
        )
        .unwrap();
    overlay
        .replace(
            "named",
            "messages",
            "https://second.example/v1",
            vec![("x-new".into(), "NEW_HEADER_CANARY".into())],
        )
        .unwrap();
    let snapshot = catalog.snapshot();
    let selected = &snapshot.overrides["named"];
    assert_eq!(
        selected.headers.pairs(),
        &[("x-new".to_string(), "NEW_HEADER_CANARY".to_string())]
    );
    assert!(!format!("{overlay:?}").contains("CANARY"));
    assert!(!serde_json::to_string(&overlay.public_providers())
        .unwrap()
        .contains("CANARY"));
    overlay.disable("named").unwrap();
    let scope = ProviderScope::new(ApiBackend::Messages, "named", "m");
    assert!(catalog.check_turn(&scope).is_err());
    assert!(overlay.snapshot().disabled.contains("named"));
}
#[test]
fn invalid_values_are_redacted_and_do_not_commit_partial_overrides() {
    let catalog = Arc::new(CatalogAccess::default());
    let overlay = ProviderOverlay::new(catalog.clone());
    for (api, url, headers) in [
        ("CANARY_API", "https://provider.example/v1", vec![]),
        ("messages", "CANARY_URL", vec![]),
        (
            "messages",
            "https://provider.example/v1",
            vec![("x-secret".into(), "CANARY_VALUE\r\n".into())],
        ),
    ] {
        let error = overlay.replace("named", api, url, headers).unwrap_err();
        assert!(!format!("{error:?}: {error}").contains("CANARY"));
        assert!(catalog.snapshot().overrides.is_empty());
    }
}

#[test]
fn duplicate_header_names_do_not_depend_on_map_order() {
    let catalog = Arc::new(CatalogAccess::default());
    let overlay = ProviderOverlay::new(catalog);
    let error = overlay
        .replace(
            "named",
            "messages",
            "https://provider.example/v1",
            vec![
                ("Authorization".into(), "ONE".into()),
                ("authorization".into(), "TWO".into()),
            ],
        )
        .unwrap_err();
    assert!(!format!("{error:?}: {error}").contains("ONE"));
    assert_eq!(
        map_wire_api("openai", Some("responses")).unwrap(),
        "responses"
    );
    assert_eq!(map_wire_api("openai", None).unwrap(), "chat_completions");
    assert_eq!(map_wire_api("anthropic", None).unwrap(), "messages");
    assert!(map_wire_api("azure", None).is_err());
    assert!(map_wire_api("vertex", None).is_err());
    assert!(map_wire_api("bedrock", None).is_err());
    assert!(map_wire_api("custom", None).is_err());
}

use crate::common;

use common::runtime::AcpTestRig;

struct Empty;
impl CredentialSource for Empty {
    fn reload(&self, _: &str) -> Result<acp::CredentialState, acp::AuthError> {
        Err(acp::AuthError::InvalidProvider)
    }
}

#[derive(Clone, Copy)]
enum ChangedBinding {
    Url,
    Headers,
    Encoder,
}

#[derive(Default)]
struct DiscoveryBindingSource(std::sync::Mutex<Option<ChangedBinding>>);

impl CredentialSource for DiscoveryBindingSource {
    fn reload(&self, _: &str) -> Result<acp::CredentialState, acp::AuthError> {
        Err(acp::AuthError::InvalidProvider)
    }

    fn configure_discovered_cache(
        &self,
        provider: &str,
        state: acp::CredentialState,
    ) -> Result<acp::CredentialState, acp::AuthError> {
        let Some(field) = *self.0.lock().unwrap() else {
            return Ok(state);
        };
        let scope = |id| ProviderScope::new(ApiBackend::ChatCompletions, provider, id);
        let first = state.sampler_config(&scope("first"))?;
        let mut second = state.sampler_config(&scope("second"))?;
        match field {
            ChangedBinding::Url => second.base_url = "https://other.invalid/v1".into(),
            ChangedBinding::Headers => second.headers = vec![("x-provider".into(), "other".into())],
            ChangedBinding::Encoder => {
                second.api_backend = ApiBackend::Messages;
                second.provider_scope.backend = ApiBackend::Messages;
            }
        }
        acp::CredentialState::new(provider, vec![first, second])
    }
}

async fn discovery_binding_fixture() -> (
    String,
    Arc<DiscoveryBindingSource>,
    ConnectionAuth,
    Arc<CatalogAccess>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0; 2048];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            let body = r#"{"data":[{"id":"first"},{"id":"second"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let source = Arc::new(DiscoveryBindingSource::default());
    let catalog = Arc::new(CatalogAccess::default());
    let auth = ConnectionAuth::new(source.clone(), "named", catalog.clone()).unwrap();
    auth.install_endpoint("named", "chat_completions", &url, vec![])
        .await
        .unwrap();
    auth.login(acp::CONFIGURED_CREDENTIALS).unwrap();
    (url, source, auth, catalog)
}

#[tokio::test]
async fn discovery_binding_rejected_install_keeps_the_existing_route() {
    use sampler::SamplingAccess;
    let (url, source, auth, catalog) = discovery_binding_fixture().await;
    let scope = ProviderScope::new(ApiBackend::ChatCompletions, "named", "second");
    let generation = auth.generation();
    for field in [
        ChangedBinding::Url,
        ChangedBinding::Headers,
        ChangedBinding::Encoder,
    ] {
        *source.0.lock().unwrap() = Some(field);
        assert_eq!(
            auth.install_endpoint(
                "named",
                "chat_completions",
                &format!("{url}/candidate"),
                vec![],
            )
            .await,
            Err(acp::AuthError::AuthRequired)
        );
        assert_eq!(auth.generation(), generation);
        assert_eq!(catalog.snapshot().overrides["named"].base_url, url);
        assert_eq!(catalog.snapshot().models["named"], ["first", "second"]);
        *source.0.lock().unwrap() = None;
        assert!(auth.begin_turn(&scope).is_ok());
    }
}

#[tokio::test]
async fn discovery_binding_rejected_reuse_cannot_issue_a_permit() {
    use sampler::SamplingAccess;
    let (url, source, auth, catalog) = discovery_binding_fixture().await;
    for field in [
        ChangedBinding::Url,
        ChangedBinding::Headers,
        ChangedBinding::Encoder,
    ] {
        *source.0.lock().unwrap() = None;
        auth.login(acp::CONFIGURED_CREDENTIALS).unwrap();
        *source.0.lock().unwrap() = Some(field);
        // Even the unchanged first model must not receive a grant for this batch.
        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "named", "first");
        assert!(matches!(
            auth.begin_turn(&scope),
            Err(sampler::SamplingAccessError::AuthRequired)
        ));
        assert_eq!(catalog.snapshot().overrides["named"].base_url, url);
    }
}

async fn provider_rig() -> AcpTestRig {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.gateway()
        .install_auth(Arc::new(Empty), "named")
        .unwrap();
    rig.initialize().await;
    rig
}

#[tokio::test]
async fn provider_methods_cover_success_status_params_and_cancel() {
    if crate::run_isolated_child_if_parent(
        "TANDRIO_ISOLATED_ACP_PROVIDER_GATE",
        "providers::provider_methods_cover_success_status_params_and_cancel",
    )
    .await
    {
        return;
    }
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    let early = rig.call("providers/list", serde_json::json!({})).await;
    assert_eq!(early["error"]["code"], -32600, "{early}");
    let mut rig = provider_rig().await;
    let bad = rig
        .call(
            "providers/set",
            serde_json::json!({"providerId":"named","apiType":"azure","baseUrl":"https://provider.example/v1"}),
        )
        .await;
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
    let missing = rig
        .call("providers/set", serde_json::json!({"providerId":""}))
        .await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    let set = rig
        .call(
            "providers/set",
            serde_json::json!({
                "providerId":"named",
                "apiType":"openai",
                "baseUrl":"https://provider.example/v1?route=keep",
                "headers":{"authorization":"SECRET_KEY_CANARY"}
            }),
        )
        .await;
    assert!(set.get("result").is_some(), "{set}");
    let listed = rig.call("providers/list", serde_json::json!({})).await;
    let public_provider_list = listed.to_string();
    assert!(!public_provider_list.contains("SECRET_KEY_CANARY"));
    assert!(public_provider_list.contains(REDACTED_BASE_URL));
    assert!(!public_provider_list.contains("provider.example"));
    let disabled = rig
        .call(
            "providers/disable",
            serde_json::json!({"providerId":"named"}),
        )
        .await;
    assert!(disabled.get("result").is_some(), "{disabled}");
    let after = rig.call("providers/list", serde_json::json!({})).await;
    assert!(
        after["result"]["providers"][0]["current"].is_null(),
        "{after}"
    );
    let gate = arm_auth_commit_gate();
    let id = rig
        .begin_call(
            "providers/set",
            serde_json::json!({
                "providerId":"other",
                "apiType":"anthropic",
                "baseUrl":"https://other.example/v1"
            }),
        )
        .await;
    gate.entered.notified().await;
    rig.notify("$/cancel_request", serde_json::json!({"requestId": id}))
        .await;
    let cancelled = rig.wait_id(&id).await;
    assert_eq!(cancelled["error"]["code"], -32800, "{cancelled}");
    let listed = rig.call("providers/list", serde_json::json!({})).await;
    let ids: Vec<_> = listed["result"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|provider| provider["providerId"].as_str().unwrap_or(""))
        .collect();
    assert!(!ids.contains(&"other"), "{listed}");
    let _ =
        ConnectionAuth::new(Arc::new(Empty), "named", Arc::new(CatalogAccess::default())).unwrap();
}

#[tokio::test]
async fn overlay_and_discovery_over_budget_leave_no_partial_overlay() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let catalog = Arc::new(CatalogAccess::default());
    let auth = ConnectionAuth::new(Arc::new(Empty), "named", catalog.clone()).unwrap();
    auth.bind_content_budget(protocol::ContentBudget::new(4, 32));
    let oversized = auth
        .install_endpoint(
            "named",
            "chat_completions",
            "https://provider.example/v1",
            vec![("authorization".into(), "x".repeat(80))],
        )
        .await;
    assert!(oversized.is_err(), "{oversized:?}");
    assert!(catalog.snapshot().overrides.is_empty());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = vec![0; 2048];
        let _ = socket.read(&mut buf).await;
        let body = format!(r#"{{"data":[{{"id":"{}"}}]}}"#, "m".repeat(400));
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
    });
    let catalog = Arc::new(CatalogAccess::default());
    let auth = ConnectionAuth::new(Arc::new(Empty), "named", catalog.clone()).unwrap();
    auth.bind_content_budget(protocol::ContentBudget::new(8, 120));
    let discovered = auth
        .install_endpoint(
            "fresh",
            "chat_completions",
            &format!("http://127.0.0.1:{port}/v1"),
            vec![],
        )
        .await;
    assert!(discovered.is_err(), "{discovered:?}");
    assert!(
        catalog.snapshot().overrides.is_empty(),
        "a discovery body that does not fit must not keep the overlay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_installs_discovered_models_and_disable_blocks_the_next_turn() {
    use acp::ShellSessionFactory;
    use sampler::{EndpointUpdate, SamplingAccess};
    use shell::RouteSnapshot;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0; 4096];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"data":[{"id":"real-model-id"}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    let url = format!("http://127.0.0.1:{port}/v1");
    let named = {
        let mut config = sampler::SamplerConfig {
            base_url: url.clone(),
            api_key: Some("NAMED_KEY".into()),
            model: "m".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::Bearer,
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
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "named",
                "m",
            ),
        };
        let _ = &mut config;
        acp::CredentialState::new("named", vec![config]).unwrap()
    };
    struct Keyed(Mutex<BTreeMap<String, acp::CredentialState>>);
    impl CredentialSource for Keyed {
        fn reload(&self, id: &str) -> Result<acp::CredentialState, acp::AuthError> {
            self.0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(acp::AuthError::AuthRequired)
        }
        fn configure_discovered_cache(
            &self,
            _: &str,
            mut state: acp::CredentialState,
        ) -> Result<acp::CredentialState, acp::AuthError> {
            state.update_discovered_cache(|_, _, _| {
                Ok((
                    protocol::PromptCacheOverrides {
                        shared_prompt_cache: Some(true),
                        ..Default::default()
                    },
                    protocol::PromptCachePolicy {
                        enabled: false,
                        shared_prompt_cache: true,
                        ..Default::default()
                    },
                ))
            })?;
            Ok(state)
        }
        fn known_providers(&self) -> Result<Vec<String>, acp::AuthError> {
            Ok(self.0.lock().unwrap().keys().cloned().collect())
        }
    }
    let home = tempfile::tempdir().unwrap();
    let route = RouteSnapshot {
        route_name: "named".into(),
        model_id: "m".into(),
        endpoint: EndpointUpdate {
            base_url: url.clone(),
            api_key: Some("NAMED_KEY".into()),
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
    };
    let factory = std::sync::Arc::new(
        ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_route(route)
        .with_max_turns(1),
    );
    let mut rig = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    let auth = rig
        .gateway()
        .install_auth(
            std::sync::Arc::new(Keyed(Mutex::new(BTreeMap::from([("named".into(), named)])))),
            "named",
        )
        .unwrap();
    factory.install_sampling_access(auth.clone());
    rig.initialize().await;
    let logged = rig
        .call(
            "authenticate",
            serde_json::json!({"methodId":"configured_credentials"}),
        )
        .await;
    assert!(logged.get("result").is_some(), "{logged}");
    let session = rig.open_session().await;
    let set = rig
        .call(
            "providers/set",
            serde_json::json!({
                "providerId":"fresh",
                "apiType":"openai",
                "baseUrl": url,
                "headers": {"x-api-key":"FRESH_KEY"}
            }),
        )
        .await;
    assert!(set.get("result").is_some(), "{set}");
    rig.collect().await;
    let traced = rig
        .trace()
        .frames
        .iter()
        .map(|frame| frame.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        traced.contains("real-model-id"),
        "set must install the discovered model through the config FIFO: {traced}"
    );
    assert!(
        auth.has_grant("fresh"),
        "an existing grant extends through authorize_provider"
    );
    assert!(
        auth.begin_turn(&protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "fresh",
            "real-model-id"
        ))
        .is_ok(),
        "the discovered model is authorized without another login"
    );
    let config = rig.gateway().lifecycle().resident_cells()[0]
        .handle()
        .config_snapshot()
        .await
        .unwrap();
    let route = config
        .routes
        .iter()
        .find(|r| r.route_name == "fresh" && r.model_id == "real-model-id")
        .unwrap();
    let permit = auth
        .begin_turn(&protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "fresh",
            "real-model-id",
        ))
        .unwrap();
    assert_eq!(&route.endpoint.prompt_cache, permit.prompt_cache_policy());
    assert_eq!(
        route.endpoint.prompt_cache_overrides.shared_prompt_cache,
        Some(true)
    );
    let before_disable = rig.trace().frames.len();
    let disabled = rig
        .call(
            "providers/disable",
            serde_json::json!({"providerId":"named"}),
        )
        .await;
    assert!(disabled.get("result").is_some(), "{disabled}");
    rig.collect().await;
    let notified = rig.trace().frames[before_disable..]
        .iter()
        .find(|frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update")
        .expect("disable commits through the config FIFO before the next prompt");
    let current = notified["params"]["update"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "model")
        .unwrap()["currentValue"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(current.contains("named"), "{current}");
    assert!(!current.contains("fresh"), "{current}");
    let prompt = rig
        .call(
            "session/prompt",
            serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
    assert_eq!(prompt["error"]["code"], -32000, "{prompt}");
    let model = serde_json::to_string(&("named", "m")).unwrap();
    let switched = rig
        .call(
            "session/set_config_option",
            serde_json::json!({"sessionId":session,"configId":"model","type":"id","value":model}),
        )
        .await;
    assert!(switched.get("error").is_some(), "{switched}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selecting_a_discovered_model_samples_that_provider_and_model() {
    use acp::ShellSessionFactory;
    use sampler::{EndpointUpdate, SamplingAccess};
    use shell::RouteSnapshot;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let posts = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = posts.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let catalog = request.starts_with("GET ");
                if !catalog {
                    recorded.lock().unwrap().push(request);
                }
                let body = if catalog {
                    r#"{"data":[{"id":"real-model-id"}]}"#.to_string()
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n".to_string()
                };
                let content_type = if catalog {
                    "application/json"
                } else {
                    "text/event-stream"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    let url = format!("http://127.0.0.1:{port}/v1");
    let named = acp::CredentialState::new(
        "named",
        vec![sampler::SamplerConfig {
            base_url: url.clone(),
            api_key: Some("NAMED_KEY".into()),
            model: "m".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::Bearer,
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
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "named",
                "m",
            ),
        }],
    )
    .unwrap();
    struct Keyed(Mutex<BTreeMap<String, acp::CredentialState>>);
    impl CredentialSource for Keyed {
        fn reload(&self, id: &str) -> Result<acp::CredentialState, acp::AuthError> {
            self.0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(acp::AuthError::AuthRequired)
        }
        fn known_providers(&self) -> Result<Vec<String>, acp::AuthError> {
            Ok(self.0.lock().unwrap().keys().cloned().collect())
        }
    }
    let home = tempfile::tempdir().unwrap();
    let route = RouteSnapshot {
        route_name: "named".into(),
        model_id: "m".into(),
        endpoint: EndpointUpdate {
            base_url: url.clone(),
            api_key: Some("NAMED_KEY".into()),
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
    };
    let factory = std::sync::Arc::new(
        ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_route(route)
        .with_max_turns(1),
    );
    let mut rig = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    let auth = rig
        .gateway()
        .install_auth(
            std::sync::Arc::new(Keyed(Mutex::new(BTreeMap::from([("named".into(), named)])))),
            "named",
        )
        .unwrap();
    factory.install_sampling_access(auth.clone());
    rig.initialize().await;
    let logged = rig
        .call(
            "authenticate",
            serde_json::json!({"methodId":"configured_credentials"}),
        )
        .await;
    assert!(logged.get("result").is_some(), "{logged}");
    let session = rig.open_session().await;
    let set = rig
        .call(
            "providers/set",
            serde_json::json!({
                "providerId":"fresh",
                "apiType":"openai",
                "baseUrl": url,
                "headers": {}
            }),
        )
        .await;
    assert!(set.get("result").is_some(), "{set}");
    let model = serde_json::to_string(&("fresh", "real-model-id")).unwrap();
    let selected = rig
        .call(
            "session/set_config_option",
            serde_json::json!({"sessionId":session,"configId":"model","type":"id","value":model}),
        )
        .await;
    assert!(selected.get("result").is_some(), "{selected}");
    let prompt = rig
        .call(
            "session/prompt",
            serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
    let bodies = posts.lock().unwrap().clone();
    assert!(
        bodies.iter().any(|body| body.contains("real-model-id")),
        "selecting the discovered model must sample it on provider fresh, not the previous model: prompt={prompt} posts={bodies:?}"
    );
    assert!(
        bodies
            .iter()
            .all(|body| !body.contains("\"model\":\"m\"") && !body.contains("\"model\": \"m\"")),
        "the request must not keep the previous model: {bodies:?}"
    );
    let permit = auth
        .begin_turn(&protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "fresh",
            "real-model-id",
        ))
        .expect("permit stays on the discovered provider");
    assert_eq!(permit.scope().provider_id, "fresh");
    assert_eq!(permit.scope().model, "real-model-id");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauth_set_model_then_authenticate_seeds_window_with_single_get() {
    use sampler::{SamplerConfig, SamplerHandle, SamplingAccess, SamplingAccessError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let get_hits = Arc::new(AtomicUsize::new(0));
    let post_hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let gets = get_hits.clone();
    let posts = post_hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let gets = gets.clone();
            let posts = posts.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 16 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let is_get = req.starts_with("GET ");
                let (content_type, body) = if is_get {
                    gets.fetch_add(1, Ordering::SeqCst);
                    (
                        "application/json",
                        r#"{"data":[{"id":"A"},{"id":"B","context_window":32000}]}"#,
                    )
                } else {
                    posts.fetch_add(1, Ordering::SeqCst);
                    (
                        "text/event-stream",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let url = format!("http://127.0.0.1:{port}/v1");
    let catalog = Arc::new(CatalogAccess::default());
    let auth = Arc::new(ConnectionAuth::new(Arc::new(Empty), "fresh", catalog.clone()).unwrap());
    let ids = auth
        .install_endpoint("fresh", "chat_completions", &url, vec![])
        .await
        .unwrap();
    assert_eq!(ids, vec!["A", "B"]);
    assert_eq!(get_hits.load(Ordering::SeqCst), 1);

    // Redacted session handle starts on A while still unauthenticated, then switches to B.
    let cfg = SamplerConfig {
        base_url: url.clone(),
        api_key: None,
        model: "A".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::None,
        headers: vec![],
        header_values: sampler::HeaderValues::Literal,
        command_cwd: None,
        query_params: vec![],
        context_window: 128_000,
        context_window_overridden: true,
        max_completion_tokens: sampler::DEFAULT_MAX_COMPLETION_TOKENS,
        max_completion_tokens_overridden: false,
        auto_compact_threshold_percent: sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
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
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "fresh", "A"),
    };
    let handle = SamplerHandle::spawn_with_access(cfg, auth.clone());
    handle.update_model("B".into(), None, None).unwrap();
    assert_eq!(handle.known_context_window(), None);
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert_eq!(post_hits.load(Ordering::SeqCst), 0);
    assert_eq!(get_hits.load(Ordering::SeqCst), 1);

    // Authenticate without repeating GET /models; seed must be visible before the first turn.
    let prepared = auth
        .prepare_login(acp::CONFIGURED_CREDENTIALS)
        .await
        .unwrap();
    assert_eq!(prepared, "fresh");
    auth.commit_login(&prepared).unwrap();

    let scope_b = ProviderScope::new(ApiBackend::ChatCompletions, "fresh", "B");
    let seed_first = auth
        .directory_seed(&scope_b)
        .expect("authorized overlay seed after authenticate");
    assert!(seed_first.refresh_allowed);
    assert_eq!(handle.known_context_window(), Some(32_000));
    assert_eq!(handle.known_context_window(), Some(32_000));
    let seed_second = auth.directory_seed(&scope_b).unwrap();
    assert_eq!(seed_second.observed_at, seed_first.observed_at);
    assert_eq!(get_hits.load(Ordering::SeqCst), 1);

    // First turn uses the seeded window and still performs no extra GET /models.
    let permit = handle.begin_turn().unwrap();
    let mut events = handle.subscribe();
    handle
        .submit_with_permit(
            "seeded-turn".into(),
            protocol::ConversationRequest::new(
                permit.replay_scope().clone(),
                vec![protocol::ConversationItem::user("hi")],
                vec![],
            ),
            &permit,
        )
        .unwrap();
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            sampler::SamplingEvent::Completed { .. } => break,
            sampler::SamplingEvent::Error { error, .. } => panic!("turn failed: {error}"),
            _ => {}
        }
    }
    assert_eq!(handle.known_context_window(), Some(32_000));
    assert_eq!(get_hits.load(Ordering::SeqCst), 1);
    assert_eq!(post_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_discovery_disabled_overlay_sends_no_window_get() {
    use sampler::{SamplerConfig, SamplerHandle, SamplingAccess};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let get_hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let gets = get_hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let gets = gets.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 4096];
                let _ = socket.read(&mut buf).await;
                gets.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"data":[{"id":"m"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let url = format!("http://127.0.0.1:{port}/v1");
    struct NoDiscoverySource {
        url: String,
    }
    impl CredentialSource for NoDiscoverySource {
        fn reload(&self, provider: &str) -> Result<acp::CredentialState, acp::AuthError> {
            if provider != "main" {
                return Err(acp::AuthError::InvalidProvider);
            }
            acp::CredentialState::new(
                "main",
                vec![SamplerConfig {
                    base_url: self.url.clone(),
                    api_key: None,
                    model: "m".into(),
                    api_backend: ApiBackend::ChatCompletions,
                    auth_scheme: protocol::AuthScheme::None,
                    headers: vec![],
                    header_values: sampler::HeaderValues::Literal,
                    command_cwd: None,
                    query_params: vec![],
                    context_window: sampler::DEFAULT_CONTEXT_WINDOW,
                    context_window_overridden: false,
                    max_completion_tokens: sampler::DEFAULT_MAX_COMPLETION_TOKENS,
                    max_completion_tokens_overridden: false,
                    auto_compact_threshold_percent: sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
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
                    provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "main", "m"),
                }],
            )
        }
        fn known_providers(&self) -> Result<Vec<String>, acp::AuthError> {
            Ok(vec!["main".into()])
        }
    }

    let catalog = Arc::new(CatalogAccess::default());
    let auth = Arc::new(
        ConnectionAuth::new(
            Arc::new(NoDiscoverySource { url: url.clone() }),
            "main",
            catalog,
        )
        .unwrap(),
    );
    auth.install_endpoint("main", "chat_completions", &url, vec![])
        .await
        .unwrap();
    assert_eq!(get_hits.load(Ordering::SeqCst), 1);
    auth.login_provider(acp::CONFIGURED_CREDENTIALS, "main")
        .unwrap();

    let scope = ProviderScope::new(ApiBackend::ChatCompletions, "main", "m");
    let seed = auth.directory_seed(&scope).expect("seed present");
    assert!(!seed.refresh_allowed);

    let cfg = auth.begin_turn(&scope).unwrap();
    assert_eq!(
        auth.refresh_directory(&cfg).await,
        Err("directory unavailable".to_string())
    );
    let handle = SamplerHandle::spawn_with_access(
        SamplerConfig {
            base_url: url,
            api_key: None,
            model: "m".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: sampler::HeaderValues::Literal,
            command_cwd: None,
            query_params: vec![],
            context_window: sampler::DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: sampler::DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            auto_compact_threshold_percent: sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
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
            provider_scope: scope,
        },
        auth.clone(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(handle.known_context_window(), None);
    assert_eq!(get_hits.load(Ordering::SeqCst), 1);
}
