use nanobuild_types::{ApiBackend, AuthScheme};

pub const DEFAULT_CONTEXT_WINDOW: u64 = 256_000;
pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = 8_192;
pub const DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT: u8 = 85;

#[derive(Debug, Clone)]
pub struct SamplerConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
    /// Extra request headers applied to both model discovery and inference.
    pub headers: Vec<(String, String)>,
    /// Query params merged into every endpoint URL, overriding same-name
    /// keys already present in `base_url`.
    pub query_params: Vec<(String, String)>,
    pub context_window: u64,
    pub context_window_overridden: bool,
    pub max_completion_tokens: u32,
    pub max_completion_tokens_overridden: bool,
    pub auto_compact_threshold_percent: u8,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    /// Allow a cross-origin `models_url` to receive inference auth, headers,
    /// and query params. Same-origin catalogs inherit them automatically.
    pub models_inherit_request_config: bool,
    pub include_stream_options: bool,
}
