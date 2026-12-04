use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agent::{AgentRole, RoleCatalog, RoleOutputFieldType, RoleOutputSchema};
use mcp::{
    resolve_http_config, McpServerConfig, DEFAULT_STARTUP_TIMEOUT_SEC, DEFAULT_TOOL_TIMEOUT_SEC,
    MAX_TIMEOUT_SEC, MIN_TIMEOUT_SEC,
};
use protocol::{clamp_thinking_level, default_auth_scheme, ApiBackend, AuthScheme, ThinkingLevel};
use sampler::{
    validate_header, validate_http_url, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
    DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS,
};
use serde::Deserialize;
use skills::SkillsConfig;
use tools::{
    canonicalize_nearest_existing, default_sensitive_rules, BashEnforcement, PermissionPolicy,
    PermissionRule, SessionPolicy, WaitBounds,
};

use clap::Parser;
use shell::{
    definition_fingerprint, ConfigRef, ConfigSourceRef, CredentialRef, ProviderOrigin,
    SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};

mod prompt_cache;
use prompt_cache::merge_cache_overrides;
pub(crate) use prompt_cache::resolve_catalog_cache;
pub(crate) use prompt_cache::{resolve_prompt_cache, route_cache_diagnostic};
use protocol::{PromptCacheOverrides, PromptCachePolicy};

use crate::cli::Cli;

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub(crate) const DEFAULT_MODEL: &str = "gpt-5";
const ENDPOINT_OVERRIDE_NOTICE: &str = "endpoint override applies to provider default";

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
    pub parallel_tool_calls: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogLoad {
    pub entries: Vec<ModelCatalogEntry>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub prompt_cache: PromptCachePolicy,
    pub prompt_cache_overrides: PromptCacheOverrides,
    pub id: String,
    pub name: String,
    pub headers: Vec<(String, String)>,
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
    pub parallel_tool_calls: Option<bool>,
    pub accepts_images: bool,
    pub reasoning: bool,
    pub startup_thinking: Option<ThinkingLevel>,
    pub thinking_map: BTreeMap<ThinkingLevel, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDefinition {
    pub prompt_cache_overrides: PromptCacheOverrides,
    pub route_name: String,
    pub api: ApiBackend,
    pub base_url: String,
    pub auth: AuthScheme,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub query_params: Vec<(String, String)>,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    pub models_inherit_request_config: bool,
    pub include_stream_options: bool,
    pub models: Vec<ModelCapabilities>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCatalog {
    pub prompt_cache_enabled: bool,
    pub providers: Vec<ProviderDefinition>,
    pub warnings: Vec<String>,
    pub default_thinking_level: ThinkingLevel,
    /// Positive top-level `context_window`. Step 4 for implicit models that omit the field.
    pub implicit_context_window: Option<u64>,
    /// Positive top-level `max_completion_tokens`. Same step-4 rule as the context window.
    pub implicit_max_completion_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelTokenError {
    Unknown { token: String },
    Ambiguous { token: String, choices: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub route_name: String,
    pub model: ModelCapabilities,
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
    #[error(
        "env_http_headers: environment variable {var} for header {header} is not set or is empty"
    )]
    MissingEnvVar { header: String, var: String },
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

#[derive(Default, Deserialize)]
struct FileConfig {
    #[serde(flatten)]
    cache: PromptCacheOverrides,
    api: Option<String>,
    auth_scheme: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    #[serde(default)]
    models: Vec<ModelFileEntry>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    query_params: BTreeMap<String, String>,
    model_discovery: Option<bool>,
    models_url: Option<String>,
    models_inherit_request_config: Option<bool>,
    include_stream_options: Option<bool>,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
    auto_compact_threshold_percent: Option<u8>,
    #[serde(default)]
    permission: PermissionFileConfig,
    #[serde(default)]
    workspace: WorkspaceFileConfig,
    #[serde(default)]
    mcp_servers: BTreeMap<String, toml::Value>,
    #[serde(default)]
    skills: SkillsConfig,
    #[serde(default)]
    follow_up_behavior: Option<toml::Value>,
    #[serde(default)]
    theme: Option<toml::Value>,
    #[serde(default)]
    run_edit_cards: Option<toml::Value>,
    #[serde(default)]
    show_timestamps: Option<toml::Value>,
    #[serde(default)]
    background_task_auto_wake: Option<bool>,
    task_log_limit_mib: Option<u64>,
    task_log_session_limit_mib: Option<u64>,
    #[serde(default)]
    subagents: Option<toml::Value>,
    #[serde(default)]
    tools: Option<toml::Value>,
    #[serde(default)]
    small_model: Option<toml::Value>,
}

struct SmallModelFileConfig {
    provider: String,
    model: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolsFileConfig {
    mode: Option<String>,
    eager: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentsFileConfig {
    max_resident: Option<usize>,
    wait_min_ms: Option<u64>,
    wait_default_ms: Option<u64>,
    wait_max_ms: Option<u64>,
    #[serde(default)]
    roles: BTreeMap<String, SubagentRoleFileConfig>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentRoleFileConfig {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    instructions: String,
    #[serde(alias = "tools")]
    allowed_tools: Option<Vec<String>>,
    disallowed_tools: Option<Vec<String>>,
    #[serde(alias = "model")]
    default_model: Option<String>,
    #[serde(
        alias = "reasoning_effort",
        alias = "thinking-level",
        alias = "thinking_level"
    )]
    default_reasoning_effort: Option<String>,
    #[serde(default)]
    can_delegate: bool,
    can_background_bash: Option<bool>,
    max_turns: Option<u32>,
    prompt_mode: Option<String>,
    fork_turns: Option<String>,
    output: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Clone, Default, Deserialize)]
struct ModelFileEntry {
    #[serde(flatten)]
    cache: PromptCacheOverrides,
    #[serde(default)]
    id: String,
    name: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    input: Option<Vec<String>>,
    #[serde(default)]
    reasoning: bool,
    thinking_level: Option<String>,
    thinking_level_map: Option<BTreeMap<String, String>>,
}

#[derive(Default, Deserialize)]
struct ProviderFile {
    #[serde(flatten)]
    cache: PromptCacheOverrides,
    #[serde(default)]
    id: String,
    api: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    auth_scheme: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    query_params: BTreeMap<String, String>,
    model_discovery: Option<bool>,
    models_url: Option<String>,
    models_inherit_request_config: Option<bool>,
    include_stream_options: Option<bool>,
    #[serde(default)]
    models: Vec<ModelFileEntry>,
}

#[derive(Default, Deserialize)]
pub(crate) struct CatalogFile {
    #[serde(flatten)]
    cache: PromptCacheOverrides,
    api: Option<String>,
    auth_scheme: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    #[serde(default)]
    models: Vec<ModelFileEntry>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    query_params: BTreeMap<String, String>,
    model_discovery: Option<bool>,
    models_url: Option<String>,
    models_inherit_request_config: Option<bool>,
    include_stream_options: Option<bool>,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
    default_thinking_level: Option<toml::Value>,
    #[serde(default)]
    providers: Vec<ProviderFile>,
}

#[derive(Default, Deserialize)]
struct PermissionFileConfig {
    #[serde(default)]
    rules: Vec<PermissionRule>,
    #[serde(default)]
    disable_default_deny: bool,
}

#[derive(Deserialize)]
struct WorkspaceFileConfig {
    #[serde(default)]
    writable_roots: Vec<PathBuf>,
    #[serde(default = "default_enforce_boundary")]
    enforce_boundary: bool,
    #[serde(default)]
    bash_requires_sandbox: bool,
}

impl Default for WorkspaceFileConfig {
    fn default() -> Self {
        Self {
            writable_roots: Vec::new(),
            enforce_boundary: true,
            bash_requires_sandbox: false,
        }
    }
}

fn default_enforce_boundary() -> bool {
    true
}

pub fn config_path(home: &Path) -> PathBuf {
    home.join(".tandrio").join("config.toml")
}

/// Trusted ACP deployment. Session requests cannot replace these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpConfig {
    pub limits: acp::ServerLimits,
    pub workspace_profiles: Vec<WorkspaceProfileConfig>,
    pub active_profile: String,
    pub helper: Option<HelperBinding>,
    pub secure_entry_url: Option<acp::SecureEntryUrl>,
    pub state_dir: PathBuf,
}

#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceProfileConfig {
    pub name: String,
    pub namespace: String,
    /// Extra writable roots merged into each session policy.
    pub writable_roots: Vec<PathBuf>,
    /// Trusted remote roots, set by the deployment rather than session requests.
    pub trusted_roots: Vec<PathBuf>,
    /// Configured stdio command and static arguments for the private workspace service.
    pub service: Option<PathBuf>,
    pub service_args: Vec<String>,
}

impl std::fmt::Debug for WorkspaceProfileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceProfileConfig")
            .field("name", &self.name)
            .field("namespace", &self.namespace)
            .field("writable_roots", &self.writable_roots)
            .field("trusted_roots", &self.trusted_roots)
            .field("service", &self.service)
            .field("service_args", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperBinding {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub shared_root: Option<PathBuf>,
}

impl AcpConfig {
    pub fn active(&self) -> Result<&WorkspaceProfileConfig, ConfigError> {
        self.workspace_profiles
            .iter()
            .find(|profile| profile.name == self.active_profile)
            .ok_or_else(|| {
                ConfigError::BadAcp(format!("unknown profile '{}'", self.active_profile))
            })
    }
}

/// Parse `[acp]` from the same file as the model config. Missing table uses defaults.
/// This does not read credentials or contact a model endpoint.
pub fn load_acp_config(
    text: Option<&str>,
    state_dir: &Path,
    config_dir: Option<&Path>,
) -> Result<AcpConfig, ConfigError> {
    if !state_dir.is_absolute() {
        return Err(ConfigError::BadAcp(
            "state directory must be an absolute path".into(),
        ));
    }
    let parsed: AcpFileRoot = match text {
        Some(text) => {
            toml::from_str(text).map_err(|_| ConfigError::BadAcp("invalid [acp]".into()))?
        }
        None => AcpFileRoot::default(),
    };
    let section = parsed.acp.unwrap_or_default();
    let mut limits = acp::ServerLimits::default();
    apply_limit(
        &mut limits.frame_bytes,
        section.limits.frame_bytes,
        "frame_bytes",
    )?;
    apply_limit(
        &mut limits.text_bytes,
        section.limits.text_bytes,
        "text_bytes",
    )?;
    apply_limit(
        &mut limits.metadata_bytes,
        section.limits.metadata_bytes,
        "metadata_bytes",
    )?;
    apply_limit(
        &mut limits.max_blocks,
        section.limits.max_blocks,
        "max_blocks",
    )?;
    apply_limit(
        &mut limits.image_raw_bytes,
        section.limits.image_raw_bytes,
        "image_raw_bytes",
    )?;
    apply_limit(
        &mut limits.attachment_raw_bytes,
        section.limits.attachment_raw_bytes,
        "attachment_raw_bytes",
    )?;
    apply_limit(
        &mut limits.max_images,
        section.limits.max_images,
        "max_images",
    )?;
    apply_limit(
        &mut limits.resident_sessions,
        section.limits.resident_sessions,
        "resident_sessions",
    )?;
    apply_limit(
        &mut limits.parallel_foreground_turns,
        section.limits.parallel_foreground_turns,
        "parallel_foreground_turns",
    )?;
    apply_limit(
        &mut limits.outbound_items,
        section.limits.outbound_items,
        "outbound_items",
    )?;
    apply_limit(
        &mut limits.outbound_bytes,
        section.limits.outbound_bytes,
        "outbound_bytes",
    )?;
    apply_limit(
        &mut limits.permissions_per_session,
        section.limits.permissions_per_session,
        "permissions_per_session",
    )?;
    apply_limit(
        &mut limits.reverse_rpcs_per_connection,
        section.limits.reverse_rpcs_per_connection,
        "reverse_rpcs_per_connection",
    )?;
    apply_duration(
        &mut limits.short_rpc,
        section.limits.short_rpc_ms,
        "short_rpc_ms",
    )?;
    apply_duration(
        &mut limits.output_idle,
        section.limits.output_idle_ms,
        "output_idle_ms",
    )?;
    apply_duration(
        &mut limits.cleanup_soft,
        section.limits.cleanup_soft_ms,
        "cleanup_soft_ms",
    )?;
    apply_duration(
        &mut limits.cleanup_hard,
        section.limits.cleanup_hard_ms,
        "cleanup_hard_ms",
    )?;
    let workspace_profiles = if section.workspace_profiles.is_empty() {
        vec![WorkspaceProfileConfig {
            name: "local".into(),
            namespace: "native".into(),
            writable_roots: Vec::new(),
            trusted_roots: Vec::new(),
            service: None,
            service_args: Vec::new(),
        }]
    } else {
        let mut profiles = Vec::new();
        let mut names = BTreeSet::new();
        for profile in section.workspace_profiles {
            validate_profile_name(&profile.name)?;
            validate_namespace(&profile.namespace)?;
            if !names.insert(profile.name.clone()) {
                return Err(ConfigError::BadAcp(format!(
                    "duplicate workspace profile '{}'",
                    profile.name
                )));
            }
            let remote = !matches!(profile.namespace.as_str(), "native" | "local");
            let service = match profile.service {
                Some(path) => Some(resolve_config_path(config_dir, &path)?),
                None => None,
            };
            if remote && service.is_none() {
                return Err(ConfigError::BadAcp(
                    "remote workspace service is required".into(),
                ));
            }
            let mut trusted_roots = Vec::new();
            for root in profile.trusted_roots {
                if !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "trusted workspace roots must be absolute".into(),
                    ));
                }
                let root = protocol::workspace::normalize_lexically(&root);
                if !trusted_roots.contains(&root) {
                    trusted_roots.push(root);
                }
            }
            if remote && trusted_roots.is_empty() {
                return Err(ConfigError::BadAcp(
                    "remote workspace trusted roots are required".into(),
                ));
            }
            let mut writable_roots = Vec::new();
            for root in profile.writable_roots {
                if remote && !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "remote writable roots must be absolute".into(),
                    ));
                }
                let root = if root.is_absolute() {
                    root
                } else {
                    let Some(dir) = config_dir else {
                        return Err(ConfigError::BadAcp(
                            "relative writable root requires a config directory".into(),
                        ));
                    };
                    dir.join(root)
                };
                if !root.is_absolute() {
                    return Err(ConfigError::BadAcp(
                        "workspace writable root must be absolute".into(),
                    ));
                }
                let root = if remote {
                    protocol::workspace::normalize_lexically(&root)
                } else {
                    root
                };
                if remote
                    && !trusted_roots
                        .iter()
                        .any(|trusted| root.starts_with(trusted))
                {
                    return Err(ConfigError::BadAcp(
                        "remote writable root is outside trusted roots".into(),
                    ));
                }
                writable_roots.push(root);
            }
            profiles.push(WorkspaceProfileConfig {
                name: profile.name,
                namespace: profile.namespace,
                writable_roots,
                trusted_roots,
                service,
                service_args: profile.service_args,
            });
        }
        profiles
    };
    let active_profile = section
        .active_profile
        .unwrap_or_else(|| workspace_profiles[0].name.clone());
    if !workspace_profiles
        .iter()
        .any(|profile| profile.name == active_profile)
    {
        return Err(ConfigError::BadAcp(format!(
            "unknown profile '{active_profile}'"
        )));
    }
    let helper = match section.helper {
        Some(helper) => {
            let program = resolve_config_path(config_dir, &helper.program)?;
            if helper
                .shared_root
                .as_ref()
                .is_some_and(|root| !root.is_absolute())
            {
                return Err(ConfigError::BadAcp(
                    "helper shared_root must be an absolute path".into(),
                ));
            }
            Some(HelperBinding {
                program,
                args: helper.args,
                shared_root: helper.shared_root,
            })
        }
        None => None,
    };
    let secure_entry_url = section
        .secure_entry_url
        .as_deref()
        .map(acp::SecureEntryUrl::parse)
        .transpose()
        .map_err(|_| ConfigError::BadAcp("invalid secure entry URL".into()))?;
    Ok(AcpConfig {
        limits,
        workspace_profiles,
        active_profile,
        helper,
        secure_entry_url,
        state_dir: state_dir.to_path_buf(),
    })
}

fn resolve_config_path(config_dir: Option<&Path>, path: &Path) -> Result<PathBuf, ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(ConfigError::BadAcp("path is empty".into()));
    }
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let Some(dir) = config_dir else {
        return Err(ConfigError::BadAcp(
            "relative path requires a config directory".into(),
        ));
    };
    Ok(dir.join(path))
}

fn validate_profile_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_control) {
        return Err(ConfigError::BadAcp("invalid workspace profile name".into()));
    }
    Ok(())
}

fn validate_namespace(namespace: &str) -> Result<(), ConfigError> {
    if namespace.is_empty() || namespace.chars().any(char::is_control) {
        return Err(ConfigError::BadAcp("invalid workspace namespace".into()));
    }
    Ok(())
}

fn apply_limit(slot: &mut usize, value: Option<u64>, name: &str) -> Result<(), ConfigError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value == 0 {
        return Err(ConfigError::BadAcp(format!("{name} must be positive")));
    }
    *slot =
        usize::try_from(value).map_err(|_| ConfigError::BadAcp(format!("{name} is too large")))?;
    Ok(())
}

fn apply_duration(
    slot: &mut std::time::Duration,
    value: Option<u64>,
    name: &str,
) -> Result<(), ConfigError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value == 0 {
        return Err(ConfigError::BadAcp(format!("{name} must be positive")));
    }
    *slot = std::time::Duration::from_millis(value);
    Ok(())
}

