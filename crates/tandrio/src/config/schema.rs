use std::collections::BTreeMap;
use std::path::PathBuf;

use agent::RoleCatalog;
use mcp::McpServerConfig;
use protocol::{ApiBackend, AuthScheme, PromptCacheOverrides, PromptCachePolicy, ThinkingLevel};
use serde::Deserialize;
use shell::SubagentOrigins;
use skills::SkillsConfig;
use tools::{PermissionRule, WaitBounds};

use super::policy::{PermissionFileConfig, WorkspaceFileConfig};
use super::{ModelFileEntry, ProviderCatalog};

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub prompt_cache: PromptCachePolicy,
    pub prompt_cache_overrides: PromptCacheOverrides,
    pub api: ApiBackend,
    pub auth: AuthScheme,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub headers: Vec<(String, String)>,
    pub query_params: Vec<(String, String)>,
    pub context_window: u64,
    pub context_window_overridden: bool,
    pub max_completion_tokens: u32,
    pub max_completion_tokens_overridden: bool,
    pub parallel_tool_calls: Option<bool>,
    pub auto_compact_threshold_percent: u8,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    pub models_inherit_request_config: bool,
    pub include_stream_options: bool,
    pub permission_rules: Vec<PermissionRule>,
    pub disable_default_deny: bool,
    pub writable_roots: Vec<PathBuf>,
    pub enforce_workspace_boundary: bool,
    pub bash_requires_sandbox: bool,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub mcp_diagnostics: Vec<ConfigDiagnostic>,
    pub skills: SkillsConfig,
    pub follow_up_behavior: FollowUpBehavior,
    pub theme: ThemePreference,
    pub run_edit_cards: RunEditCards,
    pub show_timestamps: ShowTimestamps,
    pub catalog: ProviderCatalog,
    pub route_name: String,
    pub accepts_images: bool,
    pub reasoning: bool,
    pub thinking_level: Option<ThinkingLevel>,
    pub thinking_map: BTreeMap<ThinkingLevel, String>,
    /// Set when an endpoint override touched `default` but startup selected another route.
    pub endpoint_override_notice: Option<&'static str>,
    pub background_task_auto_wake: Option<bool>,
    pub task_log_limit_mib: Option<u64>,
    pub task_log_session_limit_mib: Option<u64>,
    pub max_resident_subagents: usize,
    pub wait_bounds: WaitBounds,
    pub role_catalog: RoleCatalog,
    pub tools: tools::ToolsConfig,
    pub small_model: Option<shell::RouteSnapshot>,
    pub(crate) subagent_origins: SubagentOrigins,
}

impl PartialEq for AppConfig {
    fn eq(&self, other: &Self) -> bool {
        self.prompt_cache == other.prompt_cache
            && self.prompt_cache_overrides == other.prompt_cache_overrides
            && self.api == other.api
            && self.auth == other.auth
            && self.base_url == other.base_url
            && self.api_key == other.api_key
            && self.model == other.model
            && self.headers == other.headers
            && self.query_params == other.query_params
            && self.context_window == other.context_window
            && self.context_window_overridden == other.context_window_overridden
            && self.max_completion_tokens == other.max_completion_tokens
            && self.max_completion_tokens_overridden == other.max_completion_tokens_overridden
            && self.parallel_tool_calls == other.parallel_tool_calls
            && self.auto_compact_threshold_percent == other.auto_compact_threshold_percent
            && self.model_discovery == other.model_discovery
            && self.models_url == other.models_url
            && self.models_inherit_request_config == other.models_inherit_request_config
            && self.include_stream_options == other.include_stream_options
            && self.permission_rules == other.permission_rules
            && self.disable_default_deny == other.disable_default_deny
            && self.writable_roots == other.writable_roots
            && self.enforce_workspace_boundary == other.enforce_workspace_boundary
            && self.bash_requires_sandbox == other.bash_requires_sandbox
            && self.mcp_servers == other.mcp_servers
            && self.mcp_diagnostics == other.mcp_diagnostics
            && self.skills == other.skills
            && self.follow_up_behavior == other.follow_up_behavior
            && self.theme == other.theme
            && self.run_edit_cards == other.run_edit_cards
            && self.show_timestamps == other.show_timestamps
            && self.catalog == other.catalog
            && self.route_name == other.route_name
            && self.accepts_images == other.accepts_images
            && self.reasoning == other.reasoning
            && self.thinking_level == other.thinking_level
            && self.thinking_map == other.thinking_map
            && self.endpoint_override_notice == other.endpoint_override_notice
            && self.background_task_auto_wake == other.background_task_auto_wake
            && self.task_log_limit_mib == other.task_log_limit_mib
            && self.task_log_session_limit_mib == other.task_log_session_limit_mib
            && self.max_resident_subagents == other.max_resident_subagents
            && self.wait_bounds == other.wait_bounds
            && self.role_catalog.roles() == other.role_catalog.roles()
            && self.tools == other.tools
            && route_snapshots_eq(self.small_model.as_ref(), other.small_model.as_ref())
            && self.subagent_origins == other.subagent_origins
    }
}

