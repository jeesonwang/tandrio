use protocol::{ApiBackend, AuthScheme, ProviderScope};
use reqwest::Url;
use sha2::{Digest, Sha256};

pub const DEFAULT_CONTEXT_WINDOW: u64 = 256_000;
pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = 8_192;
pub const DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT: u8 = 85;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderScopeError {
    EmptyProviderId,
    InvalidBaseUrl,
    ScopeMismatch,
}

impl std::fmt::Display for ProviderScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyProviderId => write!(f, "provider_id must not be empty"),
            Self::InvalidBaseUrl => write!(f, "invalid base url"),
            Self::ScopeMismatch => write!(f, "provider_scope does not match backend/model"),
        }
    }
}

impl std::error::Error for ProviderScopeError {}

/// Build a non-sensitive `ProviderScope`. Explicit `provider_id` is used as-is
/// after trim; otherwise SHA-256 of `backend`, a newline, and the sanitized
/// base URL (query/userinfo/fragment stripped) yields `endpoint-<16 hex>`.
pub fn derive_provider_scope(
    backend: ApiBackend,
    explicit_provider_id: Option<&str>,
    model: impl Into<String>,
    base_url: &str,
) -> Result<ProviderScope, ProviderScopeError> {
    let provider_id = match explicit_provider_id {
        Some(id) => {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                return Err(ProviderScopeError::EmptyProviderId);
            }
            trimmed.to_string()
        }
        None => {
            let mut url = Url::parse(base_url).map_err(|_| ProviderScopeError::InvalidBaseUrl)?;
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            let sanitized = url.as_str();
            let mut hasher = Sha256::new();
            hasher.update(backend.as_str().as_bytes());
            hasher.update(b"\n");
            hasher.update(sanitized.as_bytes());
            let digest = hasher.finalize();
            let hex: String = digest
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("endpoint-{hex}")
        }
    };
    Ok(ProviderScope {
        backend,
        provider_id,
        model: model.into(),
    })
}

#[derive(Clone)]
pub struct SamplerConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
    /// Extra request headers applied to both model discovery and inference.
    pub headers: Vec<(String, String)>,
    /// How `headers` values are interpreted at request resolution time.
    pub header_values: crate::headers::HeaderValues,
    /// Optional workspace directory used as the working directory for `!cmd` headers.
    pub command_cwd: Option<std::path::PathBuf>,
    /// Query params merged into every endpoint URL, overriding same-name
    /// keys already present in `base_url`.
    pub query_params: Vec<(String, String)>,
    pub context_window: u64,
    pub context_window_overridden: bool,
    pub max_completion_tokens: u32,
    pub max_completion_tokens_overridden: bool,
    pub parallel_tool_calls: Option<bool>,
    pub parallel_tool_calls_overridden: bool,
    pub auto_compact_threshold_percent: u8,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    /// Allow a cross-origin `models_url` to receive inference auth, headers,
    /// and query params. Same-origin catalogs inherit them automatically.
    pub models_inherit_request_config: bool,
    pub prompt_cache: protocol::PromptCachePolicy,
    pub prompt_cache_overrides: protocol::PromptCacheOverrides,
    pub include_stream_options: bool,
    /// Image acceptance comes from configuration. Discovery must not write it.
    pub accepts_images: bool,
    /// Starts at 0. Increments only after a successful endpoint apply.
    pub generation: u64,
    /// Read-only runtime fact. Must match `api_backend` and `model`.
    pub provider_scope: ProviderScope,
}

impl std::fmt::Debug for SamplerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SamplerConfig(<redacted>)")
    }
}

/// Public fields safe to retain for one completed sample's diagnostic.
pub struct CacheTraceFields {
    pub successful_attempt: std::sync::Arc<std::sync::atomic::AtomicU32>,
    pub session_id: String,
    pub model: String,
    pub backend: protocol::ApiBackend,
    pub prompt_cache_key: Option<String>,
}