#[derive(Default, Deserialize)]
struct AcpFileRoot {
    #[serde(default)]
    acp: Option<AcpFileSection>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpFileSection {
    #[serde(default)]
    limits: AcpLimitFile,
    #[serde(default)]
    workspace_profiles: Vec<WorkspaceProfileFile>,
    active_profile: Option<String>,
    helper: Option<HelperFile>,
    secure_entry_url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpLimitFile {
    frame_bytes: Option<u64>,
    text_bytes: Option<u64>,
    metadata_bytes: Option<u64>,
    max_blocks: Option<u64>,
    image_raw_bytes: Option<u64>,
    attachment_raw_bytes: Option<u64>,
    max_images: Option<u64>,
    resident_sessions: Option<u64>,
    parallel_foreground_turns: Option<u64>,
    outbound_items: Option<u64>,
    outbound_bytes: Option<u64>,
    permissions_per_session: Option<u64>,
    reverse_rpcs_per_connection: Option<u64>,
    short_rpc_ms: Option<u64>,
    output_idle_ms: Option<u64>,
    cleanup_soft_ms: Option<u64>,
    cleanup_hard_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceProfileFile {
    name: String,
    #[serde(default = "default_native_namespace")]
    namespace: String,
    #[serde(default)]
    writable_roots: Vec<PathBuf>,
    #[serde(default)]
    trusted_roots: Vec<PathBuf>,
    service: Option<PathBuf>,
    #[serde(default)]
    service_args: Vec<String>,
}

fn default_native_namespace() -> String {
    "native".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperFile {
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    shared_root: Option<PathBuf>,
}

/// Load `[[models]]` from `path`. Missing file or empty catalog → `current_model`.
pub fn load_model_catalog(path: &Path, current_model: &str) -> Result<ModelCatalogLoad, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(fallback_model_catalog(current_model));
        }
        Err(err) => return Err(err.to_string()),
    };
    let file: FileConfig = toml::from_str(&raw).map_err(|_| "invalid TOML".to_string())?;
    model_catalog_from_file(file.models, current_model)
}

fn fallback_model_catalog(current_model: &str) -> ModelCatalogLoad {
    ModelCatalogLoad {
        entries: vec![ModelCatalogEntry {
            id: current_model.to_string(),
            name: current_model.to_string(),
            context_window: None,
            max_completion_tokens: None,
            parallel_tool_calls: None,
        }],
        warnings: Vec::new(),
    }
}

fn model_catalog_from_file(
    models: Vec<ModelFileEntry>,
    current_model: &str,
) -> Result<ModelCatalogLoad, String> {
    if models.is_empty() {
        return Ok(fallback_model_catalog(current_model));
    }

    let mut entries: Vec<ModelCatalogEntry> = Vec::new();
    let mut warnings = Vec::new();
    let mut warned = BTreeSet::new();
    for model in models {
        let Some(id) = nonempty(Some(&model.id)) else {
            continue;
        };
        let name = model
            .name
            .as_deref()
            .and_then(|name| nonempty(Some(name)))
            .unwrap_or_else(|| id.clone());
        let entry = ModelCatalogEntry {
            id: id.clone(),
            name,
            context_window: model.context_window,
            max_completion_tokens: model.max_completion_tokens,
            parallel_tool_calls: model.parallel_tool_calls,
        };
        if let Some(existing) = entries.iter_mut().find(|item| item.id == id) {
            if warned.insert(id.clone()) {
                warnings.push(format!("duplicate model id: {id}"));
            }
            *existing = entry;
        } else {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return Err("no valid model ids".into());
    }
    Ok(ModelCatalogLoad { entries, warnings })
}

pub(crate) const CONNECTION_KEYS: &[&str] = &[
    "api",
    "base_url",
    "api_key",
    "auth_scheme",
    "headers",
    "query_params",
    "model_discovery",
    "models_url",
    "models_inherit_request_config",
    "include_stream_options",
    "models",
    "context_window",
    "max_completion_tokens",
];

/// Parsing metadata may defer credentials; all execution paths remain strict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialPolicy {
    RequireCredentials,
    AllowMissingCredentials,
}
impl CredentialPolicy {
    fn requires_credentials(self) -> bool {
        self == Self::RequireCredentials
    }
}

/// Parse `[[providers]]` plus the implicit `default` provider.
/// An empty `providers` list is success. Invalid TOML fails the file.
pub fn load_provider_catalog(
    file_text: Option<&str>,
    implicit_model_id: &str,
) -> Result<ProviderCatalog, ConfigError> {
    let mut catalog = load_provider_catalog_with_key(
        file_text,
        implicit_model_id,
        env_nonempty("TANDRIO_API_KEY"),
        CredentialPolicy::RequireCredentials,
    )?;
    resolve_catalog_cache(&mut catalog);
    Ok(catalog)
}

/// Catalog a `/model` reload installs. Startup endpoint overrides stay on
/// implicit `default`; named providers come from the file.
pub fn load_process_catalog(
    file_text: Option<&str>,
    cli: &Cli,
    env: &EnvSnapshot,
) -> Result<ProviderCatalog, ConfigError> {
    load_process_catalog_with_policy(
        file_text,
        cli,
        env,
        CredentialPolicy::RequireCredentials,
        None,
    )
}

pub(crate) fn load_process_catalog_with_policy(
    file_text: Option<&str>,
    cli: &Cli,
    env: &EnvSnapshot,
    policy: CredentialPolicy,
    selected_provider: Option<&str>,
) -> Result<ProviderCatalog, ConfigError> {
    let doc = match file_text {
        Some(text) => Some(
            text.parse::<toml_edit::DocumentMut>()
                .map_err(|_| ConfigError::InvalidToml)?,
        ),
        None => None,
    };
    let has_providers = doc.as_ref().and_then(|doc| doc.get("providers")).is_some();
    let configured_ids = match doc.as_ref() {
        Some(doc) => configured_provider_ids(doc),
        None => Vec::new(),
    };
    let file_synthesizes_default = match doc.as_ref() {
        None => true,
        Some(doc) => doc.get("providers").is_none() || has_connection_key(doc),
    };
    let endpoint_override_requested = nonempty(cli.api.as_deref()).is_some()
        || nonempty(cli.base_url.as_deref()).is_some()
        || nonempty(env.base_url.as_deref()).is_some();
    let mut route_names = Vec::new();
    if !has_providers || file_synthesizes_default || endpoint_override_requested {
        route_names.push("default".to_string());
    }
    route_names.extend(configured_ids);
    let (catalog_file, _warnings) = match file_text {
        Some(text) => catalog_file_lenient(text)?,
        None => (CatalogFile::default(), Vec::new()),
    };
    let mut file = file_config_from_catalog(&catalog_file);
    if let Some(doc) = doc.as_ref() {
        file.provider = top_level_text(doc, "provider");
        file.model = top_level_text(doc, "model");
    }
    let implicit_model_id = synthesis_model_id(cli, env, &file, &route_names);
    let mut catalog =
        load_provider_catalog_with_key(file_text, &implicit_model_id, env.api_key.clone(), policy)?;
    apply_process_endpoint(
        &mut catalog,
        &file,
        cli,
        env,
        has_providers,
        &implicit_model_id,
        policy,
    )?;
    let rejected = resolve_catalog_cache(&mut catalog);
    if let Some(selected) = selected_provider {
        if let Some((_, error)) = rejected
            .into_iter()
            .find(|((provider, _), _)| provider == selected)
        {
            return Err(error);
        }
    }
    if catalog.providers.is_empty() {
        return Err(empty_catalog_error(&catalog.warnings));
    }
    Ok(catalog)
}

fn load_provider_catalog_with_key(
    file_text: Option<&str>,
    implicit_model_id: &str,
    implicit_env_key: Option<String>,
    policy: CredentialPolicy,
) -> Result<ProviderCatalog, ConfigError> {
    let (file, synthesize_default, mut parse_warnings) = match file_text {
        None => (CatalogFile::default(), true, Vec::new()),
        Some(text) => {
            let doc: toml_edit::DocumentMut = text.parse().map_err(|_| ConfigError::InvalidToml)?;
            let synthesize_default = doc.get("providers").is_none() || has_connection_key(&doc);
            let (file, warnings) = catalog_file_lenient(text)?;
            (file, synthesize_default, warnings)
        }
    };
    let mut catalog = assemble_catalog(
        file,
        synthesize_default,
        implicit_model_id,
        implicit_env_key.as_deref(),
        policy,
    );
    catalog.warnings.append(&mut parse_warnings);
    Ok(catalog)
}

/// Syntax errors fail the file. A bad typed field drops that provider or model.
fn catalog_file_lenient(text: &str) -> Result<(CatalogFile, Vec<String>), ConfigError> {
    let mut warnings = Vec::new();
    let root: toml::Value = toml::from_str(text).map_err(|_| ConfigError::InvalidToml)?;
    let mut table = match root {
        toml::Value::Table(table) => table,
        _ => return Err(ConfigError::InvalidToml),
    };
    collect_legacy_header_warnings(&mut table, "default", &mut warnings);
    let providers = table.remove("providers");
    let models = table.remove("models");
    strip_bad_number(&mut table, "context_window", &mut warnings);
    strip_bad_number(&mut table, "max_completion_tokens", &mut warnings);
    strip_bad_number(&mut table, "auto_compact_threshold_percent", &mut warnings);
    let mut file = CatalogFile::deserialize(toml::Value::Table(table))
        .map_err(|_| ConfigError::InvalidToml)?;
    file.models = model_entries(models, "", &mut warnings);
    file.providers = provider_entries(providers, &mut warnings);
    Ok((file, warnings))
}

fn collect_legacy_header_warnings(
    table: &mut toml::map::Map<String, toml::Value>,
    route_name: &str,
    warnings: &mut Vec<String>,
) {
    if table.remove("extra_headers").is_some() {
        warnings.push(format!(
            "provider {route_name}: extra_headers is no longer supported; use headers"
        ));
    }
    if table.remove("env_http_headers").is_some() {
        warnings.push(format!(
            "provider {route_name}: env_http_headers is no longer supported; use headers with an environment variable name as the value"
        ));
    }
}

/// Local source values for verified child recovery and ACP-discovered models.
pub(crate) fn cache_source(text: Option<&str>) -> Result<CatalogFile, ConfigError> {
    match text {
        Some(text) => catalog_file_lenient(text).map(|(source, _)| source),
        None => Ok(CatalogFile::default()),
    }
}

impl CatalogFile {
    pub(crate) fn cache_enabled(&self) -> bool {
        self.cache.prompt_cache.unwrap_or(true)
    }

    pub(crate) fn local(&self, provider_id: &str, model_id: &str) -> PromptCacheOverrides {
        let (provider, models) = if provider_id == "default" {
            (
                PromptCacheOverrides {
                    prompt_cache: None,
                    ..self.cache.clone()
                },
                &self.models,
            )
        } else if let Some(provider) = self.providers.iter().find(|p| p.id == provider_id) {
            (provider.cache.clone(), &provider.models)
        } else {
            return PromptCacheOverrides::default();
        };
        match models
            .iter()
            .rev()
            .find(|model| model.id.trim() == model_id)
        {
            Some(model) => merge_cache_overrides(&provider, &model.cache),
            None => provider,
        }
    }
}

fn strip_bad_number(
    table: &mut toml::map::Map<String, toml::Value>,
    key: &str,
    warnings: &mut Vec<String>,
) {
    let Some(value) = table.get(key) else {
        return;
    };
    let fits = match value.as_integer() {
        Some(number) if number >= 0 => {
            if key == "auto_compact_threshold_percent" {
                u8::try_from(number).is_ok()
            } else if key == "max_completion_tokens" {
                u32::try_from(number).is_ok()
            } else {
                u64::try_from(number).is_ok()
            }
        }
        _ => false,
    };
    if !fits {
        table.remove(key);
        warnings.push(format!("invalid {key}"));
    }
}

fn provider_entries(value: Option<toml::Value>, warnings: &mut Vec<String>) -> Vec<ProviderFile> {
    let Some(value) = value else {
        return Vec::new();
    };
    let toml::Value::Array(entries) = value else {
        warnings.push("invalid provider".to_string());
        return Vec::new();
    };
    let mut providers = Vec::new();
    for entry in entries {
        let toml::Value::Table(mut table) = entry else {
            warnings.push("invalid provider".to_string());
            continue;
        };
        let models = table.remove("models");
        let id = table
            .get("id")
            .and_then(toml::Value::as_str)
            .unwrap_or("")
            .to_string();
        let route_name = if id.trim().is_empty() {
            "<unknown>"
        } else {
            id.as_str()
        };
        collect_legacy_header_warnings(&mut table, route_name, warnings);
        let mut provider = match ProviderFile::deserialize(toml::Value::Table(table)) {
            Ok(provider) => provider,
            Err(_) => {
                warnings.push(if id.is_empty() {
                    "invalid provider".to_string()
                } else {
                    format!("invalid provider: {id}")
                });
                continue;
            }
        };
        provider.models = model_entries(models, &provider.id, warnings);
        providers.push(provider);
    }
    providers
}

fn model_entries(
    value: Option<toml::Value>,
    provider_id: &str,
    warnings: &mut Vec<String>,
) -> Vec<ModelFileEntry> {
    let Some(value) = value else {
        return Vec::new();
    };
    let toml::Value::Array(entries) = value else {
        warnings.push(invalid_model_warning(provider_id, ""));
        return Vec::new();
    };
    let mut models = Vec::new();
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(toml::Value::as_str)
            .unwrap_or("")
            .to_string();
        match ModelFileEntry::deserialize(entry) {
            Ok(model) => models.push(model),
            Err(_) => warnings.push(invalid_model_warning(provider_id, &id)),
        }
    }
    models
}

fn invalid_model_warning(provider_id: &str, id: &str) -> String {
    if id.is_empty() {
        "invalid model".to_string()
    } else if provider_id.is_empty() {
        format!("invalid model: {id}")
    } else {
        format!("invalid model: {provider_id}/{id}")
    }
}

fn has_connection_key(doc: &toml_edit::DocumentMut) -> bool {
    CONNECTION_KEYS.iter().any(|key| doc.get(key).is_some())
}

fn assemble_catalog(
    file: CatalogFile,
    synthesize_default: bool,
    implicit_model_id: &str,
    implicit_env_key: Option<&str>,
    policy: CredentialPolicy,
) -> ProviderCatalog {
    let mut warnings = Vec::new();
    let default_thinking_level =
        parse_default_thinking_level(file.default_thinking_level.as_ref(), &mut warnings);
    let global_cache = file.cache.prompt_cache.unwrap_or(true);
    let mut providers = Vec::new();
    if synthesize_default {
        let parts = ProviderParts {
            route_name: "default".to_string(),
            cache: PromptCacheOverrides {
                prompt_cache: None,
                ..file.cache
            },
            implicit: true,
            api: file.api,
            base_url: file.base_url,
            api_key: file.api_key,
            api_key_env: None,
            auth_scheme: file.auth_scheme,
            headers: file.headers,
            query_params: file.query_params,
            model_discovery: file.model_discovery,
            models_url: file.models_url,
            models_inherit_request_config: file.models_inherit_request_config,
            include_stream_options: file.include_stream_options,
            models: file.models,
        };
        if let Some(provider) = assemble_provider(
            parts,
            implicit_model_id,
            implicit_env_key,
            &mut warnings,
            policy,
        ) {
            providers.push(provider);
        }
    }
    let mut seen = BTreeSet::new();
    for provider in file.providers {
        if !accept_provider_id(&provider.id, &mut seen, &mut warnings) {
            continue;
        }
        let route_name = provider.id;
        let parts = ProviderParts {
            route_name,
            cache: provider.cache,
            implicit: false,
            api: provider.api,
            base_url: provider.base_url,
            api_key: provider.api_key,
            api_key_env: provider.api_key_env,
            auth_scheme: provider.auth_scheme,
            headers: provider.headers,
            query_params: provider.query_params,
            model_discovery: provider.model_discovery,
            models_url: provider.models_url,
            models_inherit_request_config: provider.models_inherit_request_config,
            include_stream_options: provider.include_stream_options,
            models: provider.models,
        };
        if let Some(built) =
            assemble_provider(parts, implicit_model_id, None, &mut warnings, policy)
        {
            providers.push(built);
        }
    }
    ProviderCatalog {
        prompt_cache_enabled: global_cache,
        providers,
        warnings,
        default_thinking_level,
        implicit_context_window: file.context_window.filter(|value| *value > 0),
        implicit_max_completion_tokens: file.max_completion_tokens.filter(|value| *value > 0),
    }
}

/// Steps 3–4 for one model. A positive model field wins. An implicit model that
/// omitted the field takes the positive top-level value and is then not discovered.
pub(crate) fn resolved_model_windows(
    implicit: bool,
    model_context: Option<u64>,
    model_max: Option<u32>,
    top_context: Option<u64>,
    top_max: Option<u32>,
) -> (u64, bool, u32, bool) {
    let top_context = if implicit { top_context } else { None };
    let top_max = if implicit { top_max } else { None };
    let context = positive_u64(model_context).or(positive_u64(top_context));
    let max_tokens = positive_u32(model_max).or(positive_u32(top_max));
    (
        context.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        context.is_some(),
        max_tokens.unwrap_or(DEFAULT_MAX_COMPLETION_TOKENS),
        max_tokens.is_some(),
    )
}

struct ProviderParts {
    cache: PromptCacheOverrides,
    route_name: String,
    implicit: bool,
    api: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    auth_scheme: Option<String>,
    headers: BTreeMap<String, String>,
    query_params: BTreeMap<String, String>,
    model_discovery: Option<bool>,
    models_url: Option<String>,
    models_inherit_request_config: Option<bool>,
    include_stream_options: Option<bool>,
    models: Vec<ModelFileEntry>,
}

fn accept_provider_id(id: &str, seen: &mut BTreeSet<String>, warnings: &mut Vec<String>) -> bool {
    if id.is_empty() {
        warnings.push("provider id is empty".to_string());
        return false;
    }
    if id.contains('/') || id.chars().any(char::is_whitespace) {
        warnings.push(format!("invalid provider id: {id}"));
        return false;
    }
    if id == "default" {
        warnings.push("provider id default is reserved".to_string());
        return false;
    }
    if !seen.insert(id.to_string()) {
        warnings.push(format!("duplicate provider id: {id}"));
        return false;
    }
    true
}

fn assemble_provider(
    parts: ProviderParts,
    implicit_model_id: &str,
    implicit_env_key: Option<&str>,
    warnings: &mut Vec<String>,
    policy: CredentialPolicy,
) -> Option<ProviderDefinition> {
    let route_name = parts.route_name;
    let api = match parts.api.as_deref().and_then(|raw| nonempty(Some(raw))) {
        Some(raw) => match raw.parse::<ApiBackend>() {
            Ok(api) => api,
            Err(_) => {
                warnings.push(format!("unknown api: {raw}"));
                return None;
            }
        },
        None => ApiBackend::ChatCompletions,
    };
    let auth = match parts
        .auth_scheme
        .as_deref()
        .and_then(|raw| nonempty(Some(raw)))
    {
        Some(raw) => match raw.parse::<AuthScheme>() {
            Ok(auth) => auth,
            Err(_) => {
                warnings.push(format!("unknown auth_scheme: {raw}"));
                return None;
            }
        },
        None => default_auth_scheme(api),
    };
    let base_url = match nonempty(parts.base_url.as_deref()) {
        Some(url) => {
            if validate_http_url(&url).is_err() {
                warnings.push(format!("invalid base_url: {url}"));
                return None;
            }
            url
        }
        None if parts.implicit => DEFAULT_BASE_URL.to_string(),
        None => {
            warnings.push(format!("missing base_url for provider {route_name}"));
            return None;
        }
    };
    let models_url = match nonempty(parts.models_url.as_deref()) {
        Some(url) => {
            if validate_http_url(&url).is_err() {
                warnings.push(format!("invalid models_url: {url}"));
                return None;
            }
            Some(url)
        }
        None => None,
    };
    let api_key = resolved_api_key(
        parts.api_key.as_deref(),
        parts.api_key_env.as_deref(),
        if parts.implicit {
            implicit_env_key
        } else {
            None
        },
    );
    if policy.requires_credentials() && auth != AuthScheme::None && api_key.is_none() {
        warnings.push(format!("missing api key for provider {route_name}"));
        return None;
    }
    let headers = match headers_from_map(&parts.headers) {
        Ok(headers) => headers,
        Err(ConfigError::BadHeader(detail)) => {
            warnings.push(format!(
                "invalid header for provider {route_name}: {detail}"
            ));
            return None;
        }
        Err(err) => {
            warnings.push(err.to_string());
            return None;
        }
    };
    let synthesize_when_empty = parts.implicit;
    let images_when_input_omitted = parts.implicit;
    let models = parse_provider_models(
        parts.models,
        &route_name,
        images_when_input_omitted,
        synthesize_when_empty,
        implicit_model_id,
        warnings,
    );
    if models.is_empty() {
        warnings.push(format!("provider {route_name} has no valid models"));
        return None;
    }
    Some(ProviderDefinition {
        prompt_cache_overrides: parts.cache,
        route_name,
        api,
        base_url,
        auth,
        api_key,
        headers,
        query_params: parts.query_params.into_iter().collect(),
        model_discovery: parts.model_discovery.unwrap_or(true),
        models_url,
        models_inherit_request_config: parts.models_inherit_request_config.unwrap_or(false),
        include_stream_options: parts.include_stream_options.unwrap_or(true),
        models,
    })
}

