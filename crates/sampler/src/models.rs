use std::time::Duration;

use serde_json::{Map, Value};

use crate::client::{
    apply_auth, apply_headers, endpoint_url, execute_tracked, same_origin, RedirectOutcome,
    RedirectScope, SamplingHttpClient,
};
use crate::config::SamplerConfig;
use crate::headers::{resolve_request_headers, resolve_request_headers_in_dir, HeaderValues};
use crate::redact::ErrorRedactor;

const MODELS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ModelCapabilities {
    pub(crate) context_window: Option<u64>,
    pub(crate) max_completion_tokens: Option<u32>,
    pub(crate) supports_parallel_tool_calls: Option<bool>,
}

#[cfg(test)]
pub(crate) async fn apply_discovered_model_capabilities(
    config: &mut SamplerConfig,
) -> ModelCapabilities {
    apply_discovered_model_capabilities_with_client(config, &crate::client::sampling_client()).await
}

pub(crate) async fn apply_discovered_model_capabilities_with_client(
    config: &mut SamplerConfig,
    client: &SamplingHttpClient,
) -> ModelCapabilities {
    if !config.model_discovery {
        return ModelCapabilities::default();
    }
    if config.context_window_overridden
        && config.max_completion_tokens_overridden
        && config.parallel_tool_calls_overridden
    {
        return ModelCapabilities::default();
    }

    let Some(capabilities) = fetch_model_capabilities(config, client).await else {
        return ModelCapabilities::default();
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
    if !config.parallel_tool_calls_overridden {
        if let Some(parallel) = capabilities.supports_parallel_tool_calls {
            config.parallel_tool_calls = Some(parallel);
        }
    }
    capabilities
}

async fn fetch_model_capabilities(
    config: &SamplerConfig,
    client: &SamplingHttpClient,
) -> Option<ModelCapabilities> {
    let mut redactor = ErrorRedactor::from_config_for_request(config);
    let (models_base_url, path, inherit_request_config) = match &config.models_url {
        Some(models_url) => {
            let same_origin = match same_origin(&config.base_url, models_url) {
                Ok(same_origin) => same_origin,
                Err(message) => {
                    let message = redactor.text(&message);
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
            let message = redactor.text(&message);
            tracing::debug!(message, "model discovery url invalid");
            return None;
        }
    };
    let mut builder = client.get(&url).timeout(MODELS_DISCOVERY_TIMEOUT);
    let mut same_origin_only = false;
    if inherit_request_config {
        let resolved = resolve_request_headers_in_dir(
            &config.headers,
            config.header_values,
            config.command_cwd.as_deref(),
        )
        .await;
        redactor.add_resolved_headers(&resolved);
        same_origin_only = resolved.requires_same_origin_redirect()
            || crate::client::auth_requires_same_origin_redirect(
                config.auth_scheme,
                config.api_key.as_deref(),
            );
        if same_origin_only && !client.tracks_redirects() {
            tracing::debug!("model discovery dynamic headers require redirect-tracking client");
            return None;
        }
        builder = match apply_auth(builder, config.auth_scheme, config.api_key.as_deref()) {
            Ok(builder) => builder,
            Err(message) => {
                let message = redactor.text(&message);
                tracing::debug!(message, "model discovery auth unavailable");
                return None;
            }
        };
        builder = match apply_headers(builder, &resolved.pairs) {
            Ok(builder) => builder,
            Err(message) => {
                let message = redactor.text(&message);
                tracing::debug!(message, "model discovery headers invalid");
                return None;
            }
        };
    }
    let http = match builder.build() {
        Ok(http) => http,
        Err(error) => {
            let error = redactor.text(&error.without_url().to_string());
            tracing::debug!(%error, "model discovery request invalid");
            return None;
        }
    };
    let Ok((response, redirect)) =
        execute_tracked(client, http, RedirectScope::for_request(same_origin_only)).await
    else {
        return None;
    };
    if redirect == RedirectOutcome::Blocked {
        tracing::debug!(
            status = %response.status(),
            "model discovery cross-origin redirect blocked"
        );
        return None;
    }
    if !response.status().is_success() {
        tracing::debug!(status = %response.status(), "model discovery unavailable");
        return None;
    }
    if response
        .content_length()
        .is_some_and(|len| len > DISCOVERY_BODY_LIMIT as u64)
    {
        tracing::debug!("model discovery response exceeds metadata budget");
        return None;
    }
    let mut body_bytes = Vec::new();
    let mut stream = response.bytes_stream();
    use futures::StreamExt;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return None;
        };
        if body_bytes.len().saturating_add(chunk.len()) > DISCOVERY_BODY_LIMIT {
            tracing::debug!("model discovery response exceeds metadata budget");
            return None;
        }
        body_bytes.extend_from_slice(&chunk);
    }
    let body = serde_json::from_slice::<Value>(&body_bytes).ok()?;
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

    let supports_parallel_tool_calls = first_bool(
        object,
        metadata,
        &[
            "supports_parallel_tool_calls",
            "supportsParallelToolCalls",
            "parallel_tool_calls",
            "parallelToolCalls",
        ],
    );

    if context_window.is_none()
        && max_completion_tokens.is_none()
        && supports_parallel_tool_calls.is_none()
    {
        None
    } else {
        Some(ModelCapabilities {
            context_window,
            max_completion_tokens,
            supports_parallel_tool_calls,
        })
    }
}

fn first_bool(
    object: &Map<String, Value>,
    metadata: Option<&Map<String, Value>>,
    keys: &[&str],
) -> Option<bool> {
    keys.iter()
        .find_map(|key| get_bool(object, key))
        .or_else(|| {
            metadata.and_then(|metadata| keys.iter().find_map(|key| get_bool(metadata, key)))
        })
}

fn get_bool(object: &Map<String, Value>, key: &str) -> Option<bool> {
    let value = object.get(key)?;
    value.as_bool().or_else(|| {
        value
            .as_str()
            .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            })
    })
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

