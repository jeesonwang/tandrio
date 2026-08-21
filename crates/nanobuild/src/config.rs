use std::path::{Path, PathBuf};

use nanobuild_sampler::{
    DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS,
};
use nanobuild_types::{default_auth_scheme, ApiBackend, AuthScheme};
use serde::Deserialize;

use crate::cli::Cli;

const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_MODEL: &str = "grok-4";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub api: ApiBackend,
    pub auth: AuthScheme,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub context_window: u64,
    pub context_window_overridden: bool,
    pub max_completion_tokens: u32,
    pub max_completion_tokens_overridden: bool,
    pub auto_compact_threshold_percent: u8,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("missing API key")]
    MissingApiKey,
    #[error("invalid base_url: {0}")]
    BadBaseUrl(String),
    #[error("unknown api: {0}")]
    BadApi(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSnapshot {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
    pub auto_compact_threshold_percent: Option<u8>,
}

impl EnvSnapshot {
    pub fn from_env() -> Self {
        Self {
            api_key: env_nonempty("NANOBUILD_API_KEY"),
            base_url: env_nonempty("NANOBUILD_BASE_URL"),
            model: env_nonempty("NANOBUILD_MODEL"),
            context_window: env_u64("NANOBUILD_CONTEXT_WINDOW"),
            max_completion_tokens: env_u32("NANOBUILD_MAX_COMPLETION_TOKENS"),
            auto_compact_threshold_percent: env_u8("NANOBUILD_AUTO_COMPACT_THRESHOLD"),
        }
    }
}

#[derive(Default, Deserialize)]
struct FileConfig {
    api: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
    auto_compact_threshold_percent: Option<u8>,
}

pub fn config_path(home: &Path) -> PathBuf {
    home.join(".nanobuild").join("config.toml")
}

pub fn write_config_atomic(path: &Path, contents: &str, has_key: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, contents)?;
    if has_key {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tmp)?.permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(&tmp, perms)?;
        }
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Priority: CLI flags > `NANOBUILD_*` env > toml > built-in defaults.
pub fn load_config(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
) -> Result<AppConfig, ConfigError> {
    let file = parse_file(file)?;

    let api_raw = first_nonempty([cli.api.as_deref(), file.api.as_deref()]);
    let api = match api_raw {
        Some(raw) => raw
            .parse()
            .map_err(|_| ConfigError::BadApi(raw.to_string()))?,
        None => ApiBackend::ChatCompletions,
    };

    let base_url = first_nonempty([
        cli.base_url.as_deref(),
        env.base_url.as_deref(),
        file.base_url.as_deref(),
    ])
    .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Err(ConfigError::BadBaseUrl(base_url));
    }

    let api_key = first_nonempty([env.api_key.as_deref(), file.api_key.as_deref()])
        .ok_or(ConfigError::MissingApiKey)?;

    let model = first_nonempty([
        cli.model.as_deref(),
        env.model.as_deref(),
        file.model.as_deref(),
    ])
    .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    let context_window_override = cli
        .context_window
        .or(env.context_window)
        .or(file.context_window)
        .filter(|value| *value > 0);
    let context_window = context_window_override.unwrap_or(DEFAULT_CONTEXT_WINDOW);
    let max_completion_tokens_override = cli
        .max_completion_tokens
        .or(env.max_completion_tokens)
        .or(file.max_completion_tokens)
        .filter(|value| *value > 0);
    let max_completion_tokens =
        max_completion_tokens_override.unwrap_or(DEFAULT_MAX_COMPLETION_TOKENS);
    let auto_compact_threshold_percent = cli
        .auto_compact_threshold_percent
        .or(env.auto_compact_threshold_percent)
        .or(file.auto_compact_threshold_percent)
        .filter(|value| (1..=100).contains(value))
        .unwrap_or(DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);

    Ok(AppConfig {
        api,
        auth: default_auth_scheme(api),
        base_url,
        api_key,
        model,
        context_window,
        context_window_overridden: context_window_override.is_some(),
        max_completion_tokens,
        max_completion_tokens_overridden: max_completion_tokens_override.is_some(),
        auto_compact_threshold_percent,
    })
}

pub fn print_config_error(err: &ConfigError) {
    match err {
        ConfigError::MissingApiKey => {
            eprintln!("missing API key");
            eprintln!();
            eprintln!("Set NANOBUILD_API_KEY, or add api_key to ~/.nanobuild/config.toml.");
        }
        ConfigError::BadBaseUrl(url) => {
            eprintln!("invalid base_url: {url}");
            eprintln!("base_url must start with http:// or https://");
        }
        ConfigError::BadApi(api) => {
            eprintln!("unknown api: {api}");
            eprintln!("expected chat_completions, responses, or messages");
        }
    }
    eprintln!();
    eprintln!("Example ~/.nanobuild/config.toml:");
    eprintln!();
    eprintln!("    api = \"chat_completions\"");
    eprintln!("    base_url = \"https://api.x.ai/v1\"");
    eprintln!("    api_key = \"...\"");
    eprintln!("    model = \"grok-4\"");
    eprintln!("    context_window = 256000");
    eprintln!("    max_completion_tokens = 8192");
    eprintln!("    auto_compact_threshold_percent = 85");
}

fn parse_file(file: Option<&str>) -> Result<FileConfig, ConfigError> {
    match file {
        None => Ok(FileConfig::default()),
        Some(raw) => toml::from_str(raw).map_err(|e| ConfigError::BadApi(e.to_string())),
    }
}

fn first_nonempty<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    candidates.into_iter().find_map(nonempty)
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().and_then(|s| nonempty(Some(&s)))
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn env_u32(key: &str) -> Option<u32> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn env_u8(key: &str) -> Option<u8> {
    std::env::var(key).ok()?.trim().parse().ok()
}