fn resolved_api_key(
    inline: Option<&str>,
    env_name: Option<&str>,
    implicit_env_key: Option<&str>,
) -> Option<String> {
    if let Some(key) = nonempty(inline) {
        return Some(key);
    }
    if let Some(var) = env_name.and_then(|name| nonempty(Some(name))) {
        if let Some(value) = env_nonempty(&var) {
            return Some(value);
        }
    }
    nonempty(implicit_env_key)
}

fn parse_provider_models(
    models: Vec<ModelFileEntry>,
    provider_id: &str,
    images_when_input_omitted: bool,
    synthesize_when_empty: bool,
    implicit_model_id: &str,
    warnings: &mut Vec<String>,
) -> Vec<ModelCapabilities> {
    if models.is_empty() && synthesize_when_empty {
        return vec![synthetic_model(implicit_model_id)];
    }
    let mut entries: Vec<ModelCapabilities> = Vec::new();
    let mut warned = BTreeSet::new();
    for model in models {
        let Some(built) = model_from_entry(provider_id, model, images_when_input_omitted, warnings)
        else {
            continue;
        };
        if let Some(existing) = entries.iter_mut().find(|item| item.id == built.id) {
            if warned.insert(built.id.clone()) {
                warnings.push(format!("duplicate model id: {provider_id}/{}", built.id));
            }
            *existing = built;
        } else {
            entries.push(built);
        }
    }
    entries
}

fn synthetic_model(implicit_model_id: &str) -> ModelCapabilities {
    ModelCapabilities {
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        id: implicit_model_id.to_string(),
        name: implicit_model_id.to_string(),
        headers: Vec::new(),
        context_window: None,
        max_completion_tokens: None,
        parallel_tool_calls: None,
        accepts_images: true,
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

fn model_from_entry(
    provider_id: &str,
    model: ModelFileEntry,
    images_when_input_omitted: bool,
    warnings: &mut Vec<String>,
) -> Option<ModelCapabilities> {
    let Some(id) = nonempty(Some(&model.id)) else {
        warnings.push("empty model id".to_string());
        return None;
    };
    let headers = match headers_from_map(&model.headers) {
        Ok(headers) => headers,
        Err(ConfigError::BadHeader(detail)) => {
            warnings.push(format!(
                "invalid header for model {provider_id}/{id}: {detail}"
            ));
            return None;
        }
        Err(err) => {
            warnings.push(err.to_string());
            return None;
        }
    };
    let name = model
        .name
        .as_deref()
        .and_then(|name| nonempty(Some(name)))
        .unwrap_or_else(|| id.clone());
    let accepts_images =
        accepts_images(model.input.as_deref(), images_when_input_omitted, warnings);
    let map_was_present = model.thinking_level_map.is_some();
    let mut thinking_map = parse_thinking_map(model.thinking_level_map.as_ref(), warnings);
    if !model.reasoning {
        if map_was_present {
            warnings.push("thinking_level_map ignored".to_string());
        }
        thinking_map.clear();
        return Some(ModelCapabilities {
            prompt_cache: Default::default(),
            prompt_cache_overrides: model.cache,
            id,
            name,
            headers,
            context_window: model.context_window,
            max_completion_tokens: model.max_completion_tokens,
            parallel_tool_calls: model.parallel_tool_calls,
            accepts_images,
            reasoning: false,
            startup_thinking: None,
            thinking_map,
        });
    }
    if thinking_map.is_empty() {
        warnings.push("missing thinking_level_map".to_string());
        return None;
    }
    let startup_thinking =
        startup_thinking(model.thinking_level.as_deref(), &thinking_map, warnings);
    Some(ModelCapabilities {
        prompt_cache: Default::default(),
        prompt_cache_overrides: model.cache,
        id,
        name,
        headers,
        context_window: model.context_window,
        max_completion_tokens: model.max_completion_tokens,
        parallel_tool_calls: model.parallel_tool_calls,
        accepts_images,
        reasoning: true,
        startup_thinking,
        thinking_map,
    })
}

fn accepts_images(
    input: Option<&[String]>,
    images_when_input_omitted: bool,
    warnings: &mut Vec<String>,
) -> bool {
    let Some(input) = input else {
        return images_when_input_omitted;
    };
    let mut images = false;
    for token in input {
        let trimmed = token.trim();
        if trimmed == "text" {
            continue;
        }
        if trimmed == "image" {
            images = true;
            continue;
        }
        warnings.push(format!("unknown input: {token}"));
    }
    images
}

fn parse_thinking_map(
    raw: Option<&BTreeMap<String, String>>,
    warnings: &mut Vec<String>,
) -> BTreeMap<ThinkingLevel, String> {
    let mut map = BTreeMap::new();
    let Some(raw) = raw else {
        return map;
    };
    for (key, value) in raw {
        let Some(level) = ThinkingLevel::parse(key) else {
            warnings.push(format!("unknown thinking level: {key}"));
            continue;
        };
        if value.is_empty() {
            warnings.push(format!("empty thinking level: {key}"));
            continue;
        }
        map.insert(level, value.clone());
    }
    map
}

fn startup_thinking(
    raw: Option<&str>,
    map: &BTreeMap<ThinkingLevel, String>,
    warnings: &mut Vec<String>,
) -> Option<ThinkingLevel> {
    let raw = raw.and_then(|value| nonempty(Some(value)))?;
    match ThinkingLevel::parse(&raw) {
        Some(level) if map.contains_key(&level) => Some(level),
        _ => {
            warnings.push(format!("thinking_level not in map: {raw}"));
            None
        }
    }
}

fn parse_default_thinking_level(
    raw: Option<&toml::Value>,
    warnings: &mut Vec<String>,
) -> ThinkingLevel {
    let Some(raw) = raw else {
        return ThinkingLevel::Medium;
    };
    let text = match raw {
        toml::Value::String(text) => text.trim(),
        _ => "",
    };
    if let Some(level) = ThinkingLevel::parse(text) {
        return level;
    }
    let shown = match raw {
        toml::Value::String(text) => text.trim().to_string(),
        other => other.to_string(),
    };
    warnings.push(format!("unknown default_thinking_level: {shown}"));
    ThinkingLevel::Medium
}

/// Resolve `token` against `catalog`. A provider prefix wins and does not fall through.
pub fn resolve_model_token(
    catalog: &ProviderCatalog,
    token: &str,
) -> Result<ResolvedModel, ModelTokenError> {
    if let Some((prefix, model_id)) = token.split_once('/') {
        if let Some(provider) = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == prefix)
        {
            if let Some(model) = provider.models.iter().find(|model| model.id == model_id) {
                return Ok(ResolvedModel {
                    route_name: provider.route_name.clone(),
                    model: model.clone(),
                });
            }
            return Err(ModelTokenError::Unknown {
                token: token.to_string(),
            });
        }
    }

    let mut matches = Vec::new();
    for provider in &catalog.providers {
        for model in &provider.models {
            if model.id == token {
                matches.push(ResolvedModel {
                    route_name: provider.route_name.clone(),
                    model: model.clone(),
                });
            }
        }
    }
    match matches.len() {
        0 => Err(ModelTokenError::Unknown {
            token: token.to_string(),
        }),
        1 => Ok(matches.remove(0)),
        _ => {
            let choices = matches.iter().map(resolved_model_choice).collect();
            Err(ModelTokenError::Ambiguous {
                token: token.to_string(),
                choices,
            })
        }
    }
}

fn resolved_model_choice(resolved: &ResolvedModel) -> String {
    format!("{}/{}", resolved.route_name, resolved.model.id)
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

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigWriteError {
    #[error("{0}")]
    Session(String),
    #[error("{0}")]
    Io(String),
    #[error("config is not valid TOML")]
    InvalidToml,
    #[error("skills.disabled is not an array")]
    DisabledNotArray,
    #[error("model not in config")]
    ModelNotInConfig,
}

pub type SkillsDisabledError = ConfigWriteError;

pub fn write_skills_disabled(
    path: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), ConfigWriteError> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let mut doc = match original.as_deref() {
        None => toml_edit::DocumentMut::new(),
        Some(text) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| ConfigWriteError::InvalidToml)?,
    };
    let skills = doc
        .entry("skills")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    let table = skills.as_table_mut().ok_or(ConfigWriteError::InvalidToml)?;
    if table.contains_key("disabled") && !table["disabled"].is_array() {
        return Err(ConfigWriteError::DisabledNotArray);
    }
    let disabled = table
        .entry("disabled")
        .or_insert(toml_edit::value(toml_edit::Array::new()));
    let arr = disabled
        .as_array_mut()
        .ok_or(ConfigWriteError::DisabledNotArray)?;
    let key = {
        let normalized = skills::normalize_skill_name(name);
        if normalized.is_empty() {
            name.to_string()
        } else {
            normalized
        }
    };
    if enabled {
        arr.retain(|v| {
            v.as_str()
                .map(|entry| skills::normalize_skill_name(entry) != key)
                .unwrap_or(true)
        });
    } else {
        let mut matched = false;
        for i in 0..arr.len() {
            let Some(entry) = arr.get(i).and_then(|v| v.as_str()).map(str::to_owned) else {
                continue;
            };
            if skills::normalize_skill_name(&entry) != key {
                continue;
            }
            matched = true;
            if entry != key {
                arr.replace(i, key.as_str());
            }
        }
        if !matched {
            arr.push(key.as_str());
        }
    }
    let has_key = document_has_api_key(&doc);
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| ConfigWriteError::Io(err.to_string()))
}

pub fn write_follow_up_behavior(
    path: &Path,
    behavior: FollowUpBehavior,
) -> Result<(), ConfigWriteError> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let mut doc = match original.as_deref() {
        None => toml_edit::DocumentMut::new(),
        Some(text) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| ConfigWriteError::InvalidToml)?,
    };
    doc["follow_up_behavior"] = toml_edit::value(behavior.as_str());
    let has_key = document_has_api_key(&doc);
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| ConfigWriteError::Io(err.to_string()))
}

pub fn write_top_level_string(path: &Path, key: &str, value: &str) -> Result<(), ConfigWriteError> {
    write_top_level_item(path, key, toml_edit::value(value))
}

/// Write the startup model. `provider = None` with `clear_provider` removes a
/// `provider` key so the next launch does not look the model up inside it.
pub fn write_startup_selection(
    path: &Path,
    provider: Option<&str>,
    model: &str,
    clear_provider: bool,
) -> Result<(), ConfigWriteError> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let mut doc = match original.as_deref() {
        None => toml_edit::DocumentMut::new(),
        Some(text) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| ConfigWriteError::InvalidToml)?,
    };
    doc["model"] = toml_edit::value(model);
    if let Some(provider) = provider {
        doc["provider"] = toml_edit::value(provider);
    } else if clear_provider {
        doc.remove("provider");
    }
    let has_key = document_has_api_key(&doc);
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| ConfigWriteError::Io(err.to_string()))
}

/// Write `level` onto an existing model row. `default` is the implicit
/// provider's top-level `[[models]]`. A named route updates only that
/// provider. Missing rows are left uncreated so a stub cannot turn reasoning off.
pub fn write_model_thinking_level(
    path: &Path,
    route_name: &str,
    model_id: &str,
    level: ThinkingLevel,
) -> Result<(), ConfigWriteError> {
    let route_name = if route_name.is_empty() {
        "default"
    } else {
        route_name
    };
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err(ConfigWriteError::ModelNotInConfig);
    }
    let original = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigWriteError::ModelNotInConfig);
        }
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let mut doc = original
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| ConfigWriteError::InvalidToml)?;
    let level_name = level.as_str();
    let found = if route_name == "default" {
        match doc.get_mut("models") {
            Some(models) => assign_model_thinking(models, model_id, level_name)?,
            None => false,
        }
    } else {
        assign_named_provider_thinking(&mut doc, route_name, model_id, level_name)?
    };
    if !found {
        return Err(ConfigWriteError::ModelNotInConfig);
    }
    let has_key = document_has_api_key(&doc);
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| ConfigWriteError::Io(err.to_string()))
}

fn assign_named_provider_thinking(
    doc: &mut toml_edit::DocumentMut,
    route_name: &str,
    model_id: &str,
    level: &str,
) -> Result<bool, ConfigWriteError> {
    let Some(providers) = doc.get_mut("providers") else {
        return Ok(false);
    };
    if let Some(tables) = providers.as_array_of_tables_mut() {
        let mut found = false;
        for provider in tables.iter_mut() {
            if item_id(provider.get("id")).as_deref() != Some(route_name) {
                continue;
            }
            if let Some(models) = provider.get_mut("models") {
                if assign_model_thinking(models, model_id, level)? {
                    found = true;
                }
            }
        }
        return Ok(found);
    }
    if let Some(array) = providers.as_array_mut() {
        let mut found = false;
        for value in array.iter_mut() {
            let Some(provider) = value.as_inline_table_mut() else {
                continue;
            };
            if value_id(provider.get("id")).as_deref() != Some(route_name) {
                continue;
            }
            if let Some(models) = provider
                .get_mut("models")
                .and_then(toml_edit::Value::as_array_mut)
            {
                if assign_inline_models_thinking(models, model_id, level) {
                    found = true;
                }
            }
        }
        return Ok(found);
    }
    Err(ConfigWriteError::InvalidToml)
}

fn assign_model_thinking(
    models: &mut toml_edit::Item,
    model_id: &str,
    level: &str,
) -> Result<bool, ConfigWriteError> {
    if let Some(tables) = models.as_array_of_tables_mut() {
        let mut found = false;
        for table in tables.iter_mut() {
            if item_id(table.get("id")).as_deref() == Some(model_id) {
                table["thinking_level"] = toml_edit::value(level);
                found = true;
            }
        }
        return Ok(found);
    }
    if let Some(array) = models.as_array_mut() {
        return Ok(assign_inline_models_thinking(array, model_id, level));
    }
    Err(ConfigWriteError::InvalidToml)
}

fn assign_inline_models_thinking(
    models: &mut toml_edit::Array,
    model_id: &str,
    level: &str,
) -> bool {
    let mut found = false;
    for value in models.iter_mut() {
        let Some(table) = value.as_inline_table_mut() else {
            continue;
        };
        if value_id(table.get("id")).as_deref() == Some(model_id) {
            table.insert("thinking_level", level.into());
            found = true;
        }
    }
    found
}

fn item_id(item: Option<&toml_edit::Item>) -> Option<String> {
    item.and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn value_id(value: Option<&toml_edit::Value>) -> Option<String> {
    value
        .and_then(toml_edit::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub fn read_optional_top_level_string(
    path: &Path,
    key: &str,
) -> Result<Option<String>, ConfigWriteError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| ConfigWriteError::InvalidToml)?;
    Ok(doc
        .get(key)
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string))
}

pub(crate) fn catalog_is_implicit_only(catalog: &ProviderCatalog) -> bool {
    catalog.providers.len() == 1
        && catalog
            .providers
            .first()
            .is_some_and(|provider| provider.route_name == "default")
}

/// Providers that currently have at least one model. The status bar uses this
/// the way Pi counts available providers: one provider stays a bare model id.
pub(crate) fn available_provider_count(catalog: &ProviderCatalog) -> usize {
    catalog
        .providers
        .iter()
        .filter(|provider| !provider.models.is_empty())
        .count()
}

pub fn write_top_level_u8(path: &Path, key: &str, value: u8) -> Result<(), ConfigWriteError> {
    write_top_level_item(path, key, toml_edit::value(i64::from(value)))
}

fn write_top_level_item(
    path: &Path,
    key: &str,
    value: toml_edit::Item,
) -> Result<(), ConfigWriteError> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let mut doc = match original.as_deref() {
        None => toml_edit::DocumentMut::new(),
        Some(text) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| ConfigWriteError::InvalidToml)?,
    };
    doc[key] = value;
    let has_key = document_has_api_key(&doc);
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| ConfigWriteError::Io(err.to_string()))
}

pub fn read_startup_model(path: &Path) -> Result<String, ConfigWriteError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DEFAULT_MODEL.to_string());
        }
        Err(err) => return Err(ConfigWriteError::Io(err.to_string())),
    };
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| ConfigWriteError::InvalidToml)?;
    Ok(match doc.get("model").and_then(toml_edit::Item::as_str) {
        Some(raw) if !raw.trim().is_empty() => raw.trim().to_string(),
        _ => DEFAULT_MODEL.to_string(),
    })
}

struct LegacyEndpoint {
    api: ApiBackend,
    auth: AuthScheme,
    base_url: String,
    api_key: Option<String>,
}

struct StartupWindows {
    context_window: u64,
    context_window_overridden: bool,
    max_completion_tokens: u32,
    max_completion_tokens_overridden: bool,
}

fn configured_provider_ids(doc: &toml_edit::DocumentMut) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    let Some(item) = doc.get("providers") else {
        return ids;
    };
    if let Some(tables) = item.as_array_of_tables() {
        for table in tables.iter() {
            let id = table
                .get("id")
                .and_then(toml_edit::Item::as_str)
                .unwrap_or("");
            push_configured_provider_id(id, &mut ids, &mut seen);
        }
        return ids;
    }
    if let Some(array) = item.as_array() {
        for value in array.iter() {
            let id = value
                .as_inline_table()
                .and_then(|table| table.get("id"))
                .and_then(toml_edit::Value::as_str)
                .unwrap_or("");
            push_configured_provider_id(id, &mut ids, &mut seen);
        }
    }
    ids
}

fn push_configured_provider_id(id: &str, ids: &mut Vec<String>, seen: &mut BTreeSet<String>) {
    if id.is_empty() || id.contains('/') || id.chars().any(char::is_whitespace) || id == "default" {
        return;
    }
    if seen.insert(id.to_string()) {
        ids.push(id.to_string());
    }
}

fn bare_model_id(token: &str, route_names: &[String]) -> String {
    if let Some((prefix, rest)) = token.split_once('/') {
        if route_names.iter().any(|name| name == prefix) {
            return rest.to_string();
        }
    }
    token.to_string()
}

fn synthesis_model_id(
    cli: &Cli,
    env: &EnvSnapshot,
    file: &FileConfig,
    route_names: &[String],
) -> String {
    if let Some(token) = first_nonempty([cli.model.as_deref(), env.model.as_deref()]) {
        return bare_model_id(&token, route_names);
    }
    let provider_key = nonempty(file.provider.as_deref());
    let model_key = nonempty(file.model.as_deref());
    match (provider_key, model_key) {
        (Some(_), Some(model)) => model,
        (None, Some(model)) => bare_model_id(&model, route_names),
        _ => DEFAULT_MODEL.to_string(),
    }
}

fn startup_thinking_level(
    model: &ModelCapabilities,
    default_level: ThinkingLevel,
) -> Option<ThinkingLevel> {
    if !model.reasoning {
        return None;
    }
    let requested = model.startup_thinking.unwrap_or(default_level);
    let available: Vec<ThinkingLevel> = model.thinking_map.keys().copied().collect();
    clamp_thinking_level(requested, &available)
}

