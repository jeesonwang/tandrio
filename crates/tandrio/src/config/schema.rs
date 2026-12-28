use std::collections::BTreeMap;
use std::fmt;
use std::io;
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
    pub worktree: WorktreeConfig,
    pub(crate) subagent_origins: SubagentOrigins,
    pub(crate) permission_rules_origin: Option<ConfigValueOrigin>,
    pub(crate) writable_roots_origin: Option<ConfigValueOrigin>,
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
            && self.role_catalog == other.role_catalog
            && self.tools == other.tools
            && route_snapshots_eq(self.small_model.as_ref(), other.small_model.as_ref())
            && self.worktree == other.worktree
            && self.subagent_origins == other.subagent_origins
            && self.permission_rules_origin == other.permission_rules_origin
            && self.writable_roots_origin == other.writable_roots_origin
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
    Queue,
    #[default]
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
        if raw.eq_ignore_ascii_case("queue") {
            Self::Queue
        } else {
            Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreference {
    #[default]
    Oscura,
    Terminal,
    Paper,
    NeonPink,
    KittyPink,
}

impl ThemePreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Oscura => "oscura",
            Self::Terminal => "terminal",
            Self::Paper => "paper",
            Self::NeonPink => "neon-pink",
            Self::KittyPink => "kitty-pink",
        }
    }

    fn from_name(raw: &str) -> Option<Self> {
        [
            Self::Oscura,
            Self::Terminal,
            Self::Paper,
            Self::NeonPink,
            Self::KittyPink,
        ]
        .into_iter()
        .find(|theme| raw.eq_ignore_ascii_case(theme.as_str()))
    }

    pub fn parse(raw: &str) -> Self {
        Self::from_name(raw).unwrap_or_default()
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

/// Persisted worktree preference for `/new` and `/fork` inside Git repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorktreePreference {
    #[default]
    Ask,
    Always,
    Never,
}

impl WorktreePreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub(super) fn parse_opt(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("ask") {
            Some(Self::Ask)
        } else if trimmed.eq_ignore_ascii_case("always") {
            Some(Self::Always)
        } else if trimmed.eq_ignore_ascii_case("never") {
            Some(Self::Never)
        } else {
            None
        }
    }

    pub fn parse(raw: &str) -> Self {
        Self::parse_opt(raw).unwrap_or(Self::Ask)
    }
}