impl SamplerConfig {
    /// Never evaluate header commands again while formatting an error.
    pub(crate) fn diagnostic_provider<'a>(&self, id: &'a str) -> &'a str {
        if id.chars().any(char::is_control)
            || self.header_values.may_resolve_credentials(&self.headers)
                && self
                    .headers
                    .iter()
                    .any(|(_, value)| value.starts_with('!') || value.contains('$'))
        {
            return "[redacted]";
        }
        crate::EndpointRedactor::from_config(self).safe_identifier(id)
    }

    pub(crate) fn cache_trace_fields(
        &self,
        session_id: &str,
        raw: Option<&str>,
        wire: Option<&str>,
    ) -> CacheTraceFields {
        let redactor = crate::EndpointRedactor::from_config(self);
        let dynamic_credentials = self.header_values.may_resolve_credentials(&self.headers);
        let identifier = |value: &str| {
            if redactor.contains_endpoint_value(value) {
                "<redacted>".to_owned()
            } else {
                value.to_owned()
            }
        };
        CacheTraceFields {
            successful_attempt: Default::default(),
            session_id: redactor.trace_id(session_id),
            model: identifier(&self.model),
            backend: self.api_backend,
            prompt_cache_key: wire.map(|key| {
                if dynamic_credentials
                    || raw.is_some_and(|seed| redactor.contains_endpoint_value(seed))
                {
                    "<redacted>".into()
                } else {
                    identifier(key)
                }
            }),
        }
    }

    pub(crate) fn child_cache_pinned_seed(&self) -> Option<String> {
        let key = self.prompt_cache.pinned_key.as_deref()?;
        crate::redact::ErrorRedactor::from_config(self).child_cache_seed(
            key,
            self.header_values.may_resolve_credentials(&self.headers),
        )
    }
    pub fn with_parallel_tool_calls(mut self, parallel: Option<bool>) -> Self {
        self.parallel_tool_calls = parallel;
        self.parallel_tool_calls_overridden = parallel.is_some();
        self
    }

    pub fn validate_provider_scope(&self) -> Result<(), ProviderScopeError> {
        if self.provider_scope.backend != self.api_backend
            || self.provider_scope.model != self.model
            || self.provider_scope.provider_id.trim().is_empty()
        {
            return Err(ProviderScopeError::ScopeMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headers_regression_config_credentials_cannot_leave_cache_traces_or_seeds() {
        let (sampler, _) = crate::scripted_handle(vec![]);
        let mut endpoint = sampler.current_endpoint();
        let pinned = "cache-containing-private-credential";
        endpoint.header_values = crate::HeaderValues::Config;
        endpoint.headers = vec![("X-Credential".into(), "!printf private-credential".into())];
        endpoint.prompt_cache.pinned_key = Some(pinned.into());
        endpoint.prompt_cache_overrides.prompt_cache_key = Some(pinned.into());
        let resolved = crate::resolve_request_headers(&endpoint.headers, endpoint.header_values);
        #[cfg(unix)]
        assert_eq!(resolved.await.pairs[0].1, "private-credential");
        #[cfg(not(unix))]
        drop(resolved);

        let direct_seed = endpoint.child_cache_pinned_seed();
        sampler.update_endpoint(endpoint).unwrap();
        let binding = sampler.bind_native_turn().await.unwrap();
        let trace = binding.cache_trace_fields("session", Some(pinned), Some(pinned));
        assert_eq!(trace.prompt_cache_key.as_deref(), Some("<redacted>"));
        assert_eq!(direct_seed, binding.child_cache_pinned_seed());
        assert!(direct_seed.as_deref().unwrap().starts_with("pc_"));
        assert!(!direct_seed.unwrap().contains("private-credential"));

        let mut literal = sampler.current_endpoint();
        literal.header_values = crate::HeaderValues::Literal;
        assert_eq!(literal.child_cache_pinned_seed().as_deref(), Some(pinned));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn diagnostic_provider_uses_bound_credentials() {
        let (sampler, _) = crate::scripted_handle(vec![]);
        let mut endpoint = sampler.current_endpoint();
        endpoint.api_key = Some("key-canary".into());
        endpoint.headers = vec![("Authorization".into(), "Bearer header-canary".into())];
        endpoint.query_params = vec![("token".into(), "query-canary".into())];
        sampler.update_endpoint(endpoint).unwrap();
        let binding = sampler.bind_native_turn().await.unwrap();
        for id in [
            "key-canary",
            "header-canary",
            "query-canary",
            "bad\x1broute",
        ] {
            assert_eq!(binding.diagnostic_provider(id), "[redacted]");
        }
        assert_eq!(binding.diagnostic_provider("relay"), "relay");
    }

    #[test]
    fn derive_provider_scope_strips_userinfo_query_fragment() {
        let dirty = derive_provider_scope(
            ApiBackend::Responses,
            None,
            "gpt",
            "https://user:secret@api.example.com/v1?api_key=leak#frag",
        )
        .unwrap();
        let clean = derive_provider_scope(
            ApiBackend::Responses,
            None,
            "gpt",
            "https://api.example.com/v1",
        )
        .unwrap();
        assert_eq!(dirty.provider_id, clean.provider_id);
        assert!(dirty.provider_id.starts_with("endpoint-"));
        assert_eq!(dirty.provider_id.len(), "endpoint-".len() + 16);
        let rendered = format!("{dirty:?}");
        assert!(!rendered.contains("secret"));
        assert!(!rendered.contains("leak"));
        assert!(!rendered.contains("user:"));
        assert!(!dirty.provider_id.contains("api.example.com"));
    }

    #[test]
    fn derive_provider_scope_is_stable_for_the_same_endpoint() {
        let a = derive_provider_scope(
            ApiBackend::Messages,
            None,
            "claude",
            "https://api.anthropic.com/v1",
        )
        .unwrap();
        let b = derive_provider_scope(
            ApiBackend::Messages,
            None,
            "claude",
            "https://api.anthropic.com/v1",
        )
        .unwrap();
        assert_eq!(a.provider_id, b.provider_id);
    }

    #[test]
    fn derive_provider_scope_differs_by_host_and_port() {
        let host_a = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "m",
            "https://a.example.com/v1",
        )
        .unwrap();
        let host_b = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "m",
            "https://b.example.com/v1",
        )
        .unwrap();
        let port = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "m",
            "https://a.example.com:8443/v1",
        )
        .unwrap();
        assert_ne!(host_a.provider_id, host_b.provider_id);
        assert_ne!(host_a.provider_id, port.provider_id);
    }

    #[test]
    fn derive_provider_scope_does_not_include_api_key_or_headers() {
        let scope = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "m",
            "https://api.example.com/v1",
        )
        .unwrap();
        let rendered = format!("{scope:?}");
        assert!(!rendered.contains("sk-"));
        assert!(!rendered.contains("Authorization"));
        assert!(!rendered.contains("x-api-key"));
    }

    #[test]
    fn derive_provider_scope_uses_trimmed_explicit_id() {
        let scope = derive_provider_scope(
            ApiBackend::Responses,
            Some("  openai  "),
            "gpt-test",
            "https://user:secret@api.example.com/v1?api_key=leak",
        )
        .unwrap();
        assert_eq!(scope.provider_id, "openai");
        assert!(!scope.provider_id.contains("secret"));
    }

    #[test]
    fn derive_provider_scope_rejects_blank_explicit_id() {
        let err = derive_provider_scope(
            ApiBackend::Responses,
            Some("   "),
            "gpt-test",
            "https://api.example.com/v1",
        )
        .unwrap_err();
        assert_eq!(err, ProviderScopeError::EmptyProviderId);
        assert!(!err.to_string().contains("https://"));
    }

    #[test]
    fn derive_provider_scope_invalid_url_does_not_echo_input() {
        let dirty = "https://user:super-secret@not a url";
        let err = derive_provider_scope(ApiBackend::Responses, None, "gpt", dirty).unwrap_err();
        assert_eq!(err, ProviderScopeError::InvalidBaseUrl);
        assert!(!err.to_string().contains("super-secret"));
        assert!(!format!("{err:?}").contains("super-secret"));
    }

    #[test]
    fn derive_provider_scope_none_uses_distinct_endpoint_fingerprints() {
        let left = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "m",
            "https://a.example/v1",
        )
        .unwrap();
        let right = derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "m",
            "https://b.example/v1",
        )
        .unwrap();
        assert_ne!(left.provider_id, right.provider_id);
        assert!(left.provider_id.starts_with("endpoint-"));
        assert!(right.provider_id.starts_with("endpoint-"));
        assert_eq!(left.provider_id.len(), "endpoint-".len() + 16);
        assert_eq!(right.provider_id.len(), "endpoint-".len() + 16);
    }

    #[test]
    fn sampler_config_rejects_drifted_provider_scope() {
        let mut config = SamplerConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("sk-secret".into()),
            model: "gpt-test".into(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            headers: vec![("x-api-key".into(), "hdr-secret".into())],
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope: derive_provider_scope(
                ApiBackend::Responses,
                Some("openai"),
                "gpt-test",
                "https://api.example.com/v1",
            )
            .unwrap(),
        };
        assert!(config.validate_provider_scope().is_ok());
        config.provider_scope.model = "other".into();
        assert_eq!(
            config.validate_provider_scope(),
            Err(ProviderScopeError::ScopeMismatch)
        );
        config.provider_scope.model = "gpt-test".into();
        config.provider_scope.backend = ApiBackend::Messages;
        assert_eq!(
            config.validate_provider_scope(),
            Err(ProviderScopeError::ScopeMismatch)
        );
    }
}