fn positive_u64(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

fn positive_u32(value: Option<u32>) -> Option<u32> {
    value.filter(|value| *value > 0)
}

fn startup_windows(
    cli: &Cli,
    env: &EnvSnapshot,
    model: &ModelCapabilities,
    implicit: bool,
    file: &FileConfig,
) -> StartupWindows {
    let top_context = if implicit { file.context_window } else { None };
    let top_max = if implicit {
        file.max_completion_tokens
    } else {
        None
    };
    let context_window_override = positive_u64(cli.context_window)
        .or(positive_u64(env.context_window))
        .or(positive_u64(model.context_window))
        .or(positive_u64(top_context));
    let max_override = positive_u32(cli.max_completion_tokens)
        .or(positive_u32(env.max_completion_tokens))
        .or(positive_u32(model.max_completion_tokens))
        .or(positive_u32(top_max));
    StartupWindows {
        context_window: context_window_override.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        context_window_overridden: context_window_override.is_some(),
        max_completion_tokens: max_override.unwrap_or(DEFAULT_MAX_COMPLETION_TOKENS),
        max_completion_tokens_overridden: max_override.is_some(),
    }
}

fn config_error_from_token(err: ModelTokenError) -> ConfigError {
    match err {
        ModelTokenError::Unknown { token } => ConfigError::UnknownModel(token),
        ModelTokenError::Ambiguous { token, choices } => ConfigError::AmbiguousModel {
            token,
            choices: choices.join(", "),
        },
    }
}

fn select_model_in_provider(
    catalog: &ProviderCatalog,
    provider_name: &str,
    model_id: &str,
    allow_implicit_omission: bool,
) -> Result<ResolvedModel, ConfigError> {
    if let Some(provider) = catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == provider_name)
    {
        if let Some(model) = provider.models.iter().find(|model| model.id == model_id) {
            return Ok(ResolvedModel {
                route_name: provider.route_name.clone(),
                model: model.clone(),
            });
        }
        // A non-empty implicit model list may omit the startup id. Do not insert it.
        if allow_implicit_omission && provider_name == "default" {
            return Ok(ResolvedModel {
                route_name: "default".to_string(),
                model: synthetic_model(model_id),
            });
        }
        return Err(ConfigError::UnknownModel(model_id.to_string()));
    }
    Err(ConfigError::UnknownModel(model_id.to_string()))
}

fn select_first_model(
    catalog: &ProviderCatalog,
    provider_name: &str,
) -> Result<ResolvedModel, ConfigError> {
    let Some(provider) = catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == provider_name)
    else {
        return Err(ConfigError::UnknownModel(provider_name.to_string()));
    };
    let Some(model) = provider.models.first() else {
        return Err(ConfigError::UnknownModel(provider_name.to_string()));
    };
    Ok(ResolvedModel {
        route_name: provider.route_name.clone(),
        model: model.clone(),
    })
}

fn select_unspecified(
    catalog: &ProviderCatalog,
    implicit_model_id: &str,
) -> Result<ResolvedModel, ConfigError> {
    if catalog
        .providers
        .iter()
        .any(|provider| provider.route_name == "default")
    {
        return select_model_in_provider(catalog, "default", implicit_model_id, true);
    }
    let Some(provider) = catalog.providers.first() else {
        return Err(ConfigError::MissingApiKey);
    };
    let route_name = provider.route_name.clone();
    select_first_model(catalog, &route_name)
}

fn resolve_startup_token(
    catalog: &ProviderCatalog,
    token: &str,
    configured_ids: &[String],
) -> Result<ResolvedModel, ConfigError> {
    if let Some((prefix, model_id)) = token.split_once('/') {
        let in_catalog = catalog
            .providers
            .iter()
            .any(|provider| provider.route_name == prefix);
        let configured = configured_ids.iter().any(|id| id == prefix);
        if !in_catalog && configured {
            return Err(ConfigError::UnknownModel(token.to_string()));
        }
        if in_catalog && prefix == "default" {
            return select_model_in_provider(catalog, prefix, model_id, true);
        }
        if in_catalog {
            return resolve_model_token(catalog, token).map_err(config_error_from_token);
        }
    }
    match resolve_model_token(catalog, token) {
        Ok(resolved) => Ok(resolved),
        Err(ModelTokenError::Ambiguous { token, choices }) => Err(ConfigError::AmbiguousModel {
            token,
            choices: choices.join(", "),
        }),
        Err(ModelTokenError::Unknown { token }) => {
            if catalog
                .providers
                .iter()
                .any(|provider| provider.route_name == "default")
            {
                Ok(ResolvedModel {
                    route_name: "default".to_string(),
                    model: synthetic_model(&token),
                })
            } else {
                Err(ConfigError::UnknownModel(token))
            }
        }
    }
}

fn resolve_startup(
    catalog: &ProviderCatalog,
    cli: &Cli,
    env: &EnvSnapshot,
    file: &FileConfig,
    configured_ids: &[String],
    implicit_model_id: &str,
) -> Result<ResolvedModel, ConfigError> {
    if let Some(token) = first_nonempty([cli.model.as_deref(), env.model.as_deref()]) {
        return resolve_startup_token(catalog, &token, configured_ids);
    }
    let provider_key = nonempty(file.provider.as_deref());
    let model_key = nonempty(file.model.as_deref());
    match (provider_key, model_key) {
        (Some(provider), Some(model)) => {
            select_model_in_provider(catalog, &provider, &model, provider == "default")
        }
        (Some(provider), None) => select_first_model(catalog, &provider),
        (None, Some(model)) => resolve_startup_token(catalog, &model, configured_ids),
        (None, None) => select_unspecified(catalog, implicit_model_id),
    }
}

fn warning_suffix(warnings: &[String], prefix: &str) -> Option<String> {
    warnings
        .iter()
        .find_map(|warning| warning.strip_prefix(prefix).map(str::to_string))
}

fn empty_catalog_error(warnings: &[String]) -> ConfigError {
    if let Some(api) = warning_suffix(warnings, "unknown api: ") {
        return ConfigError::BadApi(api);
    }
    if let Some(scheme) = warning_suffix(warnings, "unknown auth_scheme: ") {
        return ConfigError::BadAuthScheme(scheme);
    }
    if let Some(url) = warning_suffix(warnings, "invalid base_url: ") {
        return ConfigError::BadBaseUrl(url);
    }
    if let Some(url) = warning_suffix(warnings, "invalid models_url: ") {
        return ConfigError::BadModelsUrl(url);
    }
    if let Some(warning) = warnings
        .iter()
        .find(|warning| warning.starts_with("invalid header for provider "))
    {
        let detail = warning
            .split_once(": ")
            .map(|(_, detail)| detail.to_string())
            .unwrap_or_else(|| warning.clone());
        return ConfigError::BadHeader(detail);
    }
    if warnings
        .iter()
        .any(|warning| warning.contains("missing api key"))
    {
        return ConfigError::MissingApiKey;
    }
    let message = warnings
        .iter()
        .find(|warning| warning.contains("no valid models") || warning.contains("missing base_url"))
        .cloned()
        .unwrap_or_else(|| "no usable model".to_string());
    ConfigError::StartupFailed(message)
}

fn top_level_text(doc: &toml_edit::DocumentMut, key: &str) -> Option<String> {
    let raw = doc.get(key).and_then(toml_edit::Item::as_str)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn file_config_from_catalog(file: &CatalogFile) -> FileConfig {
    FileConfig {
        cache: file.cache.clone(),
        api: file.api.clone(),
        auth_scheme: file.auth_scheme.clone(),
        base_url: file.base_url.clone(),
        api_key: file.api_key.clone(),
        models: file.models.clone(),
        headers: file.headers.clone(),
        query_params: file.query_params.clone(),
        model_discovery: file.model_discovery,
        models_url: file.models_url.clone(),
        models_inherit_request_config: file.models_inherit_request_config,
        include_stream_options: file.include_stream_options,
        context_window: file.context_window,
        max_completion_tokens: file.max_completion_tokens,
        ..FileConfig::default()
    }
}

fn apply_process_endpoint(
    catalog: &mut ProviderCatalog,
    file: &FileConfig,
    cli: &Cli,
    env: &EnvSnapshot,
    has_providers: bool,
    implicit_model_id: &str,
    policy: CredentialPolicy,
) -> Result<bool, ConfigError> {
    if has_providers {
        return apply_provider_endpoint_overrides(
            catalog,
            file,
            cli,
            env,
            implicit_model_id,
            policy,
        );
    }
    let legacy = resolve_legacy_endpoint(cli, env, file, policy)?;
    let has_default = catalog
        .providers
        .iter()
        .any(|provider| provider.route_name == "default");
    if !has_default {
        rebuild_legacy_default(catalog, file, &legacy, implicit_model_id, policy)?;
    }
    align_legacy_default(catalog, &legacy)?;
    Ok(false)
}

fn resolve_legacy_endpoint(
    cli: &Cli,
    env: &EnvSnapshot,
    file: &FileConfig,
    policy: CredentialPolicy,
) -> Result<LegacyEndpoint, ConfigError> {
    let api_raw = first_nonempty([cli.api.as_deref(), file.api.as_deref()]);
    let api = match api_raw {
        Some(raw) => raw
            .parse()
            .map_err(|_| ConfigError::BadApi(raw.to_string()))?,
        None => ApiBackend::ChatCompletions,
    };
    let auth = match file.auth_scheme.as_deref() {
        Some(raw) => raw
            .parse()
            .map_err(|_| ConfigError::BadAuthScheme(raw.to_string()))?,
        None => default_auth_scheme(api),
    };
    let base_url = first_nonempty([
        cli.base_url.as_deref(),
        env.base_url.as_deref(),
        file.base_url.as_deref(),
    ])
    .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    if validate_http_url(&base_url).is_err() {
        return Err(ConfigError::BadBaseUrl(base_url));
    }
    let api_key = first_nonempty([env.api_key.as_deref(), file.api_key.as_deref()]);
    if policy.requires_credentials() && auth != AuthScheme::None && api_key.is_none() {
        return Err(ConfigError::MissingApiKey);
    }
    let _headers = headers_from_map(&file.headers)?;
    if let Some(models_url) = file
        .models_url
        .as_deref()
        .and_then(|url| nonempty(Some(url)))
    {
        if validate_http_url(&models_url).is_err() {
            return Err(ConfigError::BadModelsUrl(models_url));
        }
    }
    Ok(LegacyEndpoint {
        api,
        auth,
        base_url,
        api_key,
    })
}

fn align_legacy_default(
    catalog: &mut ProviderCatalog,
    legacy: &LegacyEndpoint,
) -> Result<(), ConfigError> {
    let Some(index) = catalog
        .providers
        .iter()
        .position(|provider| provider.route_name == "default")
    else {
        return Err(empty_catalog_error(&catalog.warnings));
    };
    let provider = &mut catalog.providers[index];
    // Catalog keys prefer an inline file key. Without [[providers]], env still wins.
    provider.api = legacy.api;
    provider.auth = legacy.auth;
    provider.base_url = legacy.base_url.clone();
    provider.api_key = legacy.api_key.clone();
    Ok(())
}

/// Rebuild implicit `default` with the endpoint that won. A losing file `api` or
/// `base_url` may already have dropped it and left a warning.
fn rebuild_legacy_default(
    catalog: &mut ProviderCatalog,
    file: &FileConfig,
    legacy: &LegacyEndpoint,
    implicit_model_id: &str,
    policy: CredentialPolicy,
) -> Result<(), ConfigError> {
    let parts = ProviderParts {
        route_name: "default".to_string(),
        cache: PromptCacheOverrides {
            prompt_cache: None,
            ..file.cache.clone()
        },
        implicit: true,
        api: Some(legacy.api.as_str().to_string()),
        base_url: Some(legacy.base_url.clone()),
        api_key: file.api_key.clone(),
        api_key_env: None,
        auth_scheme: file.auth_scheme.clone(),
        headers: file.headers.clone(),
        query_params: file.query_params.clone(),
        model_discovery: file.model_discovery,
        models_url: file.models_url.clone(),
        models_inherit_request_config: file.models_inherit_request_config,
        include_stream_options: file.include_stream_options,
        models: file.models.clone(),
    };
    let mut rebuild_warnings = Vec::new();
    let built = assemble_provider(
        parts,
        implicit_model_id,
        legacy.api_key.as_deref(),
        &mut rebuild_warnings,
        policy,
    );
    for warning in rebuild_warnings.iter() {
        if !catalog.warnings.contains(warning) {
            catalog.warnings.push(warning.clone());
        }
    }
    if let Some(provider) = built {
        catalog.providers.insert(0, provider);
        return Ok(());
    }
    Err(empty_catalog_error(&rebuild_warnings))
}

fn apply_provider_endpoint_overrides(
    catalog: &mut ProviderCatalog,
    file: &FileConfig,
    cli: &Cli,
    env: &EnvSnapshot,
    implicit_model_id: &str,
    policy: CredentialPolicy,
) -> Result<bool, ConfigError> {
    let api_override = match nonempty(cli.api.as_deref()) {
        Some(raw) => {
            let api = raw
                .parse::<ApiBackend>()
                .map_err(|_| ConfigError::BadApi(raw))?;
            Some(api)
        }
        None => None,
    };
    let base_override = first_nonempty([cli.base_url.as_deref(), env.base_url.as_deref()]);
    if let Some(url) = base_override.as_deref() {
        if validate_http_url(url).is_err() {
            return Err(ConfigError::BadBaseUrl(url.to_string()));
        }
    }
    let wants_endpoint = api_override.is_some() || base_override.is_some();
    if let Some(index) = catalog
        .providers
        .iter()
        .position(|provider| provider.route_name == "default")
    {
        let unusable = {
            let provider = &mut catalog.providers[index];
            if let Some(api) = api_override {
                provider.api = api;
                if nonempty(file.auth_scheme.as_deref()).is_none() {
                    provider.auth = default_auth_scheme(api);
                }
            }
            if let Some(url) = base_override.clone() {
                provider.base_url = url;
            }
            if provider.api_key.is_none() {
                if let Some(key) = nonempty(env.api_key.as_deref()) {
                    provider.api_key = Some(key);
                }
            }
            policy.requires_credentials()
                && provider.auth != AuthScheme::None
                && provider.api_key.is_none()
        };
        if unusable {
            catalog.providers.remove(index);
            catalog
                .warnings
                .push("missing api key for provider default".to_string());
            return Ok(false);
        }
        return Ok(wants_endpoint);
    }
    if !wants_endpoint {
        return Ok(false);
    }
    let api = match api_override {
        Some(api) => Some(api.as_str().to_string()),
        None => file.api.clone(),
    };
    let parts = ProviderParts {
        route_name: "default".to_string(),
        cache: PromptCacheOverrides {
            prompt_cache: None,
            ..file.cache.clone()
        },
        implicit: true,
        api,
        base_url: base_override.or_else(|| file.base_url.clone()),
        api_key: file.api_key.clone(),
        api_key_env: None,
        auth_scheme: file.auth_scheme.clone(),
        headers: file.headers.clone(),
        query_params: file.query_params.clone(),
        model_discovery: file.model_discovery,
        models_url: file.models_url.clone(),
        models_inherit_request_config: file.models_inherit_request_config,
        include_stream_options: file.include_stream_options,
        models: file.models.clone(),
    };
    let env_key = nonempty(env.api_key.as_deref());
    let mut warnings = std::mem::take(&mut catalog.warnings);
    let built = assemble_provider(
        parts,
        implicit_model_id,
        env_key.as_deref(),
        &mut warnings,
        policy,
    );
    catalog.warnings = warnings;
    if let Some(provider) = built {
        catalog.providers.insert(0, provider);
        return Ok(true);
    }
    Ok(false)
}

/// Priority: CLI flags > `TANDRIO_*` env > toml > built-in defaults.
pub fn load_config(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
) -> Result<AppConfig, ConfigError> {
    load_config_with_dir(cli, env, file, None)
}

/// Same as [`load_config`], resolving relative MCP `cwd` against `config_dir`.
pub fn load_config_with_dir(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
    config_dir: Option<&Path>,
) -> Result<AppConfig, ConfigError> {
    load_config_with_dir_with_policy(
        cli,
        env,
        file,
        config_dir,
        CredentialPolicy::RequireCredentials,
    )
}

pub(crate) fn load_config_with_dir_with_policy(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
    config_dir: Option<&Path>,
    policy: CredentialPolicy,
) -> Result<AppConfig, ConfigError> {
    let file_text = file;
    let file = parse_file(file_text)?;
    let doc = match file_text {
        Some(text) => text.parse::<toml_edit::DocumentMut>().ok(),
        None => None,
    };
    let has_providers = doc.as_ref().and_then(|doc| doc.get("providers")).is_some();
    let configured_ids = match doc.as_ref() {
        Some(doc) => configured_provider_ids(doc),
        None => Vec::new(),
    };
    let file_synthesizes_default = match doc.as_ref() {
        None => true,
        Some(doc) => doc.get("providers").is_none() || has_connection_key(doc),
    };
    let endpoint_override_requested = nonempty(cli.api.as_deref()).is_some()
        || nonempty(cli.base_url.as_deref()).is_some()
        || nonempty(env.base_url.as_deref()).is_some();
    let mut route_names = Vec::new();
    if !has_providers || file_synthesizes_default || endpoint_override_requested {
        route_names.push("default".to_string());
    }
    route_names.extend(configured_ids.iter().cloned());
    let implicit_model_id = synthesis_model_id(cli, env, &file, &route_names);

    let mut catalog =
        load_provider_catalog_with_key(file_text, &implicit_model_id, env.api_key.clone(), policy)?;
    let applied = apply_process_endpoint(
        &mut catalog,
        &file,
        cli,
        env,
        has_providers,
        &implicit_model_id,
        policy,
    )?;
    if catalog.providers.is_empty() {
        return Err(empty_catalog_error(&catalog.warnings));
    }

    // Preserve an explicitly selected invalid model's error. Otherwise the
    // implicit provider would re-synthesize the same id after catalog pruning.
    let selection = |catalog: &ProviderCatalog| {
        resolve_startup(
            catalog,
            cli,
            env,
            &file,
            &configured_ids,
            &implicit_model_id,
        )
    };
    let original = selection(&catalog).ok().map(|s| (s.route_name, s.model.id));
    let mut rejected = resolve_catalog_cache(&mut catalog);
    if let Some(error) = original.and_then(|key| rejected.remove(&key)) {
        return Err(error);
    }
    if catalog.providers.is_empty() {
        return Err(empty_catalog_error(&catalog.warnings));
    }
    let mut selection = selection(&catalog)?;
    let provider = catalog
        .providers
        .iter()
        .find(|p| p.route_name == selection.route_name)
        .ok_or_else(|| ConfigError::UnknownModel(selection.route_name.clone()))?;
    if !provider
        .models
        .iter()
        .any(|model| model.id == selection.model.id)
    {
        // An unlisted startup model on the implicit provider inherits its local
        // preferences. Every listed model was already resolved above.
        selection.model.prompt_cache_overrides = provider.prompt_cache_overrides.clone();
        let mut warnings = Vec::new();
        selection.model.prompt_cache = resolve_prompt_cache(
            catalog.prompt_cache_enabled,
            &selection.model.prompt_cache_overrides,
            provider.api,
            &provider.base_url,
            &selection.model.id,
            &mut warnings,
        )?;
        catalog.warnings.extend(warnings.iter().map(|warning| {
            route_cache_diagnostic(
                &sampler::EndpointRedactor::from_endpoint_parts(
                    provider.api_key.as_deref(),
                    &provider.headers,
                    &provider.query_params,
                    &provider.base_url,
                    provider.api,
                    provider.models_url.as_deref(),
                ),
                &selection.route_name,
                &selection.model.id,
                warning,
            )
        }));
    }
    let windows = startup_windows(
        cli,
        env,
        &selection.model,
        selection.route_name == "default",
        &file,
    );
    let thinking_level = startup_thinking_level(&selection.model, catalog.default_thinking_level);
    let notice = if has_providers && applied && selection.route_name != "default" {
        Some(ENDPOINT_OVERRIDE_NOTICE)
    } else {
        None
    };
    let api = provider.api;
    let auth = provider.auth;
    let base_url = provider.base_url.clone();
    let api_key = provider.api_key.clone();
    let headers = merge_headers(&provider.headers, &selection.model.headers);
    let query_params = provider.query_params.clone();
    let model_discovery = provider.model_discovery;
    let models_url = provider.models_url.clone();
    let models_inherit_request_config = provider.models_inherit_request_config;
    let include_stream_options = provider.include_stream_options;
    let model = selection.model.id.clone();
    let route_name = selection.route_name.clone();
    let accepts_images = selection.model.accepts_images;
    let reasoning = selection.model.reasoning;
    let thinking_map = selection.model.thinking_map.clone();

    let auto_compact_threshold_percent = cli
        .auto_compact_threshold_percent
        .or(env.auto_compact_threshold_percent)
        .or(file.auto_compact_threshold_percent)
        .filter(|value| (1..=100).contains(value))
        .unwrap_or(DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    let follow_up_behavior = parse_follow_up_behavior(file.follow_up_behavior.as_ref());
    let theme = parse_theme(file.theme.as_ref());
    let run_edit_cards = parse_run_edit_cards(file.run_edit_cards.as_ref());
    let show_timestamps = parse_show_timestamps(file.show_timestamps.as_ref());
    let (mcp_servers, mcp_diagnostics) = parse_mcp_servers(file.mcp_servers, config_dir);
    let (max_resident_subagents, wait_bounds, role_catalog) =
        parse_subagents_config(file.subagents)?;
    let tools = parse_tools_config(file.tools)?;
    let small_model = resolve_small_model(file.small_model, &mut catalog);
    let subagent_origins = ephemeral_origins(&catalog, &mcp_servers);

    Ok(AppConfig {
        prompt_cache: selection.model.prompt_cache,
        prompt_cache_overrides: selection.model.prompt_cache_overrides,
        api,
        auth,
        base_url,
        api_key,
        model,
        headers,
        query_params,
        context_window: windows.context_window,
        context_window_overridden: windows.context_window_overridden,
        max_completion_tokens: windows.max_completion_tokens,
        max_completion_tokens_overridden: windows.max_completion_tokens_overridden,
        parallel_tool_calls: selection.model.parallel_tool_calls,
        auto_compact_threshold_percent,
        model_discovery,
        models_url,
        models_inherit_request_config,
        include_stream_options,
        permission_rules: file.permission.rules,
        disable_default_deny: file.permission.disable_default_deny,
        writable_roots: file.workspace.writable_roots,
        enforce_workspace_boundary: file.workspace.enforce_boundary,
        bash_requires_sandbox: file.workspace.bash_requires_sandbox,
        mcp_servers,
        mcp_diagnostics,
        skills: file.skills,
        follow_up_behavior,
        theme,
        run_edit_cards,
        show_timestamps,
        catalog,
        route_name,
        accepts_images,
        reasoning,
        thinking_level,
        thinking_map,
        endpoint_override_notice: notice,
        background_task_auto_wake: file.background_task_auto_wake,
        task_log_limit_mib: file.task_log_limit_mib,
        task_log_session_limit_mib: file.task_log_session_limit_mib,
        max_resident_subagents,
        wait_bounds,
        role_catalog,
        tools,
        small_model,
        subagent_origins,
    })
}

fn sanitize_small_model_warning_ident(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("aiza")
        || lower.starts_with("bearer ")
        || (lower.contains("://") && lower.contains('@'))
    {
        return "[redacted]".to_string();
    }
    let mut cleaned = String::new();
    for ch in trimmed.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
        if cleaned.chars().count() >= 64 {
            cleaned.push_str("...");
            break;
        }
    }
    cleaned
}

fn resolve_small_model(
    raw: Option<toml::Value>,
    catalog: &mut ProviderCatalog,
) -> Option<shell::RouteSnapshot> {
    let raw = raw?;
    let Some(table) = raw.as_table() else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: expected a TOML table with string fields 'provider' and 'model'".to_string(),
        );
        return None;
    };
    let unknown_count = table
        .keys()
        .filter(|key| key.as_str() != "provider" && key.as_str() != "model")
        .count();
    if unknown_count > 0 {
        catalog.warnings.push(format!(
            "ignoring invalid [small_model] config: {unknown_count} unsupported field(s) (expected only 'provider' and 'model')"
        ));
        return None;
    }
    let Some(provider_raw) = table.get("provider") else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: missing required field 'provider'".to_string(),
        );
        return None;
    };
    let Some(provider_val) = provider_raw.as_str() else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: field 'provider' must be a string".to_string(),
        );
        return None;
    };
    let Some(model_raw) = table.get("model") else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: missing required field 'model'".to_string(),
        );
        return None;
    };
    let Some(model_val) = model_raw.as_str() else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: field 'model' must be a string".to_string(),
        );
        return None;
    };
    let parsed = SmallModelFileConfig {
        provider: provider_val.to_string(),
        model: model_val.to_string(),
    };
    let provider_id = parsed.provider.trim();
    let model_id = parsed.model.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: provider and model must be non-empty"
                .to_string(),
        );
        return None;
    }
    let Some(provider) = catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == provider_id)
    else {
        let safe_provider = sanitize_small_model_warning_ident(provider_id);
        catalog.warnings.push(format!(
            "ignoring [small_model]: provider '{safe_provider}' not found in provider catalog"
        ));
        return None;
    };
    let Some(model) = provider.models.iter().find(|model| model.id == model_id) else {
        let safe_provider = sanitize_small_model_warning_ident(provider_id);
        let safe_model = sanitize_small_model_warning_ident(model_id);
        catalog.warnings.push(format!(
            "ignoring [small_model]: model '{safe_model}' not found under provider '{safe_provider}'"
        ));
        return None;
    };
    Some(crate::route_snapshot_for_model(catalog, provider, model))
}

