use std::time::Duration;

use serde_json::{Map, Value};

use crate::client::{apply_auth, apply_headers, endpoint_url, same_origin};
use crate::config::SamplerConfig;

const MODELS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ModelCapabilities {
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
}

#[cfg(test)]
pub(crate) async fn apply_discovered_model_capabilities(config: &mut SamplerConfig) {
    apply_discovered_model_capabilities_with_client(config, &reqwest::Client::new()).await;
}

pub(crate) async fn apply_discovered_model_capabilities_with_client(
    config: &mut SamplerConfig,
    client: &reqwest::Client,
) {
    if !config.model_discovery {
        return;
    }
    if config.context_window_overridden && config.max_completion_tokens_overridden {
        return;
    }

    let Some(capabilities) = fetch_model_capabilities(config, client).await else {
        return;
    };
    if !config.context_window_overridden {
        if let Some(context_window) = capabilities.context_window {
            config.context_window = context_window;
        }
    }
    if !config.max_completion_tokens_overridden {
        if let Some(max_completion_tokens) = capabilities.max_completion_tokens {
            config.max_completion_tokens = max_completion_tokens;
        }
    }
}

async fn fetch_model_capabilities(
    config: &SamplerConfig,
    client: &reqwest::Client,
) -> Option<ModelCapabilities> {
    let (models_base_url, path, inherit_request_config) = match &config.models_url {
        Some(models_url) => {
            let same_origin = match same_origin(&config.base_url, models_url) {
                Ok(same_origin) => same_origin,
                Err(message) => {
                    tracing::debug!(message, "model discovery url invalid");
                    return None;
                }
            };
            (
                models_url.as_str(),
                "",
                same_origin || config.models_inherit_request_config,
            )
        }
        None => (config.base_url.as_str(), "/models", true),
    };
    let query_params = if inherit_request_config {
        config.query_params.as_slice()
    } else {
        &[]
    };
    let url = endpoint_url(models_base_url, path, query_params);
    let url = match url {
        Ok(url) => url,
        Err(message) => {
            tracing::debug!(message, "model discovery url invalid");
            return None;
        }
    };
    let mut builder = client.get(&url).timeout(MODELS_DISCOVERY_TIMEOUT);
    if inherit_request_config {
        builder = match apply_auth(builder, config.auth_scheme, config.api_key.as_deref()) {
            Ok(builder) => builder,
            Err(message) => {
                tracing::debug!(message, "model discovery auth unavailable");
                return None;
            }
        };
        builder = match apply_headers(builder, &config.headers) {
            Ok(builder) => builder,
            Err(message) => {
                tracing::debug!(message, "model discovery headers invalid");
                return None;
            }
        };
    }
    let response = builder.send().await.ok()?;
    if !response.status().is_success() {
        tracing::debug!(status = %response.status(), url, "model discovery unavailable");
        return None;
    }
    let body = response.json::<Value>().await.ok()?;
    parse_model_capabilities(&body, &config.model)
}

fn parse_model_capabilities(body: &Value, model: &str) -> Option<ModelCapabilities> {
    let entries = body.get("data")?.as_array()?;
    let entry = entries.iter().find(|entry| model_matches(entry, model))?;
    let object = entry.as_object()?;
    let metadata = object.get("_meta").and_then(Value::as_object);

    let context_window = first_u64(
        object,
        metadata,
        &[
            "context_window",
            "contextWindow",
            "max_model_len",
            "maxModelLen",
            "totalContextTokens",
        ],
    );
    let max_completion_tokens = first_u64(
        object,
        metadata,
        &[
            "max_completion_tokens",
            "maxCompletionTokens",
            "max_output_tokens",
            "maxOutputTokens",
        ],
    )
    .and_then(|value| u32::try_from(value).ok());

    if context_window.is_none() && max_completion_tokens.is_none() {
        None
    } else {
        Some(ModelCapabilities {
            context_window,
            max_completion_tokens,
        })
    }
}

fn model_matches(entry: &Value, model: &str) -> bool {
    let Some(object) = entry.as_object() else {
        return false;
    };
    let metadata = object.get("_meta").and_then(Value::as_object);
    ["id", "model", "modelId"].into_iter().any(|key| {
        object.get(key).and_then(Value::as_str) == Some(model)
            || metadata.and_then(|metadata| metadata.get(key).and_then(Value::as_str))
                == Some(model)
    })
}

fn first_u64(
    object: &Map<String, Value>,
    metadata: Option<&Map<String, Value>>,
    keys: &[&str],
) -> Option<u64> {
    keys.iter()
        .find_map(|key| get_positive_u64(object, key))
        .or_else(|| {
            metadata
                .and_then(|metadata| keys.iter().find_map(|key| get_positive_u64(metadata, key)))
        })
}

fn get_positive_u64(object: &Map<String, Value>, key: &str) -> Option<u64> {
    let value = object.get(key)?;
    let value = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))?;
    (value > 0).then_some(value)
}