/// Worktree preferences loaded from `[worktree]` in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeConfig {
    pub mode: WorktreePreference,
    pub clone_deps: bool,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            mode: WorktreePreference::Ask,
            clone_deps: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub server: String,
    pub field: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLocation {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for ConfigLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.path.display(), self.line, self.column)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigValueOrigin {
    File(ConfigLocation),
    Env(&'static str),
    Cli(&'static str),
    Merged(Vec<ConfigValueOrigin>),
}

impl fmt::Display for ConfigValueOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(loc) => write!(f, "{loc}"),
            Self::Env(name) => write!(f, "env:{name}"),
            Self::Cli(flag) => write!(f, "cli:{flag}"),
            Self::Merged(origins) => {
                for (idx, origin) in origins.iter().enumerate() {
                    if idx > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{origin}")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupConfigDiagnostic {
    pub io_kind: io::ErrorKind,
    pub origin: Option<ConfigValueOrigin>,
    pub message: String,
}

fn format_origin_part(origin: &ConfigValueOrigin) -> String {
    match origin {
        ConfigValueOrigin::File(loc) => loc.to_string(),
        ConfigValueOrigin::Env(name) => format!("env {name}"),
        ConfigValueOrigin::Cli(flag) => format!("cli {flag}"),
        ConfigValueOrigin::Merged(origins) => origins
            .iter()
            .map(format_origin_part)
            .collect::<Vec<_>>()
            .join(", "),
    }
}

pub(crate) fn merge_origins(
    origins: impl IntoIterator<Item = Option<ConfigValueOrigin>>,
) -> Option<ConfigValueOrigin> {
    let mut flat = Vec::new();
    fn push_unique(target: &mut Vec<ConfigValueOrigin>, origin: ConfigValueOrigin) {
        match origin {
            ConfigValueOrigin::Merged(nested) => {
                for item in nested {
                    push_unique(target, item);
                }
            }
            other => {
                if !target.contains(&other) {
                    target.push(other);
                }
            }
        }
    }
    for item in origins.into_iter().flatten() {
        push_unique(&mut flat, item);
    }
    match flat.len() {
        0 => None,
        1 => flat.into_iter().next(),
        _ => Some(ConfigValueOrigin::Merged(flat)),
    }
}

impl StartupConfigDiagnostic {
    pub fn format_single_line(&self) -> String {
        let msg = collapse_single_line(&self.message);
        match &self.origin {
            Some(ConfigValueOrigin::File(loc)) => {
                format!("{}:{}:{}: {msg}", loc.path.display(), loc.line, loc.column)
            }
            Some(ConfigValueOrigin::Env(name)) => format!("env {name}: {msg}"),
            Some(ConfigValueOrigin::Cli(flag)) => format!("cli {flag}: {msg}"),
            Some(ConfigValueOrigin::Merged(origins)) => {
                if origins.is_empty() {
                    msg
                } else {
                    let joined = origins
                        .iter()
                        .map(format_origin_part)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("merged ({joined}): {msg}")
                }
            }
            None => msg,
        }
    }
}

pub(super) fn key_hint(provider: &str) -> &'static str {
    if provider == "default" {
        "Set TANDRIO_API_KEY or add a top-level api_key string to config.toml. For unauthenticated endpoints, set auth to none."
    } else {
        "Set api_key in its [[providers]] entry in config.toml or export the variable named by api_key_env."
    }
}

pub(super) fn missing_key_message(provider: &str) -> String {
    format!(
        "missing API key for provider '{}'. {}",
        sanitize_config_diagnostic(provider),
        key_hint(provider)
    )
}

fn format_invalid_toml_detail(message: &str) -> String {
    if message == "invalid TOML" || message.starts_with("invalid TOML:") {
        message.to_string()
    } else {
        format!("invalid TOML: {message}")
    }
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("missing API key. Check api_key in config.toml or the variable named by api_key_env. For the default provider, check TANDRIO_API_KEY.")]
    MissingApiKey,
    #[error("invalid base_url. Use an absolute HTTP or HTTPS URL for base_url.")]
    BadBaseUrl(String),
    #[error("invalid models_url. Use an absolute HTTP or HTTPS URL for models_url.")]
    BadModelsUrl(String),
    #[error("unknown api. Set api to chat_completions, responses or messages.")]
    BadApi(String),
    #[error("invalid auth. Set auth to api_key or none.")]
    BadAuth,
    #[error("auth_scheme was removed. Set auth to api_key for the API default or none to disable automatic authentication.")]
    RemovedAuthScheme,
    #[error("invalid header: {}. Check the headers table for valid header names and string values.", sanitize_config_diagnostic(.0))]
    BadHeader(String),
    #[error("invalid permission rule: {0}. Correct or remove the rule in config.toml.")]
    BadPermissionRule(String),
    #[error("invalid writable root: {0}. Check the directory path in workspace.writable_roots.")]
    BadWritableRoot(String),
    #[error(
        "invalid subagent config: {0}. Correct the indicated subagent setting in config.toml."
    )]
    BadSubagentConfig(String),
    #[error("invalid tools config: {0}. Correct the indicated tool setting in config.toml.")]
    BadToolsConfig(String),
    #[error("invalid TOML. Check the syntax and field types in config.toml.")]
    InvalidToml,
    #[error(
        "{}. Correct the indicated entry in config.toml and retry.",
        format_invalid_toml_detail(message)
    )]
    InvalidTomlDetail { message: String },
    #[error("unknown model: {0}. Check the provider and model IDs in config.toml or pass --model provider/model.")]
    UnknownModel(String),
    #[error("ambiguous model: {token} ({choices}). Pass --model with one of these provider/model pairs.")]
    AmbiguousModel { token: String, choices: String },
    #[error("{0}")]
    StartupFailed(String),
    #[error("invalid ACP configuration: {}. Check the indicated ACP setting in config.toml.", sanitize_config_diagnostic(.0))]
    BadAcp(String),
    #[error("{origin}: {error}")]
    Located {
        error: Box<ConfigError>,
        origin: ConfigValueOrigin,
    },
}

impl ConfigError {
    pub fn with_origin(self, origin: ConfigValueOrigin) -> Self {
        match self {
            Self::Located { error, .. } => Self::Located { error, origin },
            other => Self::Located {
                error: Box::new(other),
                origin,
            },
        }
    }

    pub(crate) fn with_optional_origin(self, origin: Option<ConfigValueOrigin>) -> Self {
        match origin {
            Some(origin) => self.with_origin(origin),
            None => self,
        }
    }

    pub fn root(&self) -> &ConfigError {
        let mut cur = self;
        while let Self::Located { error, .. } = cur {
            cur = error;
        }
        cur
    }

    pub fn into_root(self) -> ConfigError {
        let mut cur = self;
        while let Self::Located { error, .. } = cur {
            cur = *error;
        }
        cur
    }