fn route_snapshots_eq(a: Option<&shell::RouteSnapshot>, b: Option<&shell::RouteSnapshot>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.route_name == b.route_name
                && a.model_id == b.model_id
                && a.endpoint == b.endpoint
                && a.reasoning == b.reasoning
                && a.parallel_tool_calls == b.parallel_tool_calls
                && a.startup_thinking == b.startup_thinking
                && a.thinking_map == b.thinking_map
        }
        _ => false,
    }
}

impl Eq for AppConfig {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FollowUpBehavior {
    #[default]
    Queue,
    Steer,
}

impl FollowUpBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }

    pub fn parse(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("steer") {
            Self::Steer
        } else {
            Self::Queue
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreference {
    #[default]
    Oscura,
    Terminal,
}

impl ThemePreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Oscura => "oscura",
            Self::Terminal => "terminal",
        }
    }

    pub fn parse(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("terminal") {
            Self::Terminal
        } else {
            Self::Oscura
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunEditCards {
    #[default]
    Expanded,
    Collapsed,
}

impl RunEditCards {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Collapsed => "collapsed",
        }
    }

    pub fn parse(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("collapsed") {
            Self::Collapsed
        } else {
            Self::Expanded
        }
    }
}

/// Clock on each user message. Unknown values stay on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShowTimestamps {
    #[default]
    On,
    Off,
}

impl ShowTimestamps {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("off") {
            Self::Off
        } else {
            Self::On
        }
    }

    pub fn enabled(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub server: String,
    pub field: String,
    pub error: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("missing API key")]
    MissingApiKey,
    #[error("invalid base_url: {0}")]
    BadBaseUrl(String),
    #[error("invalid models_url: {0}")]
    BadModelsUrl(String),
    #[error("unknown api: {0}")]
    BadApi(String),
    #[error("unknown auth_scheme: {0}")]
    BadAuthScheme(String),
    #[error("invalid header: {0}")]
    BadHeader(String),
    #[error("invalid permission rule: {0}")]
    BadPermissionRule(String),
    #[error("invalid writable root: {0}")]
    BadWritableRoot(String),
    #[error("invalid subagent config: {0}")]
    BadSubagentConfig(String),
    #[error("invalid tools config: {0}")]
    BadToolsConfig(String),
    #[error("invalid TOML")]
    InvalidToml,
    #[error("unknown model: {0}")]
    UnknownModel(String),
    #[error("ambiguous model: {token} ({choices})")]
    AmbiguousModel { token: String, choices: String },
    #[error("{0}")]
    StartupFailed(String),
    #[error("invalid ACP configuration: {0}")]
    BadAcp(String),
}

#[derive(Default, Deserialize)]
pub(super) struct FileConfig {
    #[serde(flatten)]
    pub(super) cache: PromptCacheOverrides,
    pub(super) api: Option<String>,
    pub(super) auth_scheme: Option<String>,
    pub(super) base_url: Option<String>,
    pub(super) api_key: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) models: Vec<ModelFileEntry>,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) query_params: BTreeMap<String, String>,
    pub(super) model_discovery: Option<bool>,
    pub(super) models_url: Option<String>,
    pub(super) models_inherit_request_config: Option<bool>,
    pub(super) include_stream_options: Option<bool>,
    pub(super) context_window: Option<u64>,
    pub(super) max_completion_tokens: Option<u32>,
    pub(super) auto_compact_threshold_percent: Option<u8>,
    #[serde(default)]
    pub(super) permission: PermissionFileConfig,
    #[serde(default)]
    pub(super) workspace: WorkspaceFileConfig,
    #[serde(default)]
    pub(super) mcp_servers: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub(super) skills: SkillsConfig,
    #[serde(default)]
    pub(super) follow_up_behavior: Option<toml::Value>,
    #[serde(default)]
    pub(super) theme: Option<toml::Value>,
    #[serde(default)]
    pub(super) run_edit_cards: Option<toml::Value>,
    #[serde(default)]
    pub(super) show_timestamps: Option<toml::Value>,
    #[serde(default)]
    pub(super) background_task_auto_wake: Option<bool>,
    pub(super) task_log_limit_mib: Option<u64>,
    pub(super) task_log_session_limit_mib: Option<u64>,
    #[serde(default)]
    pub(super) subagents: Option<toml::Value>,
    #[serde(default)]
    pub(super) tools: Option<toml::Value>,
    #[serde(default)]
    pub(super) small_model: Option<toml::Value>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolsFileConfig {
    mode: Option<String>,
    eager: Option<Vec<String>>,
}