fn parse_tools_config(raw: Option<toml::Value>) -> Result<tools::ToolsConfig, ConfigError> {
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

fn parse_subagents_config(
    raw: Option<toml::Value>,
) -> Result<(usize, WaitBounds, RoleCatalog), ConfigError> {
    let raw = match raw {
        None => SubagentsFileConfig::default(),
        Some(value) => SubagentsFileConfig::deserialize(value)
            .map_err(|err| ConfigError::BadSubagentConfig(err.to_string()))?,
    };
    let max_resident_subagents = raw.max_resident.unwrap_or(DEFAULT_MAX_RESIDENT_SUBAGENTS);
    let defaults = WaitBounds::default();
    let wait_bounds = WaitBounds {
        min_ms: raw.wait_min_ms.unwrap_or(defaults.min_ms),
        default_ms: raw.wait_default_ms.unwrap_or(defaults.default_ms),
        max_ms: raw.wait_max_ms.unwrap_or(defaults.max_ms),
    };
    wait_bounds
        .validate()
        .map_err(ConfigError::BadSubagentConfig)?;

    let mut role_catalog = RoleCatalog::builtin();
    for (key, role_cfg) in raw.roles {
        if let Some(explicit_name) = role_cfg.name.as_deref() {
            if explicit_name != key {
                return Err(ConfigError::BadSubagentConfig(format!(
                    "role '{key}' has mismatched name '{explicit_name}'"
                )));
            }
        }
        let allowed_tools = match role_cfg.allowed_tools {
            Some(tools) => {
                let mut normalized = Vec::with_capacity(tools.len());
                for tool in tools {
                    normalized.push(agent::normalize_role_tool_name(&tool).map_err(|_| {
                        ConfigError::BadSubagentConfig(format!(
                            "role '{key}' contains an empty tool name in allowed_tools"
                        ))
                    })?);
                }
                Some(normalized)
            }
            None => None,
        };
        let disallowed_tools = match role_cfg.disallowed_tools {
            Some(tools) => {
                let mut normalized = BTreeSet::new();
                for tool in tools {
                    normalized.insert(agent::normalize_role_tool_name(&tool).map_err(|_| {
                        ConfigError::BadSubagentConfig(format!(
                            "role '{key}' contains an empty tool name in disallowed_tools"
                        ))
                    })?);
                }
                normalized
            }
            None => BTreeSet::new(),
        };
        let default_reasoning_effort = match role_cfg.default_reasoning_effort {
            Some(raw_level) => {
                let trimmed = raw_level.trim();
                let parsed = ThinkingLevel::parse(trimmed).ok_or_else(|| {
                    ConfigError::BadSubagentConfig(format!(
                        "role '{key}' has invalid default_reasoning_effort '{raw_level}'"
                    ))
                })?;
                Some(parsed)
            }
            None => None,
        };
        let prompt_mode = match role_cfg.prompt_mode {
            Some(raw_mode) => {
                let trimmed = raw_mode.trim().to_ascii_lowercase();
                match trimmed.as_str() {
                    "extend" => Some(agent::PromptMode::Extend),
                    "full" => Some(agent::PromptMode::Full),
                    _ => {
                        return Err(ConfigError::BadSubagentConfig(format!(
                            "role '{key}' has invalid prompt_mode '{raw_mode}'"
                        )));
                    }
                }
            }
            None => None,
        };
        let can_background_bash = role_cfg.can_background_bash.unwrap_or_else(|| {
            !disallowed_tools.contains("bash")
                && allowed_tools
                    .as_ref()
                    .is_none_or(|tools| tools.iter().any(|tool| tool == "bash"))
        });
        let default_model = match role_cfg.default_model.as_deref() {
            Some(raw) => agent::validate_role_model(raw)
                .map_err(|err| ConfigError::BadSubagentConfig(format!("role '{key}': {err}")))?,
            None => None,
        };
        let fork_turns = match role_cfg.fork_turns {
            Some(raw_ft) => {
                let trimmed = raw_ft.trim().to_ascii_lowercase();
                match trimmed.as_str() {
                    "all" => Some(tools::ForkTurns::All),
                    "none" => Some(tools::ForkTurns::None),
                    _ => {
                        return Err(ConfigError::BadSubagentConfig(format!(
                            "role '{key}' has invalid fork_turns '{raw_ft}'"
                        )));
                    }
                }
            }
            None => None,
        };
        let output = match role_cfg.output {
            Some(entries) => Some(parse_toml_role_output_schema(&key, entries)?),
            None => None,
        };
        let role = AgentRole {
            name: key,
            description: agent::sanitize_role_description(&role_cfg.description),
            instructions: role_cfg.instructions,
            allowed_tools,
            disallowed_tools,
            default_model,
            default_reasoning_effort,
            can_delegate: role_cfg.can_delegate,
            can_background_bash,
            max_turns: role_cfg.max_turns,
            prompt_mode,
            fork_turns,
            output,
        };
        role_catalog
            .register(role)
            .map_err(ConfigError::BadSubagentConfig)?;
    }
    Ok((max_resident_subagents, wait_bounds, role_catalog))
}

fn push_unique_enum_variant(
    variants: &mut Vec<String>,
    raw: &str,
    role_key: &str,
    field: &str,
) -> Result<(), ConfigError> {
    let variant = raw.trim();
    if variant.is_empty() {
        return Err(ConfigError::BadSubagentConfig(format!(
            "role '{role_key}' output enum field '{field}' has an empty variant"
        )));
    }
    if !variants.iter().any(|existing| existing == variant) {
        variants.push(variant.to_string());
    }
    Ok(())
}

fn parse_toml_role_output_schema(
    role_key: &str,
    entries: BTreeMap<String, toml::Value>,
) -> Result<RoleOutputSchema, ConfigError> {
    if entries.is_empty() {
        return Err(ConfigError::BadSubagentConfig(format!(
            "role '{role_key}' output schema must declare at least one property"
        )));
    }
    let mut fields = BTreeMap::new();
    for (raw_name, val) in entries {
        let field_name = raw_name.trim();
        if field_name.is_empty()
            || !field_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(ConfigError::BadSubagentConfig(format!(
                "role '{role_key}' output field '{raw_name}' contains invalid characters"
            )));
        }
        let field_type = match val {
            toml::Value::String(spec) => {
                let trimmed = spec.trim();
                if trimmed.contains('|') {
                    let mut variants = Vec::new();
                    for part in trimmed.split('|') {
                        push_unique_enum_variant(&mut variants, part, role_key, field_name)?;
                    }
                    if variants.len() < 2 {
                        return Err(ConfigError::BadSubagentConfig(format!(
                            "role '{role_key}' output enum field '{field_name}' must have at least 2 distinct variants"
                        )));
                    }
                    RoleOutputFieldType::Enum(variants)
                } else {
                    match trimmed {
                        "string" => RoleOutputFieldType::String,
                        "number" => RoleOutputFieldType::Number,
                        "boolean" => RoleOutputFieldType::Boolean,
                        _ => {
                            return Err(ConfigError::BadSubagentConfig(format!(
                                "role '{role_key}' output field '{field_name}' has unsupported type '{trimmed}'"
                            )));
                        }
                    }
                }
            }
            toml::Value::Array(items) => {
                let mut variants = Vec::new();
                for item in items {
                    let Some(s) = item.as_str() else {
                        return Err(ConfigError::BadSubagentConfig(format!(
                            "role '{role_key}' output enum field '{field_name}' variants must be non-empty strings"
                        )));
                    };
                    push_unique_enum_variant(&mut variants, s, role_key, field_name)?;
                }
                if variants.len() < 2 {
                    return Err(ConfigError::BadSubagentConfig(format!(
                        "role '{role_key}' output enum field '{field_name}' must have at least 2 distinct variants"
                    )));
                }
                RoleOutputFieldType::Enum(variants)
            }
            _ => {
                return Err(ConfigError::BadSubagentConfig(format!(
                    "role '{role_key}' output field '{field_name}' must be a primitive type or string enum"
                )));
            }
        };
        fields.insert(field_name.to_string(), field_type);
    }
    Ok(RoleOutputSchema { fields })
}

fn ephemeral_origins(
    catalog: &ProviderCatalog,
    mcp_servers: &BTreeMap<String, McpServerConfig>,
) -> SubagentOrigins {
    let revision = definition_fingerprint("");
    let mut providers = BTreeMap::new();
    for provider in &catalog.providers {
        providers.insert(
            provider.route_name.clone(),
            ProviderOrigin {
                config_ref: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: format!("provider:{}", provider.route_name),
                    revision: revision.clone(),
                },
                credential_refs: vec![CredentialRef::Unavailable],
            },
        );
    }
    let mut mcp = BTreeMap::new();
    for name in mcp_servers.keys() {
        mcp.insert(
            name.clone(),
            ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: format!("mcp:{name}"),
                revision: revision.clone(),
            },
        );
    }
    SubagentOrigins { providers, mcp }
}

/// Assemble a session policy from loaded config. Empty config keeps default
/// sensitive deny + write boundary ON and bash Unrestricted.
pub fn session_policy_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
) -> Result<SessionPolicy, ConfigError> {
    session_policy_for_workspace(cfg, cwd, false)
}

pub(crate) fn session_policy_for_workspace(
    cfg: &AppConfig,
    cwd: &Path,
    remote: bool,
) -> Result<SessionPolicy, ConfigError> {
    let mut rules = Vec::new();
    if !cfg.disable_default_deny {
        rules.extend(default_sensitive_rules());
    }
    rules.extend(cfg.permission_rules.clone());
    let policy = PermissionPolicy::compile(&rules)
        .map_err(|e| ConfigError::BadPermissionRule(e.to_string()))?;
    let policy = if remote {
        policy.with_remote_paths()
    } else {
        policy
    };
    let writable_roots = if remote {
        cfg.writable_roots
            .iter()
            .map(|root| {
                let path = if root.is_absolute() {
                    root.clone()
                } else {
                    cwd.join(root)
                };
                protocol::workspace::normalize_lexically(&path)
            })
            .collect()
    } else {
        resolve_writable_roots(cwd, &cfg.writable_roots)?
    };
    let bash_enforcement = if cfg.bash_requires_sandbox {
        BashEnforcement::RequireSandbox
    } else {
        BashEnforcement::Unrestricted
    };
    Ok(SessionPolicy {
        policy,
        writable_roots,
        enforce_workspace_boundary: cfg.enforce_workspace_boundary,
        bash_enforcement,
        sandbox_available: false,
    })
}

pub(crate) fn resolve_writable_roots(
    cwd: &Path,
    roots: &[PathBuf],
) -> Result<Vec<PathBuf>, ConfigError> {
    let cwd = canonicalize_nearest_existing(cwd)
        .map_err(|err| ConfigError::BadWritableRoot(format!("cwd {}: {err}", cwd.display())))?;
    roots
        .iter()
        .map(|root| {
            let resolved = if root.is_absolute() {
                root.clone()
            } else {
                cwd.join(root)
            };
            canonicalize_nearest_existing(&resolved)
                .map_err(|err| ConfigError::BadWritableRoot(format!("{}: {err}", root.display())))
        })
        .collect()
}