/// Standard catalog discovery. No vendor headers and no redirects.
#[derive(Clone)]
pub struct DiscoveryRequest {
    pub base_url: String,
    pub headers: Vec<(String, String)>,
    /// Called with each response chunk before those bytes are retained.
    /// `false` rejects the body. `None` only applies the metadata cap.
    pub admit: Option<std::sync::Arc<dyn Fn(usize) -> bool + Send + Sync>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
}

const DISCOVERY_BODY_LIMIT: usize = 4 * 1024 * 1024;

pub async fn discover_standard_models(
    request: &DiscoveryRequest,
) -> Result<Vec<DiscoveredModel>, String> {
    let url = endpoint_url(&request.base_url, "/models", &[])?;
    let resolved = resolve_request_headers(&request.headers, HeaderValues::Literal).await;
    let client = reqwest::Client::builder()
        .user_agent(crate::DEFAULT_USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(MODELS_DISCOVERY_TIMEOUT)
        .build()
        .map_err(|_| "discovery client unavailable".to_string())?;
    let builder = apply_headers(client.get(&url), &resolved.pairs)?;
    let http = builder
        .build()
        .map_err(|_| "discovery request failed".to_string())?;
    let response = client
        .execute(http)
        .await
        .map_err(|_| "discovery request failed".to_string())?;
    if !response.status().is_success() {
        return Err("discovery request failed".into());
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    use futures::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "discovery request failed".to_string())?;
        if let Some(admit) = &request.admit {
            if !admit(chunk.len()) {
                return Err("content budget exceeded".into());
            }
        }
        if body.len().saturating_add(chunk.len()) > DISCOVERY_BODY_LIMIT {
            return Err("discovery response exceeds metadata budget".into());
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: Value =
        serde_json::from_slice(&body).map_err(|_| "malformed catalog".to_string())?;
    parse_standard_catalog(&parsed)
}

fn parse_standard_catalog(body: &Value) -> Result<Vec<DiscoveredModel>, String> {
    let entries = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "malformed catalog".to_string())?;
    if entries.is_empty() {
        return Err("empty catalog".into());
    }
    let mut models = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            return Err("empty model id".into());
        }
        if !seen.insert(id.clone()) {
            return Err("duplicate model id".into());
        }
        let capabilities = parse_model_capabilities(body, &id).unwrap_or_default();
        models.push(DiscoveredModel {
            id,
            context_window: capabilities.context_window,
            max_completion_tokens: capabilities.max_completion_tokens,
        });
    }
    Ok(models)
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
    use protocol::{ApiBackend, AuthScheme};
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
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: crate::config::DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: crate::config::DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: crate::config::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: true,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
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
                supports_parallel_tool_calls: None,
            })
        );
    }

    #[test]
    fn parses_camel_case_model_card() {
        let body = json!({
            "data": [{
                "id": "catalog-entry-1",
                "model": "gpt-5",
                "contextWindow": 256000,
                "maxCompletionTokens": 16384
            }]
        });

        assert_eq!(
            parse_model_capabilities(&body, "gpt-5"),
            Some(ModelCapabilities {
                context_window: Some(256_000),
                max_completion_tokens: Some(16_384),
                supports_parallel_tool_calls: None,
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
                supports_parallel_tool_calls: None,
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
            protocol::ConversationRequest::new(
                protocol::ProviderScope::new(
                    protocol::ApiBackend::ChatCompletions,
                    "test",
                    "Qwen/Qwen3-32B",
                ),
                vec![protocol::ConversationItem::user("hi")],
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        handle
            .update_model("switched-model".into(), Some(12_345), Some(99))
            .expect("update model");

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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

        handle
            .update_model("switched-model".into(), Some(11_111), Some(22))
            .expect("update model");
        tokio::time::timeout(Duration::from_secs(1), async {
            while handle.context_window() != 11_111 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("UpdateModel should update runtime windows");
        assert_eq!(handle.max_completion_tokens(), 22);
    }

    fn endpoint_for(config: &SamplerConfig) -> crate::EndpointUpdate {
        crate::EndpointUpdate::from_config(config)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn endpoint_update_one_override_still_fills_the_other_window() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 99_999,
                    "max_output_tokens": 4_096
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut initial = config(&server);
        initial.model_discovery = false;
        let handle = crate::SamplerHandle::spawn(initial.clone());
        let mut update = endpoint_for(&initial);
        update.context_window = 64_000;
        update.context_window_overridden = true;
        update.max_completion_tokens = crate::config::DEFAULT_MAX_COMPLETION_TOKENS;
        update.max_completion_tokens_overridden = false;
        update.model_discovery = true;
        handle
            .update_endpoint(update)
            .expect("endpoint update applies");

        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.max_completion_tokens() != 4_096 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("discovery fills the non-overridden max completion window");
        assert_eq!(handle.context_window(), 64_000);
        assert_eq!(handle.max_completion_tokens(), 4_096);
        assert_eq!(*handle.model_windows().borrow(), (64_000, 4_096));
        let endpoint = handle.current_endpoint();
        assert_eq!(endpoint.context_window, 64_000);
        assert!(endpoint.context_window_overridden);
        assert_eq!(
            endpoint.max_completion_tokens,
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );
        assert!(!endpoint.max_completion_tokens_overridden);
        assert!(endpoint.accepts_images);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn endpoint_update_clears_previous_model_window() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(300))
                    .set_body_json(json!({
                        "data": [{
                            "id": "next-model",
                            "max_model_len": 77_777
                        }]
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut initial = config(&server);
        initial.model_discovery = false;
        initial.context_window = 12_345;
        initial.context_window_overridden = true;
        let handle = crate::SamplerHandle::spawn(initial.clone());

        let mut previous = endpoint_for(&initial);
        previous.model_discovery = false;
        previous.max_completion_tokens_overridden = true;
        handle
            .update_endpoint(previous)
            .expect("previous endpoint applies");
        assert_eq!(handle.context_window(), 12_345);

        let mut next = endpoint_for(&initial);
        next.model = "next-model".into();
        next.context_window = crate::config::DEFAULT_CONTEXT_WINDOW;
        next.context_window_overridden = false;
        next.max_completion_tokens = 99;
        next.max_completion_tokens_overridden = true;
        next.model_discovery = true;
        handle
            .update_endpoint(next)
            .expect("omitted window clears the previous model window");
        assert_eq!(
            handle.context_window(),
            crate::config::DEFAULT_CONTEXT_WINDOW
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.context_window() != 77_777 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleared context_window stays discoverable");
        assert_eq!(handle.max_completion_tokens(), 99);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_provider_discovery_does_not_change_the_other_providers_window() {
        let server_a = MockServer::start().await;
        let server_b = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_json(json!({
                        "data": [{
                            "id": "Qwen/Qwen3-32B",
                            "max_model_len": 111_000,
                            "max_output_tokens": 111
                        }]
                    })),
            )
            .expect(1)
            .mount(&server_a)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 222_000,
                    "max_output_tokens": 222
                }]
            })))
            .expect(1)
            .mount(&server_b)
            .await;

        let initial = config(&server_a);
        let handle = crate::SamplerHandle::spawn(initial.clone());
        let mut update = endpoint_for(&initial);
        update.base_url = format!("{}/v1", server_b.uri());
        update.context_window = crate::config::DEFAULT_CONTEXT_WINDOW;
        update.max_completion_tokens = crate::config::DEFAULT_MAX_COMPLETION_TOKENS;
        update.context_window_overridden = false;
        update.max_completion_tokens_overridden = false;
        update.model_discovery = true;
        update.models_inherit_request_config = false;
        update.accepts_images = false;
        handle
            .update_endpoint(update)
            .expect("provider switch applies");

        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.context_window() != 222_000 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("provider B discovers its own window");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(handle.context_window(), 222_000);
        assert_eq!(handle.max_completion_tokens(), 222);
        assert_eq!(*handle.model_windows().borrow(), (222_000, 222));
        assert!(!handle.current_endpoint().accepts_images);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn endpoint_update_reject_keeps_previous_window() {
        let server = MockServer::start().await;
        let mut initial = config(&server);
        initial.model_discovery = false;
        initial.context_window = 12_345;
        initial.context_window_overridden = true;
        let handle = crate::SamplerHandle::spawn(initial.clone());
        let mut applied = endpoint_for(&initial);
        applied.model_discovery = false;
        handle
            .update_endpoint(applied)
            .expect("valid endpoint applies");
        assert_eq!(handle.context_window(), 12_345);

        let mut rejected = endpoint_for(&initial);
        rejected.base_url = "not a url".into();
        rejected.context_window = 99;
        rejected.model_discovery = false;
        let err = handle.update_endpoint(rejected).unwrap_err();
        assert!(!err.contains("not a url"));
        assert_eq!(handle.context_window(), 12_345);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn endpoint_update_on_current_thread_rejects_before_the_endpoint_changes() {
        let server = MockServer::start().await;
        let mut initial = config(&server);
        initial.model_discovery = false;
        initial.context_window = 12_345;
        initial.context_window_overridden = true;
        let handle = crate::SamplerHandle::spawn(initial.clone());

        let mut update = endpoint_for(&initial);
        update.model = "other-model".into();
        update.context_window = 99;
        update.context_window_overridden = true;
        update.max_completion_tokens = 7;
        update.max_completion_tokens_overridden = true;
        update.model_discovery = false;
        let err = handle.update_endpoint(update).unwrap_err();
        assert!(
            err.contains("multi-thread"),
            "current-thread update must fail before apply, got {err}"
        );
        assert_eq!(handle.context_window(), 12_345);
        assert_eq!(
            handle.max_completion_tokens(),
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );

        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(handle.context_window(), 12_345);
        assert_eq!(
            handle.max_completion_tokens(),
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );

        let model_err = handle
            .update_model("other-model".into(), Some(77), Some(8))
            .unwrap_err();
        assert!(model_err.contains("multi-thread"));
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(handle.context_window(), 12_345);
        assert_eq!(
            handle.max_completion_tokens(),
            crate::config::DEFAULT_MAX_COMPLETION_TOKENS
        );
    }

    #[test]
    fn parses_supports_parallel_tool_calls_keys() {
        for key in [
            "supports_parallel_tool_calls",
            "supportsParallelToolCalls",
            "parallel_tool_calls",
            "parallelToolCalls",
        ] {
            let body = json!({
                "data": [{
                    "id": "model-1",
                    key: false
                }]
            });
            assert_eq!(
                parse_model_capabilities(&body, "model-1"),
                Some(ModelCapabilities {
                    context_window: None,
                    max_completion_tokens: None,
                    supports_parallel_tool_calls: Some(false),
                })
            );
            let body_true = json!({
                "data": [{
                    "id": "model-1",
                    key: true
                }]
            });
            assert_eq!(
                parse_model_capabilities(&body_true, "model-1"),
                Some(ModelCapabilities {
                    context_window: None,
                    max_completion_tokens: None,
                    supports_parallel_tool_calls: Some(true),
                })
            );
        }
    }

    #[tokio::test]
    async fn discovery_parses_supports_parallel_tool_calls() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "context_window": 128000,
                    "supports_parallel_tool_calls": false
                }]
            })))
            .mount(&server)
            .await;

        let cfg = config(&server);
        let caps = fetch_model_capabilities(&cfg, &crate::client::sampling_client())
            .await
            .expect("capabilities");
        assert_eq!(caps.supports_parallel_tool_calls, Some(false));
    }

    #[tokio::test]
    async fn discovery_applies_supports_parallel_tool_calls() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "supports_parallel_tool_calls": false
                }]
            })))
            .mount(&server)
            .await;

        let mut cfg = config(&server);
        assert_eq!(cfg.parallel_tool_calls, None);

        apply_discovered_model_capabilities(&mut cfg).await;
        assert_eq!(cfg.parallel_tool_calls, Some(false));
    }

    #[tokio::test]
    async fn config_override_preempts_discovered_parallel_tool_calls() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "supports_parallel_tool_calls": false
                }]
            })))
            .mount(&server)
            .await;

        let mut cfg = config(&server).with_parallel_tool_calls(Some(true));
        assert_eq!(cfg.parallel_tool_calls, Some(true));
        assert!(cfg.parallel_tool_calls_overridden);

        apply_discovered_model_capabilities(&mut cfg).await;
        assert_eq!(cfg.parallel_tool_calls, Some(true));
    }

    struct ModelsEnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ModelsEnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for ModelsEnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[cfg(unix)]
    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    fn counter_cmd(count_file: &std::path::Path, body: &str) -> String {
        format!(
            "!printf 'x\\n' >> {}; {}",
            sh_quote(&count_file.to_string_lossy()),
            body
        )
    }

    #[cfg(unix)]
    fn runs(count_file: &std::path::Path) -> usize {
        match std::fs::read_to_string(count_file) {
            Ok(content) => content.lines().count(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => panic!("failed to read count file {}: {err}", count_file.display()),
        }
    }

    #[tokio::test]
    async fn headers_configured_discovery_sends_default_ua_and_respects_inheritance_isolation() {
        // 1. Default /models sends default User-Agent.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("user-agent", crate::DEFAULT_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 32768}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut cfg = config(&server);
        apply_discovered_model_capabilities(&mut cfg).await;
        assert_eq!(cfg.context_window, 32_768);

        // 2. Cross-origin isolated discovery sends default UA and skips header evaluation.
        let inference = MockServer::start().await;
        let catalog = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("discovery_count");
        #[cfg(unix)]
        let cmd = counter_cmd(&count_file, "echo secret");
        #[cfg(not(unix))]
        let cmd = "!echo secret".to_string();

        Mock::given(method("GET"))
            .and(path("/catalog"))
            .and(header("user-agent", crate::DEFAULT_USER_AGENT))
            .and(HeaderAbsent("x-cmd"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 65536}]
            })))
            .expect(1)
            .mount(&catalog)
            .await;
        let mut iso = config(&inference);
        iso.models_url = Some(format!("{}/catalog", catalog.uri()));
        iso.models_inherit_request_config = false;
        iso.header_values = crate::headers::HeaderValues::Config;
        iso.headers = vec![
            ("User-Agent".into(), "ignored-ua/1".into()),
            ("X-Cmd".into(), cmd),
        ];
        apply_discovered_model_capabilities(&mut iso).await;
        assert_eq!(iso.context_window, 65_536);
        #[cfg(unix)]
        assert_eq!(runs(&count_file), 0);

        // 3. Explicit cross-origin inheritance allows configured UA override.
        let _env = ModelsEnvGuard::set("TANDRIO_HV_MODELS_UA", "custom-discovery/2.0");
        let inh_catalog = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/catalog"))
            .and(header("user-agent", "custom-discovery/2.0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 98304}]
            })))
            .expect(1)
            .mount(&inh_catalog)
            .await;
        let mut inh = config(&inference);
        inh.models_url = Some(format!("{}/catalog", inh_catalog.uri()));
        inh.models_inherit_request_config = true;
        inh.header_values = crate::headers::HeaderValues::Config;
        inh.headers = vec![("uSeR-AgEnT".into(), "$TANDRIO_HV_MODELS_UA".into())];
        apply_discovered_model_capabilities(&mut inh).await;
        assert_eq!(inh.context_window, 98_304);
    }

    #[tokio::test]
    async fn headers_configured_discovery_dynamic_redirect_stays_on_origin() {
        let _env = ModelsEnvGuard::set("TANDRIO_HV_MODELS_REDIRECT", "models-dyn-secret");
        let origin = MockServer::start().await;
        let other = MockServer::start().await;

        // 1. Cross-origin redirect with dynamic header stops at origin and keeps fallback windows.
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-dyn", "models-dyn-secret"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/catalog", other.uri()).as_str()),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&origin)
            .await;
        let mut cross = config(&origin);
        cross.context_window = 11_111;
        cross.max_completion_tokens = 2_222;
        cross.header_values = crate::headers::HeaderValues::Config;
        cross.headers = vec![("X-Dyn".into(), "$TANDRIO_HV_MODELS_REDIRECT".into())];
        apply_discovered_model_capabilities(&mut cross).await;
        assert_eq!(cross.context_window, 11_111);
        assert_eq!(cross.max_completion_tokens, 2_222);
        assert!(other.received_requests().await.unwrap().is_empty());

        // 2. Same-origin redirect follows with dynamic header and updates windows.
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/catalog"))
            .expect(1)
            .mount(&origin)
            .await;
        Mock::given(method("GET"))
            .and(path("/catalog"))
            .and(header("x-dyn", "models-dyn-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "Qwen/Qwen3-32B",
                    "max_model_len": 77_777,
                    "max_output_tokens": 3_333
                }]
            })))
            .expect(1)
            .mount(&origin)
            .await;
        let mut same = config(&origin);
        same.context_window = 11_111;
        same.max_completion_tokens = 2_222;
        same.header_values = crate::headers::HeaderValues::Config;
        same.headers = vec![("X-Dyn".into(), "$TANDRIO_HV_MODELS_REDIRECT".into())];
        apply_discovered_model_capabilities(&mut same).await;
        assert_eq!(same.context_window, 77_777);
        assert_eq!(same.max_completion_tokens, 3_333);
        assert!(other.received_requests().await.unwrap().is_empty());

        // 3. Invalid dynamic header falls back to existing windows without sending HTTP.
        let _bad_env = ModelsEnvGuard::set("TANDRIO_HV_MODELS_BAD", "bad\nval");
        let invalid_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&invalid_srv)
            .await;
        let mut invalid = config(&invalid_srv);
        invalid.context_window = 11_111;
        invalid.max_completion_tokens = 2_222;
        invalid.header_values = crate::headers::HeaderValues::Config;
        invalid.headers = vec![("X-Bad".into(), "$TANDRIO_HV_MODELS_BAD".into())];
        apply_discovered_model_capabilities(&mut invalid).await;
        assert_eq!(invalid.context_window, 11_111);
        assert_eq!(invalid.max_completion_tokens, 2_222);
    }

    #[tokio::test]
    async fn headers_standard_discovery_sends_ua_and_blocks_redirects() {
        let _env = ModelsEnvGuard::set("TANDRIO_HV_STD_UNUSED", "should-not-expand");

        // 1. Default UA when none configured.
        let default_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("user-agent", crate::DEFAULT_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "m1"}]
            })))
            .expect(1)
            .mount(&default_srv)
            .await;
        let models = discover_standard_models(&DiscoveryRequest {
            base_url: default_srv.uri(),
            headers: vec![],
            admit: None,
        })
        .await
        .unwrap();
        assert_eq!(models.len(), 1);

        // 2. Explicit UA wins and values stay Literal.
        let explicit_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("user-agent", "std-custom/1.0"))
            .and(header("x-lit", "TANDRIO_HV_STD_UNUSED"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "m2"}]
            })))
            .expect(1)
            .mount(&explicit_srv)
            .await;
        let models = discover_standard_models(&DiscoveryRequest {
            base_url: explicit_srv.uri(),
            headers: vec![
                ("User-Agent".into(), "std-custom/1.0".into()),
                ("X-Lit".into(), "TANDRIO_HV_STD_UNUSED".into()),
            ],
            admit: None,
        })
        .await
        .unwrap();
        assert_eq!(models[0].id, "m2");

        // 3. Redirects (even same-origin) are forbidden.
        let redir_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/other"))
            .expect(1)
            .mount(&redir_srv)
            .await;
        Mock::given(method("GET"))
            .and(path("/other"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "m3"}]
            })))
            .expect(0)
            .mount(&redir_srv)
            .await;
        let err = discover_standard_models(&DiscoveryRequest {
            base_url: redir_srv.uri(),
            headers: vec![],
            admit: None,
        })
        .await
        .unwrap_err();
        assert!(!err.is_empty());
    }
}