    pub(crate) fn into_legacy_root(self) -> ConfigError {
        match self.into_root() {
            Self::InvalidTomlDetail { .. } => Self::InvalidToml,
            other => other,
        }
    }

    pub fn origin(&self) -> Option<&ConfigValueOrigin> {
        match self {
            Self::Located { origin, .. } => Some(origin),
            _ => None,
        }
    }

    pub fn is_invalid_toml(&self) -> bool {
        matches!(
            self.root(),
            Self::InvalidToml | Self::InvalidTomlDetail { .. }
        )
    }

    pub fn io_error_kind(&self) -> io::ErrorKind {
        match self.root() {
            Self::InvalidToml
            | Self::InvalidTomlDetail { .. }
            | Self::BadBaseUrl(_)
            | Self::BadModelsUrl(_)
            | Self::BadApi(_)
            | Self::BadAuth
            | Self::RemovedAuthScheme
            | Self::BadHeader(_)
            | Self::BadPermissionRule(_)
            | Self::BadWritableRoot(_)
            | Self::BadSubagentConfig(_)
            | Self::BadToolsConfig(_)
            | Self::UnknownModel(_)
            | Self::AmbiguousModel { .. }
            | Self::BadAcp(_) => io::ErrorKind::InvalidData,
            Self::MissingApiKey | Self::StartupFailed(_) => io::ErrorKind::Other,
            Self::Located { .. } => unreachable!("root() unwraps Located"),
        }
    }

    pub fn startup_diagnostic(&self) -> StartupConfigDiagnostic {
        let origin = self.origin().cloned();
        let io_kind = self.io_error_kind();
        let message = match self.root() {
            Self::InvalidToml => "invalid TOML configuration".to_string(),
            Self::InvalidTomlDetail { message } => {
                let clean = sanitize_config_diagnostic(message);
                if clean.is_empty() {
                    "invalid TOML configuration".to_string()
                } else if clean.starts_with("invalid TOML configuration") {
                    clean
                } else if let Some(rest) = clean.strip_prefix("invalid TOML:") {
                    format!("invalid TOML configuration:{rest}")
                } else {
                    format!("invalid TOML configuration: {clean}")
                }
            }
            Self::MissingApiKey if !matches!(self.origin(), Some(ConfigValueOrigin::File(_))) => {
                missing_key_message("default")
            }
            other => {
                let clean = sanitize_config_diagnostic(&other.to_string());
                if clean.is_empty() {
                    "invalid configuration".to_string()
                } else {
                    clean
                }
            }
        };
        let message = if self.is_invalid_toml() {
            format!("{message}. Correct the indicated entry in config.toml and retry.")
        } else {
            message
        };
        StartupConfigDiagnostic {
            io_kind,
            origin,
            message,
        }
    }
}

#[derive(Default, Deserialize)]
pub(super) struct FileConfig {
    #[serde(flatten)]
    pub(super) cache: PromptCacheOverrides,
    pub(super) api: Option<String>,
    pub(super) auth: Option<String>,
    pub(super) base_url: Option<String>,
    pub(super) api_key: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) models: Vec<ModelFileEntry>,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(skip)]
    pub(super) legacy_extra_headers: BTreeMap<String, String>,
    #[serde(skip)]
    pub(super) legacy_env_http_headers: BTreeMap<String, String>,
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
    #[serde(default)]
    pub(super) worktree: WorktreeFileConfig,
}

#[derive(Default, Deserialize)]
pub(super) struct WorktreeFileConfig {
    pub(super) mode: Option<toml::Value>,
    pub(super) clone_deps: Option<toml::Value>,
}

pub(super) const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "prompt_cache",
    "supports_prompt_cache_key",
    "allow_compaction_tool_omission",
    "shared_prompt_cache",
    "supports_prompt_cache_breakpoints",
    "prompt_cache_key",
    "prompt_cache_session_header",
    "prompt_cache_mode",
    "prompt_cache_ttl",
    "prompt_cache_breakpoint",
    "api",
    "auth",
    "base_url",
    "api_key",
    "provider",
    "model",
    "models",
    "headers",
    "query_params",
    "model_discovery",
    "models_url",
    "models_inherit_request_config",
    "include_stream_options",
    "context_window",
    "max_completion_tokens",
    "auto_compact_threshold_percent",
    "permission",
    "workspace",
    "mcp_servers",
    "skills",
    "follow_up_behavior",
    "theme",
    "run_edit_cards",
    "show_timestamps",
    "background_task_auto_wake",
    "task_log_limit_mib",
    "task_log_session_limit_mib",
    "subagents",
    "tools",
    "small_model",
    "providers",
    "default_thinking_level",
    "extra_headers",
    "env_http_headers",
    "acp",
    "worktree",
];

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolsFileConfig {
    mode: Option<String>,
    eager: Option<Vec<String>>,
}