pub(super) fn parse_tools_config(
    raw: Option<toml::Value>,
) -> Result<tools::ToolsConfig, ConfigError> {
    let raw = match raw {
        None => ToolsFileConfig::default(),
        Some(value) => ToolsFileConfig::deserialize(value)
            .map_err(|err| ConfigError::BadToolsConfig(err.to_string()))?,
    };
    let mode = match raw.mode.as_deref() {
        Some(value) => tools::ToolsLoadMode::parse(value).map_err(ConfigError::BadToolsConfig)?,
        None => tools::ToolsLoadMode::Auto,
    };
    if let Some(eager) = &raw.eager {
        if eager.iter().any(|tool| tool.trim().is_empty()) {
            return Err(ConfigError::BadToolsConfig(
                "tools.eager contains an empty tool name".into(),
            ));
        }
    }
    let mut config = tools::ToolsConfig::default().with_mode(mode);
    if let Some(eager) = raw.eager {
        config = config.with_eager(eager);
    }
    Ok(config.normalized())
}

pub fn print_config_error(err: &ConfigError) {
    match err {
        ConfigError::MissingApiKey => {
            eprintln!("missing API key");
            eprintln!();
            eprintln!("Set TANDRIO_API_KEY, or add api_key to ~/.tandrio/config.toml.");
            eprintln!("For unauthenticated endpoints set auth_scheme = \"none\".");
        }
        ConfigError::BadBaseUrl(url) => {
            eprintln!("invalid base_url: {url}");
            eprintln!("base_url must be a valid http:// or https:// URL");
        }
        ConfigError::BadModelsUrl(url) => {
            eprintln!("invalid models_url: {url}");
            eprintln!("models_url must be a valid http:// or https:// URL");
        }
        ConfigError::BadApi(api) => {
            eprintln!("unknown api: {api}");
            eprintln!("expected chat_completions, responses, or messages");
        }
        ConfigError::BadAuthScheme(scheme) => {
            eprintln!("unknown auth_scheme: {scheme}");
            eprintln!("expected bearer, x_api_key, or none");
        }
        ConfigError::BadHeader(detail) => {
            eprintln!("invalid header: {detail}");
        }
        ConfigError::BadPermissionRule(detail) => {
            eprintln!("invalid permission rule: {detail}");
        }
        ConfigError::BadWritableRoot(detail) => {
            eprintln!("invalid writable root: {detail}");
        }
        ConfigError::BadSubagentConfig(detail) => {
            eprintln!("invalid subagent config: {detail}");
        }
        ConfigError::BadToolsConfig(detail) => {
            eprintln!("invalid tools config: {detail}");
        }
        ConfigError::InvalidToml => {
            eprintln!("invalid TOML");
        }
        ConfigError::UnknownModel(id) => {
            eprintln!("unknown model: {id}");
        }
        ConfigError::AmbiguousModel { token, choices } => {
            eprintln!("ambiguous model: {token} ({choices})");
        }
        ConfigError::StartupFailed(message) => {
            eprintln!("{message}");
        }
        ConfigError::BadAcp(message) => {
            eprintln!("invalid ACP configuration: {message}");
        }
    }
    eprintln!();
    eprintln!("Example ~/.tandrio/config.toml:");
    eprintln!();
    eprintln!("    api = \"chat_completions\"");
    eprintln!("    base_url = \"https://api.openai.com/v1\"");
    eprintln!("    api_key = \"...\"");
    eprintln!("    model = \"gpt-5\"");
    eprintln!("    context_window = 256000");
    eprintln!("    max_completion_tokens = 8192");
    eprintln!("    auto_compact_threshold_percent = 85");
}

pub(super) fn parse_follow_up_behavior(value: Option<&toml::Value>) -> FollowUpBehavior {
    match value {
        Some(toml::Value::String(raw)) => FollowUpBehavior::parse(raw),
        _ => FollowUpBehavior::Queue,
    }
}

pub(super) fn parse_theme(value: Option<&toml::Value>) -> ThemePreference {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => ThemePreference::parse(raw),
        None => ThemePreference::Oscura,
    }
}

pub(super) fn parse_run_edit_cards(value: Option<&toml::Value>) -> RunEditCards {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => RunEditCards::parse(raw),
        None => RunEditCards::Expanded,
    }
}

pub(super) fn parse_show_timestamps(value: Option<&toml::Value>) -> ShowTimestamps {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => ShowTimestamps::parse(raw),
        None => ShowTimestamps::On,
    }
}