/// Validate header names by `BTreeMap` key order, keeping the last case-insensitive
/// entry and its raw string value without expanding environment variables or commands.
pub(crate) fn headers_from_map(
    map: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, ConfigError> {
    let mut headers = Vec::with_capacity(map.len());
    for (name, value) in map {
        validate_header(name, "").map_err(ConfigError::BadHeader)?;
        upsert_header(&mut headers, name.clone(), value.clone());
    }
    Ok(headers)
}

/// Merge provider-level and model-level raw headers; `overlay` overrides
/// ASCII case-insensitively and adopts `overlay`'s key casing.
pub(crate) fn merge_headers(
    base: &[(String, String)],
    overlay: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers = Vec::with_capacity(base.len() + overlay.len());
    for (name, value) in base {
        upsert_header(&mut headers, name.clone(), value.clone());
    }
    for (name, value) in overlay {
        upsert_header(&mut headers, name.clone(), value.clone());
    }
    headers
}

/// Merge `extra_headers` with `env_http_headers` (header name -> env var
/// name), validating every name and value. Nothing is silently dropped.
pub(crate) fn resolve_header_maps(
    extra_headers: &BTreeMap<String, String>,
    env_http_headers: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, ConfigError> {
    resolve_header_maps_with_policy(
        extra_headers,
        env_http_headers,
        CredentialPolicy::RequireCredentials,
    )
}

pub(crate) fn resolve_header_maps_with_policy(
    extra_headers: &BTreeMap<String, String>,
    env_http_headers: &BTreeMap<String, String>,
    policy: CredentialPolicy,
) -> Result<Vec<(String, String)>, ConfigError> {
    let mut headers = Vec::new();
    for (name, value) in extra_headers {
        validate_header(name, value).map_err(ConfigError::BadHeader)?;
        upsert_header(&mut headers, name.clone(), value.clone());
    }
    for (name, env_var) in env_http_headers {
        // Validate the name even when the secret environment value is absent.
        validate_header(name, "").map_err(ConfigError::BadHeader)?;
        let value = std::env::var(env_var)
            .ok()
            .and_then(|value| nonempty(Some(&value)));
        let Some(value) = value else {
            if !policy.requires_credentials() {
                continue;
            }
            return Err(ConfigError::MissingEnvVar {
                header: name.clone(),
                var: env_var.clone(),
            });
        };
        validate_header(name, &value).map_err(ConfigError::BadHeader)?;
        upsert_header(&mut headers, name.clone(), value);
    }
    Ok(headers)
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: String, value: String) {
    if let Some(existing) = headers
        .iter_mut()
        .find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(&name))
    {
        *existing = (name, value);
    } else {
        headers.push((name, value));
    }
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
        ConfigError::MissingEnvVar { header, var } => {
            eprintln!("environment variable {var} for header {header} is not set or is empty");
            eprintln!("env_http_headers values must name an environment variable that is set and non-empty");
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

const MCP_SERVER_FIELDS: &[&str] = &[
    "enabled",
    "command",
    "args",
    "cwd",
    "env",
    "env_vars",
    "url",
    "headers",
    "bearer_token_env_var",
    "startup_timeout_sec",
    "tool_timeout_sec",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpServerFile {
    #[serde(default = "mcp_default_true")]
    enabled: bool,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    env_vars: Vec<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    bearer_token_env_var: Option<String>,
    startup_timeout_sec: Option<u64>,
    tool_timeout_sec: Option<u64>,
}

fn mcp_default_true() -> bool {
    true
}

fn parse_mcp_servers(
    raw: BTreeMap<String, toml::Value>,
    config_dir: Option<&Path>,
) -> (BTreeMap<String, McpServerConfig>, Vec<ConfigDiagnostic>) {
    let mut servers = BTreeMap::new();
    let mut diagnostics = Vec::new();
    for (name, value) in raw {
        match parse_one_mcp_server(&name, value, config_dir) {
            Ok(config) => {
                servers.insert(name, config);
            }
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }
    (servers, diagnostics)
}

pub(crate) fn parse_one_mcp_server(
    name: &str,
    value: toml::Value,
    config_dir: Option<&Path>,
) -> Result<McpServerConfig, ConfigDiagnostic> {
    if !valid_mcp_server_name(name) {
        return Err(mcp_diagnostic(
            name,
            "name",
            format!("invalid MCP server name '{name}'"),
        ));
    }
    let Some(table) = value.as_table() else {
        return Err(mcp_diagnostic(
            name,
            "mcp_servers",
            "server config must be a table",
        ));
    };
    if let Some(unknown) = table
        .keys()
        .find(|key| !MCP_SERVER_FIELDS.contains(&key.as_str()))
    {
        return Err(mcp_diagnostic(
            name,
            unknown,
            format!("unknown field '{unknown}'"),
        ));
    }
    let parsed: McpServerFile = value.try_into().map_err(|err| {
        mcp_diagnostic(
            name,
            field_from_toml_error(&err.to_string()),
            err.to_string(),
        )
    })?;
    let mut config = McpServerConfig {
        name: name.to_string(),
        enabled: parsed.enabled,
        command: parsed.command,
        args: parsed.args,
        cwd: parsed.cwd,
        env: parsed.env,
        env_vars: parsed.env_vars,
        url: parsed.url,
        headers: parsed.headers,
        bearer_token_env_var: parsed.bearer_token_env_var,
        startup_timeout_sec: parsed
            .startup_timeout_sec
            .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SEC),
        tool_timeout_sec: parsed.tool_timeout_sec.unwrap_or(DEFAULT_TOOL_TIMEOUT_SEC),
        legacy_sse: false,
        role: Default::default(),
    };
    if let Some(cwd) = &mut config.cwd {
        if !cwd.is_absolute() {
            if let Some(dir) = config_dir {
                *cwd = dir.join(&*cwd);
            }
        }
    }
    validate_mcp_server_file(&config)?;
    Ok(config)
}

fn validate_mcp_server_file(config: &McpServerConfig) -> Result<(), ConfigDiagnostic> {
    let has_command = config
        .command
        .as_ref()
        .is_some_and(|command| !command.trim().is_empty());
    let has_url = config
        .url
        .as_ref()
        .is_some_and(|url| !url.trim().is_empty());
    match (has_command, has_url) {
        (true, false) | (false, true) => {}
        (false, false) => {
            return Err(mcp_diagnostic(
                &config.name,
                "command",
                format!("server '{}' must set command or url", config.name),
            ));
        }
        (true, true) => {
            return Err(mcp_diagnostic(
                &config.name,
                "url",
                format!("server '{}' must not set both command and url", config.name),
            ));
        }
    }
    for (field, timeout) in [
        ("startup_timeout_sec", config.startup_timeout_sec),
        ("tool_timeout_sec", config.tool_timeout_sec),
    ] {
        if !(MIN_TIMEOUT_SEC..=MAX_TIMEOUT_SEC).contains(&timeout) {
            return Err(mcp_diagnostic(
                &config.name,
                field,
                format!("timeout must be {MIN_TIMEOUT_SEC}..={MAX_TIMEOUT_SEC}"),
            ));
        }
    }
    if has_url {
        let lookup = |key: &str| {
            if config
                .bearer_token_env_var
                .as_deref()
                .is_some_and(|expected| expected == key)
            {
                Some("placeholder".into())
            } else {
                None
            }
        };
        resolve_http_config(config, lookup).map_err(|err| {
            let field = if err.to_string().contains("header") {
                "headers"
            } else {
                "url"
            };
            mcp_diagnostic(&config.name, field, err.to_string())
        })?;
    }
    Ok(())
}

fn valid_mcp_server_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("__")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn mcp_diagnostic(server: &str, field: &str, error: impl Into<String>) -> ConfigDiagnostic {
    ConfigDiagnostic {
        server: server.to_string(),
        field: field.to_string(),
        error: redact_config_error(&error.into()),
    }
}

fn field_from_toml_error(message: &str) -> &str {
    for field in MCP_SERVER_FIELDS {
        if message.contains(field) {
            return field;
        }
    }
    "mcp_servers"
}

fn redact_config_error(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        out.push_str(&rest[..scheme]);
        let after = &rest[scheme..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(after.len());
        let url = &after[..end];
        if let Some(query) = url.find('?') {
            out.push_str(&url[..query]);
            out.push_str("?…");
        } else {
            out.push_str(url);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn parse_follow_up_behavior(value: Option<&toml::Value>) -> FollowUpBehavior {
    match value {
        Some(toml::Value::String(raw)) => FollowUpBehavior::parse(raw),
        _ => FollowUpBehavior::Queue,
    }
}

fn parse_theme(value: Option<&toml::Value>) -> ThemePreference {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => ThemePreference::parse(raw),
        None => ThemePreference::Oscura,
    }
}

fn parse_run_edit_cards(value: Option<&toml::Value>) -> RunEditCards {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => RunEditCards::parse(raw),
        None => RunEditCards::Expanded,
    }
}

fn parse_show_timestamps(value: Option<&toml::Value>) -> ShowTimestamps {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => ShowTimestamps::parse(raw),
        None => ShowTimestamps::On,
    }
}

fn parse_file(file: Option<&str>) -> Result<FileConfig, ConfigError> {
    match file {
        None => Ok(FileConfig::default()),
        Some(raw) => toml::from_str(raw).map_err(|_| ConfigError::InvalidToml),
    }
}

fn first_nonempty<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    candidates.into_iter().find_map(nonempty)
}

fn document_has_api_key(doc: &toml_edit::DocumentMut) -> bool {
    table_has_api_key(doc.as_table())
}

fn table_has_api_key(table: &toml_edit::Table) -> bool {
    table
        .iter()
        .any(|(key, item)| key == "api_key" || item_has_api_key(item))
}

fn item_has_api_key(item: &toml_edit::Item) -> bool {
    if let Some(table) = item.as_table() {
        return table_has_api_key(table);
    }
    if let Some(tables) = item.as_array_of_tables() {
        return tables.iter().any(table_has_api_key);
    }
    if let Some(array) = item.as_array() {
        return array.iter().any(value_has_api_key);
    }
    if let Some(table) = item.as_inline_table() {
        return inline_table_has_api_key(table);
    }
    false
}

fn inline_table_has_api_key(table: &toml_edit::InlineTable) -> bool {
    table
        .iter()
        .any(|(key, value)| key == "api_key" || value_has_api_key(value))
}

fn value_has_api_key(value: &toml_edit::Value) -> bool {
    if let Some(table) = value.as_inline_table() {
        return inline_table_has_api_key(table);
    }
    if let Some(array) = value.as_array() {
        return array.iter().any(value_has_api_key);
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_parallel_tool_calls_from_config_toml() {
        let toml = r#"
model = "qwen-custom"
api_key = "k"

[[models]]
id = "qwen-custom"
parallel_tool_calls = false

[[models]]
id = "qwen-parallel"
parallel_tool_calls = true

[[models]]
id = "qwen-default"
"#;
        let file: FileConfig = toml::from_str(toml).expect("parse toml");
        let load = model_catalog_from_file(file.models.clone(), "qwen-custom").expect("catalog");
        assert_eq!(load.entries.len(), 3);
        assert_eq!(load.entries[0].id, "qwen-custom");
        assert_eq!(load.entries[0].parallel_tool_calls, Some(false));
        assert_eq!(load.entries[1].id, "qwen-parallel");
        assert_eq!(load.entries[1].parallel_tool_calls, Some(true));
        assert_eq!(load.entries[2].id, "qwen-default");
        assert_eq!(load.entries[2].parallel_tool_calls, None);

        let mut warnings = Vec::new();
        let caps =
            model_from_entry("default", file.models[0].clone(), true, &mut warnings).unwrap();
        assert_eq!(caps.parallel_tool_calls, Some(false));
        let caps_default =
            model_from_entry("default", file.models[2].clone(), true, &mut warnings).unwrap();
        assert_eq!(caps_default.parallel_tool_calls, None);
    }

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
    fn write_follow_up_behavior_roundtrip_preserves_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
        write_follow_up_behavior(&path, FollowUpBehavior::Steer).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"gpt-5\""));
        assert!(text.contains("follow_up_behavior = \"steer\""));
        write_follow_up_behavior(&path, FollowUpBehavior::Queue).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("follow_up_behavior = \"queue\""));
    }

    #[test]
    fn write_model_thinking_level_updates_named_provider_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
provider = "xisoft"
model = "instruct_model"

[[providers]]
id = "xisoft"
api_key = "secret"
base_url = "http://example.invalid/v1"

[[providers.models]]
id = "instruct_model"
name = "Qwen"
reasoning = true
thinking_level = "medium"

[providers.models.thinking_level_map]
off = "none"
medium = "medium"
high = "high"

[[providers.models]]
id = "other"
reasoning = true
thinking_level = "low"

[providers.models.thinking_level_map]
low = "low"

[[providers]]
id = "other-host"
api_key = "other"
base_url = "http://other.invalid/v1"

[[providers.models]]
id = "instruct_model"
reasoning = true
thinking_level = "low"

[providers.models.thinking_level_map]
low = "low"
high = "high"
"#;
        std::fs::write(&path, original).unwrap();
        write_model_thinking_level(
            &path,
            "xisoft",
            "instruct_model",
            protocol::ThinkingLevel::High,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("provider = \"xisoft\""));
        assert!(text.contains("model = \"instruct_model\""));
        assert!(text.contains("api_key = \"secret\""));
        assert!(text.contains("name = \"Qwen\""));
        assert!(text.contains("off = \"none\""));
        let catalog = load_provider_catalog(Some(&text), "instruct_model").unwrap();
        let xisoft = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "xisoft")
            .unwrap();
        assert_eq!(
            xisoft
                .models
                .iter()
                .find(|model| model.id == "instruct_model")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::High)
        );
        assert_eq!(
            xisoft
                .models
                .iter()
                .find(|model| model.id == "other")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::Low)
        );
        let other = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "other-host")
            .unwrap();
        assert_eq!(
            other.models[0].startup_thinking,
            Some(protocol::ThinkingLevel::Low)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn write_model_thinking_level_updates_implicit_models_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
model = "gpt-5"
api_key = "k"

[[models]]
id = "gpt-5"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "low", high = "high" }

[[models]]
id = "gpt-5-mini"
reasoning = true
thinking_level = "medium"
thinking_level_map = { medium = "medium", high = "high" }

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "named"

[[providers.models]]
id = "gpt-5"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "low", high = "high" }
"#,
        )
        .unwrap();
        write_model_thinking_level(&path, "default", "gpt-5", protocol::ThinkingLevel::High)
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let catalog = load_provider_catalog(Some(&text), "gpt-5").unwrap();
        let implicit = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert_eq!(
            implicit
                .models
                .iter()
                .find(|model| model.id == "gpt-5")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::High)
        );
        assert_eq!(
            implicit
                .models
                .iter()
                .find(|model| model.id == "gpt-5-mini")
                .unwrap()
                .startup_thinking,
            Some(protocol::ThinkingLevel::Medium)
        );
        let named = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "openai")
            .unwrap();
        assert_eq!(
            named.models[0].startup_thinking,
            Some(protocol::ThinkingLevel::Low)
        );
    }

    #[test]
    fn write_model_thinking_level_updates_inline_provider_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
# Keep the startup selection and the other providers unchanged.
provider = "named"
model = "m"
auth_scheme = "none"
models = [{ id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }]
providers = [
    { id = "named", base_url = "https://named.example/v1", auth_scheme = "none", api_key = "secret", models = [{ id = "m", name = "Named model", context_window = 123000, reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, { id = "other", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }] },
    { id = "other-host", base_url = "https://other.example/v1", auth_scheme = "none", models = [{ id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }] },
]
"#;
        std::fs::write(&path, original).unwrap();
        write_model_thinking_level(&path, "named", "m", ThinkingLevel::High).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Keep the startup selection"));
        let doc: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(doc["provider"].as_str(), Some("named"));
        assert_eq!(doc["model"].as_str(), Some("m"));
        let catalog = load_provider_catalog(Some(&text), "m").unwrap();
        let levels: Vec<_> = catalog
            .providers
            .iter()
            .flat_map(|provider| {
                provider.models.iter().map(|model| {
                    (
                        provider.route_name.as_str(),
                        model.id.as_str(),
                        model.startup_thinking,
                    )
                })
            })
            .collect();
        assert_eq!(
            levels,
            vec![
                ("default", "m", Some(ThinkingLevel::Low)),
                ("named", "m", Some(ThinkingLevel::High)),
                ("named", "other", Some(ThinkingLevel::Low)),
                ("other-host", "m", Some(ThinkingLevel::Low)),
            ]
        );
        let named = &catalog.providers[1];
        assert_eq!(named.api_key.as_deref(), Some("secret"));
        assert_eq!(named.models[0].name, "Named model");
        assert_eq!(named.models[0].context_window, Some(123000));
        assert_eq!(named.models[0].thinking_map[&ThinkingLevel::Low], "low");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn write_model_thinking_level_skips_unrelated_invalid_inline_models() {
        let cases = [
            (
                "default",
                r#"auth_scheme = "none"
models = [false, { id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, false]
"#,
            ),
            (
                "test",
                r#"[[providers]]
id = "test"
base_url = "https://example.invalid/v1"
auth_scheme = "none"
models = [false, { id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, false]
"#,
            ),
            (
                "test",
                r#"providers = [false, { id = "test", base_url = "https://example.invalid/v1", auth_scheme = "none", models = [false, { id = "m", reasoning = true, thinking_level = "low", thinking_level_map = { low = "low", high = "high" } }, false] }]
"#,
            ),
        ];
        for (route, original) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let before = load_provider_catalog(Some(original), "m").unwrap();
            assert_eq!(before.providers[0].route_name, route);
            assert_eq!(before.providers[0].models.len(), 1);
            assert_eq!(before.providers[0].models[0].id, "m");
            std::fs::write(&path, original).unwrap();
            write_model_thinking_level(&path, route, "m", ThinkingLevel::High).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let after = load_provider_catalog(Some(&text), "m").unwrap();
            assert_eq!(
                after.providers[0].models[0].startup_thinking,
                Some(ThinkingLevel::High)
            );
            let doc: toml::Value = toml::from_str(&text).unwrap();
            let models = if route == "default" {
                &doc["models"]
            } else {
                let provider_index = if doc["providers"][0].is_bool() { 1 } else { 0 };
                &doc["providers"][provider_index]["models"]
            };
            assert_eq!(models[0].as_bool(), Some(false));
            assert_eq!(models[2].as_bool(), Some(false));
            assert_eq!(
                write_model_thinking_level(&path, route, "missing", ThinkingLevel::High),
                Err(ConfigWriteError::ModelNotInConfig)
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn write_model_thinking_level_missing_row_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "model = \"gpt-5\"\n";
        std::fs::write(&path, original).unwrap();
        let err =
            write_model_thinking_level(&path, "default", "gpt-5", protocol::ThinkingLevel::High)
                .unwrap_err();
        assert_eq!(err, ConfigWriteError::ModelNotInConfig);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let missing = dir.path().join("absent.toml");
        let err = write_model_thinking_level(
            &missing,
            "xisoft",
            "instruct_model",
            protocol::ThinkingLevel::High,
        )
        .unwrap_err();
        assert_eq!(err, ConfigWriteError::ModelNotInConfig);
        assert!(!missing.exists());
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

    fn settings_cli() -> crate::cli::Cli {
        crate::cli::Cli::try_parse_from(["tandrio"]).unwrap()
    }

    fn settings_env() -> EnvSnapshot {
        EnvSnapshot {
            api_key: Some("test-key".into()),
            ..Default::default()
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
    fn settings_write_theme_preserves_other_keys() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"gpt-5\"\napi_key = \"secret\"\n").unwrap();
        write_top_level_string(&path, "theme", "terminal").unwrap();
        write_top_level_string(&path, "run_edit_cards", "collapsed").unwrap();
        write_top_level_u8(&path, "auto_compact_threshold_percent", 90).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"gpt-5\""));
        assert!(text.contains("api_key = \"secret\""));
        assert!(text.contains("theme = \"terminal\""));
        assert!(text.contains("run_edit_cards = \"collapsed\""));
        assert!(text.contains("auto_compact_threshold_percent = 90"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn settings_read_startup_model_defaults_and_rejects_bad_toml() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert_eq!(read_startup_model(&missing).unwrap(), "gpt-5");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "api_key = \"x\"\n").unwrap();
        assert_eq!(read_startup_model(&path).unwrap(), "gpt-5");
        std::fs::write(&path, "model = \"gpt-5-mini\"\n").unwrap();
        assert_eq!(read_startup_model(&path).unwrap(), "gpt-5-mini");
        std::fs::write(&path, "model = [\n").unwrap();
        assert_eq!(
            read_startup_model(&path),
            Err(ConfigWriteError::InvalidToml)
        );
    }

    fn expect_catalog(text: &str) -> ProviderCatalog {
        load_provider_catalog(Some(text), "gpt-5").expect("provider catalog")
    }

    #[test]
    fn provider_catalog_without_models_array_synthesizes_startup_model() {
        let catalog = load_provider_catalog(Some("auth_scheme = \"none\"\n"), "gpt-5.1").unwrap();
        assert_eq!(catalog.providers.len(), 1);
        let provider = &catalog.providers[0];
        assert_eq!(provider.route_name, "default");
        assert_eq!(provider.api, ApiBackend::ChatCompletions);
        assert_eq!(provider.base_url, "https://api.openai.com/v1");
        assert_eq!(provider.auth, AuthScheme::None);
        assert_eq!(provider.models.len(), 1);
        let model = &provider.models[0];
        assert_eq!(model.id, "gpt-5.1");
        assert_eq!(model.name, "gpt-5.1");
        assert!(model.context_window.is_none());
        assert!(model.max_completion_tokens.is_none());
        assert!(model.accepts_images);
        assert!(!model.reasoning);
        assert!(model.startup_thinking.is_none());
        assert!(model.thinking_map.is_empty());
        assert_eq!(
            catalog.default_thinking_level,
            protocol::ThinkingLevel::Medium
        );
        assert!(catalog.warnings.is_empty());
    }

    #[test]
    fn provider_catalog_selection_keys_do_not_synthesize_default() {
        let catalog = expect_catalog(
            r#"
provider = "openai"
model = "gpt-5"
default_thinking_level = "low"

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "named"

[[providers.models]]
id = "gpt-5"
"#,
        );
        assert_eq!(
            catalog
                .providers
                .iter()
                .map(|provider| provider.route_name.as_str())
                .collect::<Vec<_>>(),
            vec!["openai"]
        );
        assert_eq!(catalog.default_thinking_level, protocol::ThinkingLevel::Low);
        assert!(catalog.warnings.is_empty());
    }

    #[test]
    fn provider_catalog_top_level_base_url_synthesizes_default() {
        let catalog = load_provider_catalog(
            Some(
                r#"
base_url = "https://top.example/v1"
api_key = "top-key"

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "named"

[[providers.models]]
id = "gpt-5"
"#,
            ),
            "startup-model",
        )
        .unwrap();
        assert_eq!(catalog.providers.len(), 2);
        assert_eq!(catalog.providers[0].route_name, "default");
        assert_eq!(catalog.providers[0].base_url, "https://top.example/v1");
        assert_eq!(catalog.providers[0].api_key.as_deref(), Some("top-key"));
        assert_eq!(catalog.providers[0].models.len(), 1);
        assert_eq!(catalog.providers[0].models[0].id, "startup-model");
        assert!(catalog.providers[0].models[0].accepts_images);
        assert!(!catalog.providers[0].models[0].reasoning);
        assert_eq!(catalog.providers[1].route_name, "openai");
        assert_eq!(catalog.providers[1].api_key.as_deref(), Some("named"));
    }

    #[test]
    fn provider_catalog_named_default_id_is_skipped() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "default"
base_url = "https://api.openai.com/v1"
api_key = "nope"

[[providers.models]]
id = "hidden"
"#,
        );
        assert!(catalog.providers.is_empty());
        assert_eq!(
            catalog.warnings,
            vec!["provider id default is reserved".to_string()]
        );
    }

    #[test]
    fn provider_catalog_reasoning_without_map_skips_model() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
reasoning = true
"#,
        );
        assert!(catalog
            .providers
            .iter()
            .all(|provider| provider.models.iter().all(|model| model.id != "gpt-5")));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "missing thinking_level_map"));
    }

    #[test]
    fn provider_catalog_named_model_without_input_rejects_images() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