pub(super) fn parse_tools_config(
    doc: &super::ConfigDocument,
    raw: Option<toml::Value>,
) -> Result<tools::ToolsConfig, ConfigError> {
    let raw = match raw {
        None => ToolsFileConfig::default(),
        Some(value) => ToolsFileConfig::deserialize(value).map_err(|err| {
            ConfigError::BadToolsConfig(err.to_string())
                .with_optional_origin(locate_tools_deserialize_origin(doc))
        })?,
    };
    let mode = match raw.mode.as_deref() {
        Some(value) => tools::ToolsLoadMode::parse(value).map_err(|msg| {
            ConfigError::BadToolsConfig(msg)
                .with_optional_origin(doc.first_file_origin(&[&["tools", "mode"], &["tools"]]))
        })?,
        None => tools::ToolsLoadMode::Auto,
    };
    if let Some(eager) = &raw.eager {
        if eager.iter().any(|tool| tool.trim().is_empty()) {
            return Err(ConfigError::BadToolsConfig(
                "tools.eager contains an empty tool name".into(),
            )
            .with_optional_origin(doc.first_file_origin(&[&["tools", "eager"], &["tools"]])));
        }
    }
    let mut config = tools::ToolsConfig::default().with_mode(mode);
    if let Some(eager) = raw.eager {
        config = config.with_eager(eager);
    }
    Ok(config.normalized())
}

fn locate_tools_deserialize_origin(doc: &super::ConfigDocument) -> Option<ConfigValueOrigin> {
    if let Some(table) = doc
        .source()
        .get("tools")
        .and_then(toml_edit::Item::as_table_like)
    {
        if let Some((unknown_key, _)) = table
            .iter()
            .find(|(key, _)| !matches!(*key, "mode" | "eager"))
        {
            if let Some(origin) = doc.file_origin(&["tools", unknown_key]) {
                return Some(origin);
            }
        }
        if let Some(mode_item) = table.get("mode") {
            if !mode_item.is_str() {
                if let Some(origin) = doc.file_origin(&["tools", "mode"]) {
                    return Some(origin);
                }
            }
        }
        if let Some(eager_item) = table.get("eager") {
            let valid = eager_item
                .as_array()
                .is_some_and(|arr| arr.iter().all(toml_edit::Value::is_str));
            if !valid {
                if let Some(origin) = doc.file_origin(&["tools", "eager"]) {
                    return Some(origin);
                }
            }
        }
    }
    doc.file_origin(&["tools"])
}

const REDACTED: &str = "<redacted>";

/// Redact quoted string literals, URL userinfo credentials, suspected keys/tokens,
/// and multi-line parser excerpts so diagnostics remain single-line and secret-free.
pub fn sanitize_config_diagnostic(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut parts = Vec::new();
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if is_parser_excerpt_line(trimmed) {
            continue;
        }
        let cleaned = sanitize_diagnostic_line(trimmed);
        if !cleaned.is_empty() {
            parts.push(cleaned);
        }
    }
    collapse_single_line(&parts.join("; "))
}

fn is_parser_excerpt_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with('|') {
        return true;
    }
    let after_digits = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
    if after_digits.len() < trimmed.len() && after_digits.trim_start().starts_with('|') {
        return true;
    }
    if is_toml_parse_header(trimmed) {
        return true;
    }
    trimmed.contains(['^', '~'])
        && trimmed
            .chars()
            .all(|c| matches!(c, '^' | '~' | '-' | '+' | ' '))
}

fn is_toml_parse_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("TOML parse error at line ") else {
        return false;
    };
    let after_line = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if after_line.len() == rest.len() {
        return false;
    }
    let Some(rest) = after_line.strip_prefix(", column ") else {
        return false;
    };
    let after_col = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    after_col.len() < rest.len() && after_col.trim_matches(':').trim().is_empty()
}

fn sanitize_diagnostic_line(line: &str) -> String {
    let step_quotes = redact_quoted_literals(line);
    let step_urls = redact_url_userinfo(&step_quotes);
    let step_auth = redact_auth_schemes(&step_urls);
    let step_assign = redact_sensitive_assignments(&step_auth);
    let step_tools = tools::redact_sensitive_text(&step_assign).replace("[REDACTED]", REDACTED);
    let step_short_sk = redact_short_secret_tokens(&step_tools);
    collapse_single_line(&step_short_sk)
}