pub(super) fn parse_file(file: Option<&str>) -> Result<FileConfig, ConfigError> {
    match file {
        None => Ok(FileConfig::default()),
        Some(raw) => toml::from_str(raw).map_err(|_| ConfigError::InvalidToml),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{settings_cli, settings_env};
    use super::super::{load_config, EnvSnapshot};
    use super::{FileConfig, FollowUpBehavior, RunEditCards, ShowTimestamps, ThemePreference};
    use crate::cli::Cli;
    use clap::Parser;
    use protocol::ApiBackend;
    use std::path::Path;

    #[test]
    fn parses_background_task_config_and_maps_to_wiring() {
        let toml = r#"
api_key = "k"
background_task_auto_wake = false
task_log_limit_mib = 10
task_log_session_limit_mib = 100
"#;
        let file: FileConfig = toml::from_str(toml).expect("parse toml");
        assert_eq!(file.background_task_auto_wake, Some(false));
        assert_eq!(file.task_log_limit_mib, Some(10));
        assert_eq!(file.task_log_session_limit_mib, Some(100));

        let cli = Cli::parse_from(["tandrio"]);
        let env = EnvSnapshot::default();
        let app_cfg = load_config(&cli, &env, Some(toml)).expect("load_config");
        assert_eq!(app_cfg.background_task_auto_wake, Some(false));
        assert_eq!(app_cfg.task_log_limit_mib, Some(10));
        assert_eq!(app_cfg.task_log_session_limit_mib, Some(100));

        let wiring = crate::session_wiring_from_app_config(
            &app_cfg,
            Path::new("/tmp"),
            protocol::ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        )
        .expect("session_wiring");
        assert!(!wiring.runtime().background_task_auto_wake);
        assert_eq!(
            wiring.runtime().task_log_limit_bytes,
            Some(10 * 1024 * 1024)
        );
        assert_eq!(
            wiring.runtime().session_log_limit_bytes,
            Some(100 * 1024 * 1024)
        );
    }

    #[test]
    fn follow_up_behavior_defaults_to_queue() {
        assert_eq!(FollowUpBehavior::parse(""), FollowUpBehavior::Queue);
        assert_eq!(FollowUpBehavior::parse("nope"), FollowUpBehavior::Queue);
        assert_eq!(FollowUpBehavior::parse("steer"), FollowUpBehavior::Steer);
    }

    #[test]
    fn follow_up_behavior_non_string_toml_falls_back_to_queue() {
        let cli = crate::cli::Cli::try_parse_from(["tandrio"]).unwrap();
        let env = EnvSnapshot {
            api_key: Some("test-key".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &cli,
            &env,
            Some("model = \"gpt-5\"\nfollow_up_behavior = true\n"),
        )
        .expect("boolean follow_up_behavior must not fail config load");
        assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Queue);
        let cfg = load_config(
            &cli,
            &env,
            Some("model = \"gpt-5\"\nfollow_up_behavior = 1\n"),
        )
        .expect("integer follow_up_behavior must not fail config load");
        assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Queue);
        let cfg = load_config(
            &cli,
            &env,
            Some("model = \"gpt-5\"\nfollow_up_behavior = \"steer\"\n"),
        )
        .unwrap();
        assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Steer);
    }

    #[test]
    fn settings_unknown_theme_and_run_edit_fall_back() {
        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some("theme = true\nrun_edit_cards = true\n"),
        )
        .expect("non-string theme and run_edit_cards must not fail load");
        assert_eq!(cfg.theme, ThemePreference::Oscura);
        assert_eq!(cfg.run_edit_cards, RunEditCards::Expanded);

        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some("theme = 1\nrun_edit_cards = \"collapsed\"\n"),
        )
        .expect("integer theme must not fail load");
        assert_eq!(cfg.theme, ThemePreference::Oscura);
        assert_eq!(cfg.run_edit_cards, RunEditCards::Collapsed);

        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some("theme = \"terminal\"\nrun_edit_cards = \"collapsed\"\n"),
        )
        .unwrap();
        assert_eq!(cfg.theme, ThemePreference::Terminal);
        assert_eq!(cfg.run_edit_cards, RunEditCards::Collapsed);

        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some("show_timestamps = \"off\"\n"),
        )
        .unwrap();
        assert_eq!(cfg.show_timestamps, ShowTimestamps::Off);
        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some("show_timestamps = true\n"),
        )
        .expect("non-string show_timestamps must not fail load");
        assert_eq!(cfg.show_timestamps, ShowTimestamps::On);
        let cfg = load_config(&settings_cli(), &settings_env(), None).unwrap();
        assert_eq!(cfg.show_timestamps, ShowTimestamps::On);
    }
}