"#,
        );
        assert_eq!(catalog.providers.len(), 1);
        assert!(!catalog.providers[0].models[0].accepts_images);
    }

    /// Lib tests share one process, so env edits must not overlap.
    fn provider_catalog_env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        &LOCK
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn with_provider_catalog_env<T>(key: &'static str, value: &str, body: impl FnOnce() -> T) -> T {
        let _lock = provider_catalog_env_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _guard = EnvVarGuard::set(key, value);
        body()
    }

    #[test]
    fn provider_catalog_tandrio_api_key_is_not_copied_to_named_provider() {
        let catalog = load_provider_catalog_with_key(
            Some(
                r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"

[[providers.models]]
id = "gpt-5"
"#,
            ),
            "gpt-5",
            Some("env-secret".into()),
            CredentialPolicy::RequireCredentials,
        )
        .unwrap();
        assert!(catalog
            .providers
            .iter()
            .all(|provider| provider.api_key.as_deref() != Some("env-secret")));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning.contains("missing api key")));
    }

    #[test]
    fn provider_catalog_nested_api_key_keeps_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[providers]]\nid = \"openai\"\napi_key = \"secret\"\n",
        )
        .unwrap();
        write_top_level_string(&path, "theme", "terminal").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("theme = \"terminal\""));
        assert!(text.contains("api_key = \"secret\""));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn provider_catalog_tandrio_api_key_fills_implicit_default() {
        let catalog = load_provider_catalog_with_key(
            None,
            "gpt-5",
            Some("env-secret".into()),
            CredentialPolicy::RequireCredentials,
        )
        .unwrap();
        assert_eq!(catalog.providers.len(), 1);
        assert_eq!(catalog.providers[0].route_name, "default");
        assert_eq!(catalog.providers[0].api_key.as_deref(), Some("env-secret"));
    }

    #[test]
    fn provider_catalog_inline_api_key_wins_over_env() {
        let catalog = with_provider_catalog_env("TANDRIO_TEST_PROVIDER_KEY", "from-env", || {
            expect_catalog(
                r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "inline"
api_key_env = "TANDRIO_TEST_PROVIDER_KEY"

[[providers.models]]
id = "gpt-5"
"#,
            )
        });
        assert_eq!(catalog.providers[0].api_key.as_deref(), Some("inline"));
    }

    #[test]
    fn provider_catalog_duplicate_provider_keeps_first() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://first.example/v1"
api_key = "first"

[[providers.models]]
id = "gpt-5"

[[providers]]
id = "openai"
base_url = "https://second.example/v1"
api_key = "second"

[[providers.models]]
id = "other"
"#,
        );
        assert_eq!(catalog.providers.len(), 1);
        assert_eq!(catalog.providers[0].base_url, "https://first.example/v1");
        assert_eq!(
            catalog.warnings,
            vec!["duplicate provider id: openai".to_string()]
        );
    }

    #[test]
    fn provider_catalog_duplicate_model_keeps_later() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
name = "First"
context_window = 10

[[providers.models]]
id = " gpt-5 "
name = "Second"
"#,
        );
        assert_eq!(catalog.providers[0].models.len(), 1);
        assert_eq!(catalog.providers[0].models[0].name, "Second");
        assert!(catalog.providers[0].models[0].context_window.is_none());
        assert_eq!(
            catalog.warnings,
            vec!["duplicate model id: openai/gpt-5".to_string()]
        );
    }

    #[test]
    fn provider_catalog_unknown_input_and_thinking_level_are_dropped() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
input = ["audio", "image", "text"]
reasoning = true
thinking_level = "HIGH"
thinking_level_map = { low = "l", turbo = "t", high = "h" }
"#,
        );
        let model = &catalog.providers[0].models[0];
        assert!(model.accepts_images);
        assert_eq!(model.startup_thinking, Some(protocol::ThinkingLevel::High));
        assert_eq!(
            model
                .thinking_map
                .get(&protocol::ThinkingLevel::Low)
                .map(String::as_str),
            Some("l")
        );
        assert_eq!(
            model
                .thinking_map
                .get(&protocol::ThinkingLevel::High)
                .map(String::as_str),
            Some("h")
        );
        assert_eq!(model.thinking_map.len(), 2);
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown input: audio"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown thinking level: turbo"));
    }

    #[test]
    fn provider_catalog_dotted_thinking_map_is_read() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
name = "GPT-5"
reasoning = true
thinking_level = "high"

[providers.models.thinking_level_map]
low = "low"
medium = "medium"
high = "high"
xhigh = "xhigh"
"#,
        );
        let model = &catalog.providers[0].models[0];
        assert_eq!(model.name, "GPT-5");
        assert!(model.reasoning);
        assert_eq!(model.startup_thinking, Some(protocol::ThinkingLevel::High));
        assert_eq!(model.thinking_map.len(), 4);
        assert!(catalog.warnings.is_empty());
    }

    #[test]
    fn provider_catalog_empty_thinking_map_value_is_dropped() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
reasoning = true
thinking_level_map = { low = "l", high = "" }
"#,
        );
        let model = &catalog.providers[0].models[0];
        assert_eq!(model.thinking_map.len(), 1);
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "empty thinking level: high"));
    }

    #[test]
    fn provider_catalog_thinking_level_outside_map_is_none() {
        let catalog = expect_catalog(
            r#"
default_thinking_level = "max"

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
reasoning = true
thinking_level = "max"
thinking_level_map = { low = "l", high = "h" }
"#,
        );
        assert!(catalog.providers[0].models[0].startup_thinking.is_none());
        assert_eq!(catalog.default_thinking_level, protocol::ThinkingLevel::Max);
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "thinking_level not in map: max"));
        assert!(!catalog
            .warnings
            .iter()
            .any(|warning| warning.contains("clamp")));
    }

    #[test]
    fn provider_catalog_invalid_default_thinking_level_is_medium() {
        let catalog = expect_catalog(
            r#"
default_thinking_level = "x-high"
auth_scheme = "none"
"#,
        );
        assert_eq!(
            catalog.default_thinking_level,
            protocol::ThinkingLevel::Medium
        );
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown default_thinking_level: x-high"));
    }

    #[test]
    fn provider_catalog_reasoning_false_ignores_map() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
reasoning = false
thinking_level = "high"
thinking_level_map = { high = "h" }
"#,
        );
        let model = &catalog.providers[0].models[0];
        assert!(!model.reasoning);
        assert!(model.thinking_map.is_empty());
        assert!(model.startup_thinking.is_none());
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "thinking_level_map ignored"));
    }

    #[test]
    fn provider_catalog_invalid_toml_fails_file() {
        let err = load_provider_catalog(Some("[[providers]\n"), "gpt-5").unwrap_err();
        assert_eq!(err, ConfigError::InvalidToml);
    }

    #[test]
    fn startup_model_string_context_window_drops_that_model() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "bad"
base_url = "https://bad.example/v1"
api_key = "k"

[[providers.models]]
id = "broken"
context_window = "huge"

[[providers.models]]
id = "kept"

[[providers]]
id = "ok"
base_url = "https://ok.example/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
"#,
        );
        let bad = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "bad")
            .expect("good model on the bad provider must remain");
        assert!(bad.models.iter().any(|model| model.id == "kept"));
        assert!(bad.models.iter().all(|model| model.id != "broken"));
        assert!(catalog
            .providers
            .iter()
            .any(|provider| provider.route_name == "ok"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "invalid model: bad/broken"));
    }

    #[test]
    fn provider_catalog_skipped_provider_keeps_the_rest() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = ""

[[providers]]
id = "a/b"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "m"

[[providers]]
id = "has space"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "m"

[[providers]]
id = "bad-api"
api = "nope"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "m"

[[providers]]
id = "bad-url"
base_url = "ftp://nope"
api_key = "k"

[[providers.models]]
id = "m"

[[providers]]
id = "no-key"
base_url = "https://api.openai.com/v1"

[[providers.models]]
id = "m"

[[providers]]
id = "bad-header"
base_url = "https://api.openai.com/v1"
api_key = "k"
headers = { "bad name" = "v" }

[[providers.models]]
id = "m"

[[providers]]
id = "open"
base_url = "https://open.example/v1"
auth_scheme = "none"

[[providers.models]]
id = ""

[[providers.models]]
id = "kept"
input = ["image"]

[[providers]]
id = "ok"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
"#,
        );
        assert_eq!(
            catalog
                .providers
                .iter()
                .map(|provider| provider.route_name.as_str())
                .collect::<Vec<_>>(),
            vec!["open", "ok"]
        );
        assert!(catalog.providers[0].api_key.is_none());
        assert!(catalog.providers[0].models[0].accepts_images);
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "provider id is empty"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "invalid provider id: a/b"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "invalid provider id: has space"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown api: nope"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "invalid base_url: ftp://nope"));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning.contains("missing api key") && warning.contains("no-key")));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning.contains("invalid header for provider bad-header")));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "empty model id"));
    }

    #[test]
    fn provider_catalog_empty_result_is_success() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "openai"
api = "nope"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "m"
"#,
        );
        assert!(catalog.providers.is_empty());
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown api: nope"));
    }

    #[test]
    fn provider_catalog_implicit_omitted_input_accepts_images() {
        let catalog = expect_catalog(
            r#"
auth_scheme = "none"

[[models]]
id = "gpt-5"

[[models]]
id = "text-only"
input = ["text"]
"#,
        );
        assert!(catalog.providers[0].models[0].accepts_images);
        assert!(!catalog.providers[0].models[1].accepts_images);
    }

    #[test]
    fn provider_catalog_context_window_synthesizes_default_without_copying() {
        let catalog = expect_catalog(
            r#"
context_window = 1000
auth_scheme = "none"

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
"#,
        );
        assert_eq!(catalog.providers[0].route_name, "default");
        assert!(catalog.providers[0].models[0].context_window.is_none());
        assert_eq!(catalog.providers[1].route_name, "openai");
    }

    #[test]
    fn provider_catalog_only_implicit_fills_app_capabilities() {
        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some(
                r#"
auth_scheme = "none"
model = "vision-off"

[[models]]
id = "vision-off"
input = ["text"]
reasoning = true
thinking_level = "high"
thinking_level_map = { low = "L", high = "H" }
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.model, "vision-off");
        assert_eq!(cfg.route_name, "default");
        assert!(!cfg.accepts_images);
        assert!(cfg.reasoning);
        assert_eq!(cfg.thinking_level, Some(protocol::ThinkingLevel::High));
        assert_eq!(
            cfg.thinking_map
                .get(&protocol::ThinkingLevel::High)
                .map(String::as_str),
            Some("H")
        );
        assert_eq!(cfg.catalog.providers.len(), 1);
        assert_eq!(
            cfg.catalog.default_thinking_level,
            protocol::ThinkingLevel::Medium
        );
    }

    #[test]
    fn provider_catalog_named_startup_uses_resolved_route() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