#[cfg(test)]
mod tests {
    use nanobuild_types::{ApiBackend, AuthScheme};
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Match, Request};

    struct HeaderAbsent(&'static str);

    impl Match for HeaderAbsent {
        fn matches(&self, request: &Request) -> bool {
            !request.headers.contains_key(self.0)
        }
    }

    struct QueryParamAbsent(&'static str);

    impl Match for QueryParamAbsent {
        fn matches(&self, request: &Request) -> bool {
            request.url.query_pairs().all(|(name, _)| name != self.0)
        }
    }
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn config(server: &MockServer) -> SamplerConfig {
        SamplerConfig {
            base_url: format!("{}/v1", server.uri()),
            api_key: Some("test-key".into()),
            model: "Qwen/Qwen3-32B".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            query_params: Vec::new(),
            context_window: crate::config::DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: crate::config::DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            auto_compact_threshold_percent: crate::config::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: true,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            provider_scope: crate::derive_provider_scope(
                ApiBackend::ChatCompletions,
                None,
                "Qwen/Qwen3-32B",
                &format!("{}/v1", server.uri()),
            )
            .unwrap(),
        }
    }

    #[test]
    fn parses_vllm_model_card() {
        let body = json!({
            "object": "list",
            "data": [{
                "id": "Qwen/Qwen3-32B",
                "object": "model",
                "max_model_len": 32768
            }]
        });

        assert_eq!(
            parse_model_capabilities(&body, "Qwen/Qwen3-32B"),
            Some(ModelCapabilities {
                context_window: Some(32_768),
                max_completion_tokens: None,
            })
        );
    }

    #[test]
    fn parses_grok_build_style_model_card() {
        let body = json!({
            "data": [{
                "id": "catalog-entry-1",
                "model": "grok-4",
                "contextWindow": 256000,
                "maxCompletionTokens": 16384
            }]
        });

        assert_eq!(
            parse_model_capabilities(&body, "grok-4"),
            Some(ModelCapabilities {
                context_window: Some(256_000),
                max_completion_tokens: Some(16_384),
            })
        );
    }

    #[test]
    fn parses_nested_and_snake_case_metadata() {
        let body = json!({
            "data": [{
                "modelId": "proxy-model",
                "_meta": {
                    "context_window": "131072",
                    "max_output_tokens": 4096
                }
            }]
        });

        assert_eq!(
            parse_model_capabilities(&body, "proxy-model"),
            Some(ModelCapabilities {
                context_window: Some(131_072),
                max_completion_tokens: Some(4_096),
            })
        );
    }

    #[test]
    fn ignores_non_matching_or_capability_free_entries() {
        let body = json!({
            "data": [
                {"id": "other", "max_model_len": 32768},
                {"id": "target", "object": "model"}
            ]
        });

        assert_eq!(parse_model_capabilities(&body, "target"), None);
        assert_eq!(parse_model_capabilities(&body, "missing"), None);
    }

    #[tokio::test]
    async fn discovers_capabilities_from_authenticated_models_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 32768,
                    "max_output_tokens": 4096
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = config(&server);
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 32_768);
        assert_eq!(config.max_completion_tokens, 4_096);
    }

    #[tokio::test]
    async fn sampler_spawn_returns_before_slow_model_discovery() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"data": []})),
            )
            .mount(&server)
            .await;

        let started = std::time::Instant::now();
        let _handle = crate::SamplerHandle::spawn(config(&server));

        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[tokio::test]
    async fn cancel_is_reported_while_model_discovery_is_still_pending() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"data": []})),
            )
            .mount(&server)
            .await;

        let handle = crate::SamplerHandle::spawn(config(&server));
        let mut events = handle.subscribe();
        handle.submit(
            "cancel-during-discovery".into(),
            nanobuild_types::ConversationRequest::new(
                nanobuild_types::ProviderScope::new(
                    nanobuild_types::ApiBackend::ChatCompletions,
                    "test",
                    "Qwen/Qwen3-32B",
                ),
                vec![nanobuild_types::ConversationItem::user("hi")],
                vec![],
            ),
        );
        handle.cancel("cancel-during-discovery");

        let event = tokio::time::timeout(Duration::from_millis(250), events.recv())
            .await
            .expect("cancel must not wait for model discovery")
            .unwrap();
        assert!(matches!(
            event,
            crate::SamplingEvent::Error {
                request_id,
                error: crate::SamplingError::Cancelled,
            } if request_id == "cancel-during-discovery"
        ));
    }

    #[tokio::test]
    async fn sampler_runtime_is_updated_after_background_discovery() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 4096
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let handle = crate::SamplerHandle::spawn(config(&server));
        tokio::time::timeout(Duration::from_secs(1), async {
            while handle.context_window() != 4_096 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("model discovery must update the sampler runtime");

        assert_eq!(handle.context_window(), 4_096);
        assert_eq!(
            handle.max_completion_tokens(),
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );
    }

    #[tokio::test]
    async fn explicit_values_win_over_discovered_capabilities() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 32768,
                    "max_output_tokens": 4096
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = config(&server);
        config.context_window = 64_000;
        config.context_window_overridden = true;
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 64_000);
        assert_eq!(config.max_completion_tokens, 4_096);
    }

    #[tokio::test]
    async fn explicit_max_completion_tokens_wins_over_discovery() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 32768,
                    "max_output_tokens": 4096
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = config(&server);
        config.max_completion_tokens = 2_048;
        config.max_completion_tokens_overridden = true;
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 32_768);
        assert_eq!(config.max_completion_tokens, 2_048);
    }

    #[tokio::test]
    async fn unavailable_models_endpoint_keeps_defaults() {
        let server = MockServer::start().await;
        let mut config = config(&server);

        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, crate::config::DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            config.max_completion_tokens,
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );
    }

    #[tokio::test]
    async fn discovery_disabled_makes_no_models_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(0)
            .mount(&server)
            .await;

        let mut config = config(&server);
        config.model_discovery = false;
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, crate::config::DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            config.max_completion_tokens,
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );
    }

    #[tokio::test]
    async fn models_url_override_points_discovery_at_separate_catalog() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/catalog"))
            .and(query_param("api-version", "preview"))
            .and(header("authorization", "Bearer test-key"))
            .and(header("x-tenant", "acme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 131072}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = config(&server);
        config.models_url = Some(format!("{}/catalog", server.uri()));
        config.query_params = vec![("api-version".to_string(), "preview".to_string())];
        config.headers = vec![("x-tenant".to_string(), "acme".to_string())];
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 131_072);
    }

    #[tokio::test]
    async fn cross_origin_models_url_does_not_receive_inference_secrets_by_default() {
        let inference = MockServer::start().await;
        let catalog = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/catalog"))
            .and(query_param("catalog-version", "1"))
            .and(QueryParamAbsent("api-token"))
            .and(HeaderAbsent("authorization"))
            .and(HeaderAbsent("x-api-key"))
            .and(HeaderAbsent("x-tenant"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 65536}]
            })))
            .expect(1)
            .mount(&catalog)
            .await;

        let mut config = config(&inference);
        config.models_url = Some(format!("{}/catalog?catalog-version=1", catalog.uri()));
        config.query_params = vec![("api-token".to_string(), "secret".to_string())];
        config.headers = vec![("x-tenant".to_string(), "secret".to_string())];
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 65_536);
    }

    #[tokio::test]
    async fn cross_origin_models_url_can_explicitly_inherit_request_config() {
        let inference = MockServer::start().await;
        let catalog = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/catalog"))
            .and(query_param("api-version", "preview"))
            .and(header("authorization", "Bearer test-key"))
            .and(header("x-tenant", "acme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 65536}]
            })))
            .expect(1)
            .mount(&catalog)
            .await;

        let mut config = config(&inference);
        config.models_url = Some(format!("{}/catalog", catalog.uri()));
        config.query_params = vec![("api-version".to_string(), "preview".to_string())];
        config.headers = vec![("x-tenant".to_string(), "acme".to_string())];
        config.models_inherit_request_config = true;
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 65_536);
    }

    #[tokio::test]
    async fn unauthenticated_discovery_sends_no_auth_headers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(HeaderAbsent("authorization"))
            .and(HeaderAbsent("x-api-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 4096}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = config(&server);
        config.api_key = None;
        config.auth_scheme = AuthScheme::None;
        apply_discovered_model_capabilities(&mut config).await;

        assert_eq!(config.context_window, 4_096);
    }

    #[tokio::test]
    async fn update_model_during_discovery_is_not_reverted_by_startup_discovery() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(150))
                    .set_body_json(json!({
                        "data": [{
                            "id": "Qwen/Qwen3-32B",
                            "max_model_len": 32768,
                            "max_output_tokens": 4096
                        }]
                    })),
            )
            .mount(&server)
            .await;

        let handle = crate::SamplerHandle::spawn(config(&server));
        handle.update_model("switched-model".into(), Some(12_345), Some(99));

        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.context_window() != 12_345 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending UpdateModel should apply after discovery");

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(handle.context_window(), 12_345);
        assert_eq!(handle.max_completion_tokens(), 99);
    }

    #[tokio::test]
    async fn update_model_after_discovery_overrides_runtime_windows() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 32768,
                    "max_output_tokens": 4096
                }]
            })))
            .mount(&server)
            .await;

        let handle = crate::SamplerHandle::spawn(config(&server));
        tokio::time::timeout(Duration::from_secs(1), async {
            while handle.context_window() != 32_768 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("model discovery must update the sampler runtime");

        handle.update_model("switched-model".into(), Some(11_111), Some(22));
        tokio::time::timeout(Duration::from_secs(1), async {
            while handle.context_window() != 11_111 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("UpdateModel should update runtime windows");
        assert_eq!(handle.max_completion_tokens(), 22);
    }
}
