use clap::Parser;

use crate::cli::Cli;

/// Endpoint overrides captured at process start. `/model` reload applies these
/// again so a later model on implicit `default` keeps the startup URL.
/// Window fields are the process-start CLI and env values. Reload keeps only
/// those sides on the startup-selected model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessEndpointInputs {
    pub api: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub env_api_key: Option<String>,
    pub env_base_url: Option<String>,
    pub env_model: Option<String>,
    pub cli_context_window: Option<u64>,
    pub cli_max_completion_tokens: Option<u32>,
    pub env_context_window: Option<u64>,
    pub env_max_completion_tokens: Option<u32>,
}

impl ProcessEndpointInputs {
    pub fn from_startup(cli: &Cli, env: &EnvSnapshot) -> Self {
        Self {
            api: cli.api.clone(),
            base_url: cli.base_url.clone(),
            model: cli.model.clone(),
            env_api_key: env.api_key.clone(),
            env_base_url: env.base_url.clone(),
            env_model: env.model.clone(),
            cli_context_window: cli.context_window,
            cli_max_completion_tokens: cli.max_completion_tokens,
            env_context_window: env.context_window,
            env_max_completion_tokens: env.max_completion_tokens,
        }
    }

    pub(crate) fn cli(&self) -> Cli {
        let mut cli = Cli::try_parse_from(["tandrio"]).expect("empty cli");
        cli.api = self.api.clone();
        cli.base_url = self.base_url.clone();
        cli.model = self.model.clone();
        cli.context_window = self.cli_context_window;
        cli.max_completion_tokens = self.cli_max_completion_tokens;
        cli
    }

    pub(crate) fn env(&self) -> EnvSnapshot {
        EnvSnapshot {
            api_key: self.env_api_key.clone(),
            base_url: self.env_base_url.clone(),
            model: self.env_model.clone(),
            context_window: self.env_context_window,
            max_completion_tokens: self.env_max_completion_tokens,
            ..EnvSnapshot::default()
        }
    }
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
            api_key: env_nonempty("TANDRIO_API_KEY"),
            base_url: env_nonempty("TANDRIO_BASE_URL"),
            model: env_nonempty("TANDRIO_MODEL"),
            context_window: env_u64("TANDRIO_CONTEXT_WINDOW"),
            max_completion_tokens: env_u32("TANDRIO_MAX_COMPLETION_TOKENS"),
            auto_compact_threshold_percent: env_u8("TANDRIO_AUTO_COMPACT_THRESHOLD"),
        }
    }
}

pub(super) fn first_nonempty<'a>(
    candidates: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    candidates.into_iter().find_map(nonempty)
}

pub(super) fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn env_nonempty(key: &str) -> Option<String> {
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