fn collapse_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn redact_quoted_literals(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut idx = 0;
    while idx < line.len() {
        let rest = &line[idx..];
        let ch = rest.chars().next().expect("non-empty slice");
        if ch == '`' {
            let after = &rest[1..];
            if let Some(close_rel) = after.find('`') {
                let inner = &after[..close_rel];
                if is_safe_backtick_token(inner) {
                    out.push('`');
                    out.push_str(inner);
                    out.push('`');
                } else {
                    out.push_str(REDACTED);
                }
                idx += 1 + close_rel + 1;
                continue;
            }
            out.push('`');
            idx += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let after = &rest[1..];
            let mut escaped = false;
            let mut closed_at = None;
            for (rel, c) in after.char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if quote == '"' && c == '\\' {
                    escaped = true;
                    continue;
                }
                if c == quote {
                    closed_at = Some(rel);
                    break;
                }
            }
            out.push_str(REDACTED);
            match closed_at {
                Some(close_rel) => idx += 1 + close_rel + 1,
                None => break,
            }
            continue;
        }
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn is_safe_backtick_token(inner: &str) -> bool {
    if inner.is_empty() {
        return false;
    }
    if inner.chars().count() == 1 {
        return true;
    }
    if matches!(
        inner,
        "\\n" | "\\r" | "\\t" | "\\\"" | "\\'" | "\\\\" | ".."
    ) {
        return true;
    }
    inner.len() <= 40
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !looks_like_secret_token(inner)
}

fn looks_like_secret_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.starts_with("sk-")
        || lower.starts_with("sk_")
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("ghu_")
        || lower.starts_with("ghs_")
        || lower.starts_with("ghr_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("glpat-")
        || lower.starts_with("xoxb-")
        || lower.starts_with("xoxa-")
        || lower.starts_with("xoxp-")
        || lower.starts_with("xoxr-")
        || lower.starts_with("xoxs-")
        || token.starts_with("AKIA")
        || token.starts_with("ASIA")
        || token.starts_with("AIza")
        || (token.starts_with("eyJ") && token.contains('.'))
}

fn redact_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let before = &rest[..pos];
        let scheme_valid = !before.is_empty()
            && before
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '.' | '-'))
                .next()
                .is_some_and(|scheme| {
                    scheme
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic())
                });
        out.push_str(before);
        out.push_str("://");
        let after_scheme = &rest[pos + 3..];
        if !scheme_valid {
            rest = after_scheme;
            continue;
        }
        let authority_end = after_scheme
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>' | '`')
            })
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &after_scheme[authority_end..];
    }
    out.push_str(rest);
    out
}

fn redact_auth_schemes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    while idx < text.len() {
        let rest = &text[idx..];
        let at_boundary = idx == 0
            || !text[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let matched = if at_boundary {
            if rest
                .get(..6)
                .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
            {
                Some(&rest[..6])
            } else if rest
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("basic"))
            {
                Some(&rest[..5])
            } else {
                None
            }
        } else {
            None
        };
        if let Some(scheme) = matched {
            let after_scheme = &rest[scheme.len()..];
            let ws_len = after_scheme
                .bytes()
                .take_while(|b| *b == b' ' || *b == b'\t')
                .count();
            if ws_len > 0 {
                let after_ws = &after_scheme[ws_len..];
                let tok_end = after_ws
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(
                                c,
                                '"' | '\'' | ';' | ',' | ')' | ']' | '}' | '<' | '>' | '`'
                            )
                    })
                    .unwrap_or(after_ws.len());
                let token = &after_ws[..tok_end];
                let bearer_stopword = scheme == "bearer"
                    && matches!(
                        token.to_ascii_lowercase().as_str(),
                        "of" | "the"
                            | "a"
                            | "an"
                            | "to"
                            | "for"
                            | "in"
                            | "on"
                            | "is"
                            | "with"
                            | "at"
                            | "by"
                    );
                if !token.is_empty() && !bearer_stopword {
                    out.push_str(scheme);
                    out.push(' ');
                    out.push_str(REDACTED);
                    idx += scheme.len() + ws_len + tok_end;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().expect("non-empty slice");
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn redact_sensitive_assignments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    while idx < text.len() {
        let rest = &text[idx..];
        let at_boundary = idx == 0
            || !text[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let first = rest.chars().next().expect("non-empty slice");
        if at_boundary && (first.is_ascii_alphabetic() || first == '_') {
            let key_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            let key = &rest[..key_len];
            let after_key = &rest[key_len..];
            let ws1 = after_key
                .bytes()
                .take_while(|b| *b == b' ' || *b == b'\t')
                .count();
            let after_ws1 = &after_key[ws1..];
            if let Some(sep) = after_ws1
                .bytes()
                .next()
                .filter(|b| *b == b'=' || *b == b':')
            {
                let after_sep = &after_ws1[1..];
                let ws2 = after_sep
                    .bytes()
                    .take_while(|b| *b == b' ' || *b == b'\t')
                    .count();
                let after_ws2 = &after_sep[ws2..];
                if !after_ws2.is_empty() && is_sensitive_config_key(key) {
                    let val_end = after_ws2
                        .find(|c: char| {
                            c.is_whitespace()
                                || matches!(c, '&' | ';' | ',' | ')' | ']' | '}' | '#' | '`')
                        })
                        .unwrap_or(after_ws2.len());
                    if val_end > 0 {
                        out.push_str(key);
                        out.push_str(&after_key[..ws1]);
                        out.push(sep as char);
                        out.push_str(&after_sep[..ws2]);
                        out.push_str(REDACTED);
                        idx += key_len + ws1 + 1 + ws2 + val_end;
                        continue;
                    }
                }
            }
        }
        out.push(first);
        idx += first.len_utf8();
    }
    out
}

fn is_sensitive_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace('-', "_");
    if matches!(
        lower.as_str(),
        "max_tokens" | "max_completion_tokens" | "input_tokens" | "output_tokens" | "total_tokens"
    ) {
        return false;
    }
    matches!(
        lower.as_str(),
        "api_key"
            | "apikey"
            | "x_api_key"
            | "x_auth_token"
            | "authorization"
            | "proxy_authorization"
            | "password"
            | "passwd"
            | "passphrase"
            | "secret"
            | "secrets"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "bearer_token"
            | "credential"
            | "credentials"
            | "private_key"
            | "secret_key"
            | "client_secret"
            | "prompt_cache_key"
    ) || lower.ends_with("_key")
        || lower.ends_with("_secret")
        || lower.ends_with("_token")
        || lower.ends_with("_password")
        || lower.ends_with("_credential")
}

