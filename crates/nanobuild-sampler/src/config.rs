use nanobuild_types::{ApiBackend, AuthScheme};

#[derive(Debug, Clone)]
pub struct SamplerConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
}
