use std::path::PathBuf;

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
    pub tandrio_home: Option<PathBuf>,
    pub warnings: Vec<String>,
}

impl EnvSnapshot {
    pub fn from_env() -> Self {
        let mut warnings = Vec::new();
        Self {
            api_key: env_nonempty("TANDRIO_API_KEY"),
            base_url: env_nonempty("TANDRIO_BASE_URL"),
            model: env_nonempty("TANDRIO_MODEL"),
            context_window: parse_env_u64("TANDRIO_CONTEXT_WINDOW", &mut warnings),
            max_completion_tokens: parse_env_u32("TANDRIO_MAX_COMPLETION_TOKENS", &mut warnings),
            auto_compact_threshold_percent: parse_env_u8_range(
                "TANDRIO_AUTO_COMPACT_THRESHOLD",
                1..=100,
                &mut warnings,
            ),
            tandrio_home: std::env::var_os("TANDRIO_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            warnings,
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

fn parse_env_u64(key: &str, warnings: &mut Vec<String>) -> Option<u64> {
    let raw = std::env::var(key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<u64>() {
        Ok(value) if value > 0 => Some(value),
        _ => {
            warnings.push(format!("ignoring invalid {key}: expected positive integer"));
            None
        }
    }
}

fn parse_env_u32(key: &str, warnings: &mut Vec<String>) -> Option<u32> {
    let raw = std::env::var(key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<u32>() {
        Ok(value) if value > 0 => Some(value),
        _ => {
            warnings.push(format!("ignoring invalid {key}: expected positive integer"));
            None
        }
    }
}

fn parse_env_u8_range(
    key: &str,
    range: std::ops::RangeInclusive<u8>,
    warnings: &mut Vec<String>,
) -> Option<u8> {
    let raw = std::env::var(key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<u8>() {
        Ok(value) if range.contains(&value) => Some(value),
        _ => {
            warnings.push(format!(
                "ignoring invalid {key}: expected integer in {}..={}",
                range.start(),
                range.end()
            ));
            None
        }
    }
}