fn redact_short_secret_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    while idx < text.len() {
        let rest = &text[idx..];
        let at_boundary = idx == 0
            || !text[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        if at_boundary
            && rest
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sk-"))
        {
            let tok_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if tok_len >= 6 {
                out.push_str(REDACTED);
                idx += tok_len;
                continue;
            }
        }
        let ch = rest.chars().next().expect("non-empty slice");
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn acp_safe_diagnostic(
    err: &ConfigError,
    mut diag: StartupConfigDiagnostic,
) -> StartupConfigDiagnostic {
    if err.is_invalid_toml() {
        return diag;
    }
    let category = match err.root() {
        ConfigError::InvalidToml | ConfigError::InvalidTomlDetail { .. } => "invalid TOML",
        ConfigError::BadBaseUrl(_) => "invalid base_url",
        ConfigError::BadModelsUrl(_) => "invalid models_url",
        ConfigError::BadApi(_) => "invalid API backend",
        ConfigError::BadAuth => "invalid auth mode",
        ConfigError::RemovedAuthScheme => "auth_scheme was removed, use auth instead",
        ConfigError::BadHeader(_) => "invalid header",
        ConfigError::MissingApiKey => "missing credentials",
        ConfigError::BadPermissionRule(_) => "invalid permission rule",
        ConfigError::BadWritableRoot(_) => "invalid writable root",
        ConfigError::BadSubagentConfig(_) => "invalid subagent configuration",
        ConfigError::BadToolsConfig(_) => "invalid tools configuration",
        ConfigError::UnknownModel(_) | ConfigError::AmbiguousModel { .. } => {
            "invalid model selection"
        }
        ConfigError::BadAcp(_) => "invalid ACP settings",
        ConfigError::StartupFailed(_) => "configuration unavailable",
        ConfigError::Located { .. } => unreachable!("root() unwraps Located"),
    };
    let hint = match err.root() {
        ConfigError::MissingApiKey => "Check api_key in config.toml or the environment variable named by api_key_env. For the default provider, check TANDRIO_API_KEY.",
        ConfigError::BadBaseUrl(_) | ConfigError::BadModelsUrl(_) => "Use an absolute HTTP or HTTPS URL in config.toml.",
        ConfigError::BadApi(_) => "Set api to chat_completions, responses or messages.",
        ConfigError::BadAuth => "Set auth to api_key or none.",
        ConfigError::BadHeader(_) => "Use a headers table with valid header names and string values.",
        ConfigError::UnknownModel(_) | ConfigError::AmbiguousModel { .. } => "Select a configured provider/model pair.",
        _ => "Check the indicated settings in config.toml and restart ACP.",
    };
    diag.message = format!("invalid ACP configuration: {category}. {hint}");
    diag
}

/// Emit a sanitized startup config error to tracing (if subscribed) and stderr.
pub fn emit_startup_config_diagnostic(err: &ConfigError, acp: bool, stderr: &mut impl io::Write) {
    let diag = if acp {
        acp_safe_diagnostic(err, err.startup_diagnostic())
    } else {
        err.startup_diagnostic()
    };
    emit_diagnostic(err, acp, diag, stderr);
}

pub(super) fn emit_diagnostic(
    err: &ConfigError,
    acp: bool,
    diag: StartupConfigDiagnostic,
    stderr: &mut impl io::Write,
) {
    let single_line = diag.format_single_line();
    let origin_label = diag
        .origin
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "none".to_string());
    tracing::error!(
        target: "tandrio::startup",
        io_kind = ?diag.io_kind,
        origin = %origin_label,
        diagnostic = %single_line,
        "{single_line}"
    );

    if !acp
        && !err.is_invalid_toml()
        && diag.origin.is_none()
        && matches!(err.root(), ConfigError::MissingApiKey)
    {
        let _ = writeln!(stderr, "missing API key for provider 'default'.");
        let _ = writeln!(stderr);
        let _ = writeln!(
            stderr,
            "Set TANDRIO_API_KEY, or add a top-level api_key string to config.toml."
        );
        let _ = writeln!(stderr, "For unauthenticated endpoints set auth = \"none\".");
        let _ = writeln!(stderr);
        let _ = writeln!(
            stderr,
            "Example config.toml (~/.tandrio/config.toml by default):"
        );
        let _ = writeln!(stderr);
        let _ = writeln!(stderr, "    api = \"chat_completions\"");
        let _ = writeln!(stderr, "    base_url = \"https://api.openai.com/v1\"");
        let _ = writeln!(stderr, "    api_key = \"...\"");
        let _ = writeln!(stderr, "    model = \"gpt-5\"");
        let _ = writeln!(stderr, "    context_window = 256000");
        let _ = writeln!(stderr, "    max_completion_tokens = 8192");
        let _ = writeln!(stderr, "    auto_compact_threshold_percent = 85");
        return;
    }

    let _ = writeln!(stderr, "{single_line}");
}

pub fn print_config_error(err: &ConfigError) {
    emit_startup_config_diagnostic(err, false, &mut io::stderr().lock());
}

pub(super) fn parse_follow_up_behavior(
    value: Option<&toml::Value>,
    warnings: &mut Vec<String>,
) -> FollowUpBehavior {
    match value {
        None => FollowUpBehavior::default(),
        Some(toml::Value::String(raw)) if raw.eq_ignore_ascii_case("steer") => {
            FollowUpBehavior::Steer
        }
        Some(toml::Value::String(raw)) if raw.eq_ignore_ascii_case("queue") => {
            FollowUpBehavior::Queue
        }
        Some(_) => {
            warnings.push("config.toml: invalid follow_up_behavior; using default 'steer'".into());
            FollowUpBehavior::default()
        }
    }
}

pub(super) fn parse_theme(
    value: Option<&toml::Value>,
    warnings: &mut Vec<String>,
) -> ThemePreference {
    let Some(value) = value else {
        return ThemePreference::default();
    };
    value
        .as_str()
        .and_then(ThemePreference::from_name)
        .unwrap_or_else(|| {
            warnings.push("config.toml: invalid theme; using default 'oscura'".into());
            ThemePreference::default()
        })
}

pub(super) fn parse_run_edit_cards(
    value: Option<&toml::Value>,
    warnings: &mut Vec<String>,
) -> RunEditCards {
    match value {
        None => RunEditCards::Expanded,
        Some(toml::Value::String(raw)) if raw.eq_ignore_ascii_case("collapsed") => {
            RunEditCards::Collapsed
        }
        Some(toml::Value::String(raw)) if raw.eq_ignore_ascii_case("expanded") => {
            RunEditCards::Expanded
        }
        Some(_) => {
            warnings.push("config.toml: invalid run_edit_cards; using default 'expanded'".into());
            RunEditCards::Expanded
        }
    }
}

pub(super) fn parse_show_timestamps(
    value: Option<&toml::Value>,
    warnings: &mut Vec<String>,
) -> ShowTimestamps {
    match value {
        None => ShowTimestamps::On,
        Some(toml::Value::String(raw)) if raw.eq_ignore_ascii_case("off") => ShowTimestamps::Off,
        Some(toml::Value::String(raw)) if raw.eq_ignore_ascii_case("on") => ShowTimestamps::On,
        Some(_) => {
            warnings.push("config.toml: invalid show_timestamps; using default 'on'".into());
            ShowTimestamps::On
        }
    }
}

pub(super) fn parse_worktree_config(raw: &WorktreeFileConfig) -> (WorktreeConfig, Vec<String>) {
    let mut warnings = Vec::new();
    let mode = match raw.mode.as_ref() {
        None => WorktreePreference::Ask,
        Some(value) => match value.as_str().and_then(WorktreePreference::parse_opt) {
            Some(mode) => mode,
            None => {
                warnings.push(
                    "config [worktree].mode must be \"ask\", \"always\", or \"never\"; defaulting to \"ask\""
                        .to_string(),
                );
                WorktreePreference::Ask
            }
        },
    };
    let clone_deps = match raw.clone_deps.as_ref() {
        None => true,
        Some(value) => match value.as_bool() {
            Some(b) => b,
            None => {
                warnings.push(
                    "config [worktree].clone_deps must be a boolean; defaulting to true"
                        .to_string(),
                );
                true
            }
        },
    };
    (WorktreeConfig { mode, clone_deps }, warnings)
}

pub(super) fn parse_file(doc: &super::ConfigDocument) -> Result<FileConfig, ConfigError> {
    doc.decode()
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
    fn follow_up_behavior_defaults_to_steer() {
        assert_eq!(FollowUpBehavior::default(), FollowUpBehavior::Steer);
        for raw in ["", "nope", "steer"] {
            assert_eq!(FollowUpBehavior::parse(raw), FollowUpBehavior::Steer);
        }
        assert_eq!(FollowUpBehavior::parse("QUEUE"), FollowUpBehavior::Queue);
    }

    #[test]
    fn follow_up_behavior_config_honors_queue_and_warns_on_invalid_values() {
        for (value, expected, warn) in [
            (None, FollowUpBehavior::Steer, false),
            (Some("\"steer\""), FollowUpBehavior::Steer, false),
            (Some("\"queue\""), FollowUpBehavior::Queue, false),
            (Some("\"unknown\""), FollowUpBehavior::Steer, true),
            (Some("true"), FollowUpBehavior::Steer, true),
            (Some("1"), FollowUpBehavior::Steer, true),
        ] {
            let toml = value.map(|v| format!("follow_up_behavior = {v}\n"));
            let cfg = load_config(&settings_cli(), &settings_env(), toml.as_deref()).unwrap();
            assert_eq!(cfg.follow_up_behavior, expected, "{value:?}");
            assert_eq!(
                cfg.catalog
                    .warnings
                    .iter()
                    .any(|w| w.contains("invalid follow_up_behavior; using default 'steer'")),
                warn,
                "{value:?}"
            );
        }
    }

    #[test]
    fn settings_theme_names_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
        for (name, expected) in [
            ("oscura", ThemePreference::Oscura),
            ("terminal", ThemePreference::Terminal),
            ("paper", ThemePreference::Paper),
            ("neon-pink", ThemePreference::NeonPink),
            ("kitty-pink", ThemePreference::KittyPink),
        ] {
            crate::write_top_level_string(&path, "theme", expected.as_str()).unwrap();
            let toml = std::fs::read_to_string(&path).unwrap();
            assert!(toml.contains("model = \"gpt-5\""));
            let cfg = load_config(&settings_cli(), &settings_env(), Some(&toml)).unwrap();
            assert_eq!(cfg.theme, expected);
            assert_eq!(cfg.theme.as_str(), name);
            assert_eq!(ThemePreference::parse(&name.to_ascii_uppercase()), expected);
        }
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

    #[test]
    fn worktree_config_invalid_values_fall_back_with_warnings() {
        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some("[worktree]\nmode = \"bogus\"\nclone_deps = \"yes\"\n"),
        )
        .expect("invalid worktree values should fall back with warnings");
        assert_eq!(cfg.worktree.mode, super::WorktreePreference::Ask);
        assert!(cfg.worktree.clone_deps);
        assert!(
            cfg.catalog
                .warnings
                .iter()
                .any(|w| w.contains("[worktree].mode")),
            "{:?}",
            cfg.catalog.warnings
        );
        assert!(
            cfg.catalog
                .warnings
                .iter()
                .any(|w| w.contains("[worktree].clone_deps")),
            "{:?}",
            cfg.catalog.warnings
        );

        let valid = load_config(
            &settings_cli(),
            &settings_env(),
            Some("[worktree]\nmode = \"always\"\nclone_deps = false\n"),
        )
        .unwrap();
        assert_eq!(valid.worktree.mode, super::WorktreePreference::Always);
        assert!(!valid.worktree.clone_deps);
        assert!(
            valid
                .catalog
                .warnings
                .iter()
                .all(|w| !w.contains("[worktree]")),
            "{:?}",
            valid.catalog.warnings
        );
    }
}