input = ["text"]
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.model, "gpt-5");
        assert_eq!(cfg.api_key.as_deref(), Some("named-key"));
        assert!(!cfg.accepts_images);

        let cfg = load_config(
            &settings_cli(),
            &settings_env(),
            Some(
                r#"
api_key = "file-key"
model = "top-model"

[[models]]
id = "top-model"
input = ["text"]

[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
input = ["image"]
reasoning = true
thinking_level = "max"
thinking_level_map = { max = "max" }
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("file-key"));
        assert_eq!(cfg.model, "top-model");
        assert_eq!(cfg.route_name, "default");
        assert!(!cfg.accepts_images);
        assert!(!cfg.reasoning);
        assert!(cfg.thinking_level.is_none());
        assert!(cfg.thinking_map.is_empty());
        assert!(cfg
            .catalog
            .providers
            .iter()
            .any(|provider| provider.route_name == "default"));
        assert!(cfg
            .catalog
            .providers
            .iter()
            .any(|provider| provider.route_name == "openai"));
        let implicit = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert!(!implicit.models[0].accepts_images);
    }

    fn token_catalog(providers: Vec<ProviderDefinition>) -> ProviderCatalog {
        ProviderCatalog {
            prompt_cache_enabled: true,
            providers,
            warnings: Vec::new(),
            default_thinking_level: ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        }
    }

    fn token_provider(route: &str, model_ids: &[&str]) -> ProviderDefinition {
        ProviderDefinition {
            prompt_cache_overrides: Default::default(),
            route_name: route.to_string(),
            api: ApiBackend::ChatCompletions,
            base_url: format!("https://{route}.example/v1"),
            auth: AuthScheme::Bearer,
            api_key: Some("k".to_string()),
            headers: Vec::new(),
            query_params: Vec::new(),
            model_discovery: true,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            models: model_ids.iter().copied().map(synthetic_model).collect(),
        }
    }

    #[test]
    fn resolve_model_token_qwen_slash_without_provider_is_full_id() {
        let catalog = token_catalog(vec![token_provider("default", &["Qwen/Qwen3-32B"])]);
        let resolved = resolve_model_token(&catalog, "Qwen/Qwen3-32B").unwrap();
        assert_eq!(resolved.route_name, "default");
        assert_eq!(resolved.model.id, "Qwen/Qwen3-32B");

        let resolved = resolve_model_token(&catalog, "default/Qwen/Qwen3-32B").unwrap();
        assert_eq!(resolved.route_name, "default");
        assert_eq!(resolved.model.id, "Qwen/Qwen3-32B");
    }

    #[test]
    fn resolve_model_token_qwen_prefix_selects_provider_model() {
        let catalog = token_catalog(vec![
            token_provider("default", &["Qwen/Qwen3-32B"]),
            token_provider("Qwen", &["Qwen3-32B"]),
        ]);
        let resolved = resolve_model_token(&catalog, "Qwen/Qwen3-32B").unwrap();
        assert_eq!(resolved.route_name, "Qwen");
        assert_eq!(resolved.model.id, "Qwen3-32B");
    }

    #[test]
    fn resolve_model_token_named_prefix_miss_does_not_fall_through() {
        let catalog = token_catalog(vec![
            token_provider("default", &["Qwen/Qwen3-32B"]),
            token_provider("Qwen", &["other"]),
        ]);
        let err = resolve_model_token(&catalog, "Qwen/Qwen3-32B").unwrap_err();
        assert_eq!(
            err,
            ModelTokenError::Unknown {
                token: "Qwen/Qwen3-32B".to_string(),
            }
        );
    }

    #[test]
    fn resolve_model_token_prefix_is_case_sensitive() {
        let catalog = token_catalog(vec![token_provider("Qwen", &["Qwen3-32B"])]);
        let lower = resolve_model_token(&catalog, "qwen/Qwen3-32B").unwrap_err();
        assert_eq!(
            lower,
            ModelTokenError::Unknown {
                token: "qwen/Qwen3-32B".to_string(),
            }
        );
        let mismatch = resolve_model_token(&catalog, "Qwen/qwen3-32b").unwrap_err();
        assert_eq!(
            mismatch,
            ModelTokenError::Unknown {
                token: "Qwen/qwen3-32b".to_string(),
            }
        );
    }

    #[test]
    fn resolve_model_token_ambiguous_lists_catalog_order() {
        let catalog = token_catalog(vec![
            token_provider("a", &["shared"]),
            token_provider("b", &["shared"]),
        ]);
        let err = resolve_model_token(&catalog, "shared").unwrap_err();
        assert_eq!(
            err,
            ModelTokenError::Ambiguous {
                token: "shared".to_string(),
                choices: vec!["a/shared".to_string(), "b/shared".to_string()],
            }
        );
    }

    #[test]
    fn resolve_model_token_named_only_provider_starts() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
input = ["text"]
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.model, "gpt-5");
        assert_eq!(cfg.base_url, "https://named.example/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("named-key"));
        assert!(!cfg.accepts_images);
        assert!(cfg.endpoint_override_notice.is_none());
        assert_ne!(cfg.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn resolve_model_token_flat_fields_follow_named_provider() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
provider = "openai"

[[providers]]
id = "openai"
api = "messages"
base_url = "https://named.example/v1"
api_key = "named-key"
auth_scheme = "bearer"
headers = { "x-tenant" = "acme" }
query_params = { "api-version" = "2024-05-01" }
model_discovery = false
models_url = "https://catalog.example/v1/models"
models_inherit_request_config = true
include_stream_options = false

[[providers.models]]
id = "gpt-named"
input = ["text"]
context_window = 1111
max_completion_tokens = 222
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "L", high = "H" }
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.api, ApiBackend::Messages);
        assert_eq!(cfg.auth, AuthScheme::Bearer);
        assert_eq!(cfg.base_url, "https://named.example/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("named-key"));
        assert_eq!(cfg.model, "gpt-named");
        assert_eq!(
            cfg.headers,
            vec![("x-tenant".to_string(), "acme".to_string())]
        );
        assert_eq!(
            cfg.query_params,
            vec![("api-version".to_string(), "2024-05-01".to_string())]
        );
        assert!(!cfg.model_discovery);
        assert_eq!(
            cfg.models_url.as_deref(),
            Some("https://catalog.example/v1/models")
        );
        assert!(cfg.models_inherit_request_config);
        assert!(!cfg.include_stream_options);
        assert_eq!(cfg.context_window, 1111);
        assert!(cfg.context_window_overridden);
        assert_eq!(cfg.max_completion_tokens, 222);
        assert!(cfg.max_completion_tokens_overridden);
        assert!(!cfg.accepts_images);
        assert!(cfg.reasoning);
        assert_eq!(cfg.thinking_level, Some(ThinkingLevel::Low));
        assert_eq!(
            cfg.thinking_map
                .get(&ThinkingLevel::Low)
                .map(String::as_str),
            Some("L")
        );
        assert!(cfg.endpoint_override_notice.is_none());
    }

    #[test]
    fn resolve_model_token_omitted_implicit_model_still_starts() {
        let env = EnvSnapshot {
            api_key: Some("env-key".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &settings_cli(),
            &env,
            Some(
                r#"
api_key = "file-key"
model = "not-listed"
context_window = 4242

[[models]]
id = "listed"
input = ["text"]
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "L" }

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "named-model"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.model, "not-listed");
        assert_eq!(cfg.route_name, "default");
        assert!(cfg.accepts_images);
        assert!(!cfg.reasoning);
        assert!(cfg.thinking_level.is_none());
        assert!(cfg.thinking_map.is_empty());
        assert_eq!(cfg.context_window, 4242);
        assert!(cfg.context_window_overridden);
        assert!(!cfg.max_completion_tokens_overridden);
        assert_eq!(cfg.max_completion_tokens, DEFAULT_MAX_COMPLETION_TOKENS);
        assert_eq!(cfg.api_key.as_deref(), Some("file-key"));
        assert!(cfg.catalog.providers.iter().any(|provider| {
            provider.route_name == "default"
                && provider.models.iter().all(|model| model.id != "not-listed")
        }));
        assert!(cfg
            .catalog
            .providers
            .iter()
            .any(|provider| provider.route_name == "openai"));
    }

    #[test]
    fn resolve_model_token_skipped_provider_is_config_error() {
        let file = r#"
[[providers]]
id = "gone"
base_url = "https://gone.example/v1"

[[providers.models]]
id = "m"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gone/m"
"#;
        let mut cli = settings_cli();
        cli.model = Some("gone/m".to_string());
        let err = load_config(&cli, &EnvSnapshot::default(), Some(file)).unwrap_err();
        assert_eq!(err.to_string(), "unknown model: gone/m");

        let mut cli = settings_cli();
        cli.model = None;
        let file = r#"
provider = "gone"

[[providers]]
id = "gone"
base_url = "https://gone.example/v1"

[[providers.models]]
id = "m"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#;
        let err = load_config(&cli, &EnvSnapshot::default(), Some(file)).unwrap_err();
        assert_eq!(err.to_string(), "unknown model: gone");
    }

    #[test]
    fn resolve_model_token_all_providers_skipped_is_config_error() {
        let err = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "openai"
base_url = "https://named.example/v1"

[[providers.models]]
id = "gpt-5"
"#,
            ),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::MissingApiKey), "{err}");
        assert!(!err.to_string().contains("api.openai.com"));
    }

    #[test]
    fn resolve_model_token_named_windows_ignore_top_level() {
        let file = r#"
provider = "openai"
context_window = 99999
max_completion_tokens = 111

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
context_window = 3333
"#;
        let cfg = load_config(&settings_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.context_window, 3333);
        assert!(cfg.context_window_overridden);
        assert_eq!(cfg.max_completion_tokens, DEFAULT_MAX_COMPLETION_TOKENS);
        assert!(!cfg.max_completion_tokens_overridden);

        let file = r#"
provider = "openai"
context_window = 99999
max_completion_tokens = 111

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#;
        let cfg = load_config(&settings_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
        assert_eq!(cfg.context_window, DEFAULT_CONTEXT_WINDOW);
        assert!(!cfg.context_window_overridden);
        assert_eq!(cfg.max_completion_tokens, DEFAULT_MAX_COMPLETION_TOKENS);
        assert!(!cfg.max_completion_tokens_overridden);

        let mut cli = settings_cli();
        cli.context_window = Some(50);
        cli.max_completion_tokens = Some(60);
        let cfg = load_config(&cli, &EnvSnapshot::default(), Some(file)).unwrap();
        assert_eq!(cfg.context_window, 50);
        assert!(cfg.context_window_overridden);
        assert_eq!(cfg.max_completion_tokens, 60);
        assert!(cfg.max_completion_tokens_overridden);
    }

    #[test]
    fn implicit_top_level_windows_apply_to_omitted_models() {
        let file = r#"
auth_scheme = "none"
context_window = 4242
max_completion_tokens = 100

[[models]]
id = "gpt-5"

[[models]]
id = "gpt-5-mini"
context_window = 50

[[providers]]
id = "named"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "plain"
"#;
        let catalog =
            load_process_catalog(Some(file), &settings_cli(), &EnvSnapshot::default()).unwrap();
        let implicit = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        let gpt5 = implicit
            .models
            .iter()
            .find(|model| model.id == "gpt-5")
            .unwrap();
        let named = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "named")
            .unwrap();
        assert!(gpt5.context_window.is_none());
        assert!(named.models[0].context_window.is_none());
        assert_eq!(catalog.implicit_context_window, Some(4242));
        assert_eq!(catalog.implicit_max_completion_tokens, Some(100));

        let routes = crate::route_snapshots_from_catalog(&catalog);
        let window = |route_name: &str, model_id: &str| {
            let route = routes
                .iter()
                .find(|route| route.route_name == route_name && route.model_id == model_id)
                .unwrap_or_else(|| panic!("missing {route_name}/{model_id}"));
            (
                route.endpoint.context_window,
                route.endpoint.context_window_overridden,
                route.endpoint.max_completion_tokens,
                route.endpoint.max_completion_tokens_overridden,
            )
        };
        assert_eq!(window("default", "gpt-5"), (4242, true, 100, true));
        assert_eq!(window("default", "gpt-5-mini"), (50, true, 100, true));
        assert_eq!(
            window("named", "plain"),
            (
                DEFAULT_CONTEXT_WINDOW,
                false,
                DEFAULT_MAX_COMPLETION_TOKENS,
                false
            )
        );

        let mut cli = settings_cli();
        cli.context_window = Some(7);
        let cfg = load_config(&cli, &EnvSnapshot::default(), Some(file)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let wiring = crate::session_wiring_from_app_config(
            &cfg,
            dir.path(),
            protocol::ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        )
        .unwrap();
        let startup = |route_name: &str, model_id: &str| {
            let route = wiring
                .routing()
                .routes
                .iter()
                .find(|route| route.route_name == route_name && route.model_id == model_id)
                .unwrap_or_else(|| panic!("missing {route_name}/{model_id}"));
            (
                route.endpoint.context_window,
                route.endpoint.context_window_overridden,
                route.endpoint.max_completion_tokens,
                route.endpoint.max_completion_tokens_overridden,
            )
        };
        assert_eq!(startup("default", "gpt-5"), (7, true, 100, true));
        assert_eq!(startup("default", "gpt-5-mini"), (50, true, 100, true));
        assert_eq!(
            startup("named", "plain"),
            (
                DEFAULT_CONTEXT_WINDOW,
                false,
                DEFAULT_MAX_COMPLETION_TOKENS,
                false
            )
        );

        let zero = load_process_catalog(
            Some(
                r#"
auth_scheme = "none"
context_window = 0
max_completion_tokens = 0

[[models]]
id = "gpt-5"
"#,
            ),
            &settings_cli(),
            &EnvSnapshot::default(),
        )
        .unwrap();
        assert!(zero.implicit_context_window.is_none());
        assert!(zero.implicit_max_completion_tokens.is_none());
        let zero_routes = crate::route_snapshots_from_catalog(&zero);
        assert_eq!(
            zero_routes[0].endpoint.context_window,
            DEFAULT_CONTEXT_WINDOW
        );
        assert!(!zero_routes[0].endpoint.context_window_overridden);
        assert_eq!(
            zero_routes[0].endpoint.max_completion_tokens,
            DEFAULT_MAX_COMPLETION_TOKENS
        );
        assert!(!zero_routes[0].endpoint.max_completion_tokens_overridden);
    }

    #[test]
    fn resolve_model_token_clamps_default_thinking_level() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
provider = "openai"
default_thinking_level = "medium"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "thinker"
reasoning = true
thinking_level_map = { low = "L", high = "H" }

[[providers.models]]
id = "other"
reasoning = true
thinking_level = "low"
thinking_level_map = { low = "L" }
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.model, "thinker");
        assert_eq!(cfg.thinking_level, Some(ThinkingLevel::High));
        assert_eq!(
            cfg.thinking_map
                .get(&ThinkingLevel::High)
                .map(String::as_str),
            Some("H")
        );
    }

    #[test]
    fn resolve_model_token_reasoning_false_stores_no_thinking_level() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
provider = "openai"
default_thinking_level = "high"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "plain"
reasoning = false
thinking_level = "high"
thinking_level_map = { high = "H" }
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.model, "plain");
        assert!(!cfg.reasoning);
        assert!(cfg.thinking_level.is_none());
        assert!(cfg.thinking_map.is_empty());
    }

    #[test]
    fn resolve_model_token_provider_and_model_do_not_split() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
provider = "openai"
model = "Qwen/Qwen3-32B"

[[providers]]
id = "openai"
base_url = "https://openai.example/v1"
api_key = "x"

[[providers.models]]
id = "Qwen/Qwen3-32B"

[[providers]]
id = "Qwen"
base_url = "https://qwen.example/v1"
api_key = "q"

[[providers.models]]
id = "Qwen3-32B"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.model, "Qwen/Qwen3-32B");
        assert_eq!(cfg.base_url, "https://openai.example/v1");
    }

    #[test]
    fn resolve_model_token_cli_and_env_model_override_file_keys() {
        let file = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
base_url = "https://openai.example/v1"
api_key = "x"

[[providers.models]]
id = "gpt-5"

[[providers]]
id = "Qwen"
base_url = "https://qwen.example/v1"
api_key = "q"

[[providers.models]]
id = "Qwen3-32B"
"#;
        let mut cli = settings_cli();
        cli.model = Some("Qwen/Qwen3-32B".to_string());
        let cfg = load_config(&cli, &EnvSnapshot::default(), Some(file)).unwrap();
        assert_eq!(cfg.route_name, "Qwen");
        assert_eq!(cfg.model, "Qwen3-32B");
        assert_eq!(cfg.base_url, "https://qwen.example/v1");

        let env = EnvSnapshot {
            model: Some("Qwen/Qwen3-32B".to_string()),
            ..Default::default()
        };
        let cfg = load_config(&settings_cli(), &env, Some(file)).unwrap();
        assert_eq!(cfg.route_name, "Qwen");
        assert_eq!(cfg.model, "Qwen3-32B");
    }

    #[test]
    fn resolve_model_token_ambiguous_model_fails_startup() {
        let mut cli = settings_cli();
        cli.model = Some("shared".to_string());
        let err = load_config(
            &cli,
            &EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "a"
base_url = "https://a.example/v1"
api_key = "a"

[[providers.models]]
id = "shared"

[[providers]]
id = "b"
base_url = "https://b.example/v1"
api_key = "b"

[[providers.models]]
id = "shared"
"#,
            ),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "ambiguous model: shared (a/shared, b/shared)"
        );
    }

    #[test]
    fn resolve_model_token_prefix_split_synthesizes_bare_id() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
auth_scheme = "none"
model = "default/gpt-custom"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.model, "gpt-custom");
        assert_eq!(cfg.route_name, "default");
        assert_eq!(cfg.catalog.providers[0].models[0].id, "gpt-custom");

        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
auth_scheme = "none"
model = "Qwen/Qwen3-32B"

[[providers]]
id = "Qwen"
base_url = "https://qwen.example/v1"
api_key = "q"

[[providers.models]]
id = "Qwen3-32B"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "Qwen");
        assert_eq!(cfg.model, "Qwen3-32B");
        let default_provider = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert_eq!(default_provider.models[0].id, "Qwen3-32B");
    }

    #[test]
    fn resolve_model_token_unspecified_default_wins_over_named() {
        let env = EnvSnapshot {
            api_key: Some("env-key".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &settings_cli(),
            &env,
            Some(
                r#"
api_key = "file-key"

[[models]]
id = "gpt-5"
input = ["text"]

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "from-named"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "default");
        assert_eq!(cfg.model, "gpt-5");
        assert!(!cfg.accepts_images);
        assert_eq!(cfg.api_key.as_deref(), Some("file-key"));
        assert_ne!(cfg.base_url, "https://named.example/v1");

        let cfg = load_config(
            &settings_cli(),
            &env,
            Some(
                r#"
api_key = "file-key"

[[models]]
id = "from-default"
input = ["text"]

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "from-named"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "default");
        assert_eq!(cfg.model, "gpt-5");
        assert!(cfg.accepts_images);
        assert!(cfg.catalog.providers.iter().any(|provider| {
            provider.route_name == "default"
                && provider.models.iter().all(|model| model.id != "gpt-5")
                && provider
                    .models
                    .iter()
                    .any(|model| model.id == "from-default")
        }));
    }

    #[test]
    fn resolve_model_token_unspecified_uses_first_named_model() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "first"

[[providers.models]]
id = "second"

[[providers]]
id = "other"
base_url = "https://other.example/v1"
api_key = "other-key"

[[providers.models]]
id = "other-model"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.model, "first");
        assert_eq!(cfg.base_url, "https://named.example/v1");
    }

    #[test]
    fn resolve_model_token_env_api_key_does_not_replace_inline_provider_key() {
        let env = EnvSnapshot {
            api_key: Some("env-secret".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &settings_cli(),
            &env,
            Some(
                r#"
api_key = "inline"
model = "top"

[[models]]
id = "top"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "default");
        assert_eq!(cfg.model, "top");
        assert_eq!(cfg.api_key.as_deref(), Some("inline"));
        let named = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "openai")
            .unwrap();
        assert_eq!(named.api_key.as_deref(), Some("named-key"));
        assert!(cfg.endpoint_override_notice.is_none());
    }

    #[test]
    fn resolve_model_token_env_api_key_does_not_synthesize_default() {
        let env = EnvSnapshot {
            api_key: Some("env-secret".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &settings_cli(),
            &env,
            Some(
                r#"
provider = "openai"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.api_key.as_deref(), Some("named-key"));
        assert!(cfg
            .catalog
            .providers
            .iter()
            .all(|provider| provider.route_name != "default"));
        assert!(cfg.endpoint_override_notice.is_none());
    }

    #[test]
    fn resolve_model_token_env_base_url_sets_notice_without_rewriting_named() {
        let env = EnvSnapshot {
            api_key: Some("env-secret".into()),
            base_url: Some("https://env.example/v1".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &settings_cli(),
            &env,
            Some(
                r#"
provider = "openai"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#,
            ),
        )
        .unwrap();
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.base_url, "https://named.example/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("named-key"));
        let named = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "openai")
            .unwrap();
        assert_eq!(named.base_url, "https://named.example/v1");
        let implicit = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert_eq!(implicit.base_url, "https://env.example/v1");
        assert_eq!(implicit.api_key.as_deref(), Some("env-secret"));
        assert_eq!(
            cfg.endpoint_override_notice,
            Some("endpoint override applies to provider default")
        );
    }

    #[test]
    fn endpoint_override_does_not_rewrite_named_provider() {
        let mut cli = settings_cli();
        cli.api = Some("messages".to_string());
        cli.base_url = Some("https://override.example/v1".to_string());
        let env = EnvSnapshot {
            api_key: Some("env-secret".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &cli,
            &env,
            Some(
                r#"
provider = "openai"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
input = ["text"]
"#,
            ),
        )
        .unwrap();
        let named = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "openai")
            .unwrap();
        assert_eq!(named.base_url, "https://named.example/v1");
        assert_eq!(named.api, ApiBackend::ChatCompletions);
        assert_eq!(named.api_key.as_deref(), Some("named-key"));
        let implicit = cfg
            .catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert_eq!(implicit.base_url, "https://override.example/v1");
        assert_eq!(implicit.api, ApiBackend::Messages);
        assert_eq!(cfg.route_name, "openai");
        assert_eq!(cfg.base_url, "https://named.example/v1");
        assert_eq!(cfg.api, ApiBackend::ChatCompletions);
        assert_eq!(cfg.api_key.as_deref(), Some("named-key"));
        assert_eq!(cfg.model, "gpt-5");
        assert!(!cfg.accepts_images);
        assert_eq!(
            cfg.endpoint_override_notice,
            Some("endpoint override applies to provider default")
        );
    }

    #[test]
    fn process_catalog_reload_keeps_endpoint_override_on_every_default_model() {
        let mut cli = settings_cli();
        cli.base_url = Some("https://override.example/v1".to_string());
        let env = EnvSnapshot {
            api_key: Some("env-secret".into()),
            ..Default::default()
        };
        let text = r#"
base_url = "https://file.example/v1"
api_key = "file-key"

[[models]]
id = "gpt-5"

[[models]]
id = "gpt-5-mini"

[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#;
        let catalog = load_process_catalog(Some(text), &cli, &env).unwrap();
        let implicit = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "default")
            .unwrap();
        assert_eq!(implicit.base_url, "https://override.example/v1");
        assert_eq!(implicit.api_key.as_deref(), Some("file-key"));
        let ids: Vec<_> = implicit
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["gpt-5", "gpt-5-mini"]);
        let named = catalog
            .providers
            .iter()
            .find(|provider| provider.route_name == "openai")
            .unwrap();
        assert_eq!(named.base_url, "https://named.example/v1");
        assert_eq!(named.api_key.as_deref(), Some("named-key"));
    }

    #[test]
    fn resolve_model_token_winning_override_ignores_invalid_file_endpoint() {
        let env = EnvSnapshot {
            api_key: Some("env-key".into()),
            base_url: Some("https://env.example/v1".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &settings_cli(),
            &env,
            Some("base_url = \"ftp://x\"\napi_key = \"file-key\"\n"),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://env.example/v1");
        assert_eq!(cfg.route_name, "default");
        assert!(cfg
            .catalog
            .warnings
            .iter()
            .any(|warning| warning.contains("ftp://x")));

        let mut cli = settings_cli();
        cli.api = Some("messages".to_string());
        let cfg = load_config(
            &cli,
            &EnvSnapshot {
                api_key: Some("env-key".into()),
                ..Default::default()
            },
            Some("api = \"nope\"\napi_key = \"file-key\"\n"),
        )
        .unwrap();
        assert_eq!(cfg.api, ApiBackend::Messages);
        assert_eq!(cfg.auth, AuthScheme::XApiKey);
        assert!(cfg
            .catalog
            .warnings
            .iter()
            .any(|warning| warning.contains("unknown api: nope")));
    }

    #[test]
    fn resolve_model_token_empty_catalog_keeps_named_failure() {
        let err = super::empty_catalog_error(&[
            "missing api key for provider a".to_string(),
            "invalid base_url: ftp://x".to_string(),
        ]);
        assert_eq!(err, ConfigError::BadBaseUrl("ftp://x".to_string()));

        let err = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "k"
headers = { "bad name" = "v" }

[[providers.models]]
id = "m"
"#,
            ),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::BadHeader(_)), "{err:?}");
    }

    #[test]
    fn load_process_catalog_emits_legacy_header_warnings_once() {
        let text = r#"
extra_headers = { "x-top" = "1" }
env_http_headers = { "x-top-env" = "MISSING_TOP" }

[[providers]]
id = "relay"
base_url = "https://relay.example/v1"
api_key = "k"
extra_headers = { "x-relay" = "1" }

[[providers.models]]
id = "m"
"#;
        let catalog =
            load_process_catalog(Some(text), &settings_cli(), &EnvSnapshot::default()).unwrap();
        for expected in [
            "provider default: extra_headers is no longer supported; use headers",
            "provider default: env_http_headers is no longer supported; use headers with an environment variable name as the value",
            "provider relay: extra_headers is no longer supported; use headers",
        ] {
            assert_eq!(
                catalog
                    .warnings
                    .iter()
                    .filter(|warning| warning.as_str() == expected)
                    .count(),
                1,
                "expected single warning '{expected}': {:?}",
                catalog.warnings
            );
        }
    }
}
