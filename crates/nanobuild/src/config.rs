use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mcp::{
    resolve_http_config, McpServerConfig, DEFAULT_STARTUP_TIMEOUT_SEC, DEFAULT_TOOL_TIMEOUT_SEC,
    MAX_TIMEOUT_SEC, MIN_TIMEOUT_SEC,
};
use protocol::{default_auth_scheme, ApiBackend, AuthScheme};
use sampler::{
    validate_header, validate_http_url, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
    DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS,
};
use serde::Deserialize;
use skills::SkillsConfig;
use tools::{
    canonicalize_nearest_existing, default_sensitive_rules, BashEnforcement, PermissionPolicy,
    PermissionRule, SessionPolicy,
};

use crate::cli::Cli;

const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_MODEL: &str = "grok-4";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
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
}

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogLoad {
    pub entries: Vec<ModelCatalogEntry>,
    pub warnings: Vec<String>,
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
    auth_scheme: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    #[serde(default)]
    models: Vec<ModelFileEntry>,
    #[serde(default)]
    extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    env_http_headers: BTreeMap<String, String>,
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
}

#[derive(Deserialize)]
struct ModelFileEntry {
    #[serde(default)]
    id: String,
    name: Option<String>,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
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
    home.join(".nanobuild").join("config.toml")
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
    Io(String),
    #[error("config is not valid TOML")]
    InvalidToml,
    #[error("skills.disabled is not an array")]
    DisabledNotArray,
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
    let has_key =
        original.as_deref().is_some_and(|t| t.contains("api_key")) || doc.get("api_key").is_some();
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
    let has_key =
        original.as_deref().is_some_and(|t| t.contains("api_key")) || doc.get("api_key").is_some();
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| ConfigWriteError::Io(err.to_string()))
}

pub fn write_top_level_string(path: &Path, key: &str, value: &str) -> Result<(), ConfigWriteError> {
    write_top_level_item(path, key, toml_edit::value(value))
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
    let has_key =
        original.as_deref().is_some_and(|t| t.contains("api_key")) || doc.get("api_key").is_some();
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

/// Priority: CLI flags > `NANOBUILD_*` env > toml > built-in defaults.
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
    let file = parse_file(file)?;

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
    if auth != AuthScheme::None && api_key.is_none() {
        return Err(ConfigError::MissingApiKey);
    }

    let model = first_nonempty([
        cli.model.as_deref(),
        env.model.as_deref(),
        file.model.as_deref(),
    ])
    .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    let headers = resolve_headers(&file)?;

    let query_params: Vec<(String, String)> = file.query_params.into_iter().collect();

    let models_url = file.models_url.and_then(|url| nonempty(Some(&url)));
    if let Some(models_url) = &models_url {
        if validate_http_url(models_url).is_err() {
            return Err(ConfigError::BadModelsUrl(models_url.clone()));
        }
    }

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

    let (mcp_servers, mcp_diagnostics) = parse_mcp_servers(file.mcp_servers, config_dir);

    Ok(AppConfig {
        api,
        auth,
        base_url,
        api_key,
        model,
        headers,
        query_params,
        context_window,
        context_window_overridden: context_window_override.is_some(),
        max_completion_tokens,
        max_completion_tokens_overridden: max_completion_tokens_override.is_some(),
        auto_compact_threshold_percent,
        model_discovery: file.model_discovery.unwrap_or(true),
        models_url,
        models_inherit_request_config: file.models_inherit_request_config.unwrap_or(false),
        include_stream_options: file.include_stream_options.unwrap_or(true),
        permission_rules: file.permission.rules,
        disable_default_deny: file.permission.disable_default_deny,
        writable_roots: file.workspace.writable_roots,
        enforce_workspace_boundary: file.workspace.enforce_boundary,
        bash_requires_sandbox: file.workspace.bash_requires_sandbox,
        mcp_servers,
        mcp_diagnostics,
        skills: file.skills,
        follow_up_behavior: parse_follow_up_behavior(file.follow_up_behavior.as_ref()),
        theme: parse_theme(file.theme.as_ref()),
        run_edit_cards: parse_run_edit_cards(file.run_edit_cards.as_ref()),
    })
}

/// Assemble a session policy from loaded config. Empty config keeps default
/// sensitive deny + write boundary ON and bash Unrestricted.
pub fn session_policy_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
) -> Result<SessionPolicy, ConfigError> {
    let mut rules = Vec::new();
    if !cfg.disable_default_deny {
        rules.extend(default_sensitive_rules());
    }
    rules.extend(cfg.permission_rules.clone());
    let policy = PermissionPolicy::compile(&rules)
        .map_err(|e| ConfigError::BadPermissionRule(e.to_string()))?;
    let writable_roots = resolve_writable_roots(cwd, &cfg.writable_roots)?;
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

fn resolve_writable_roots(cwd: &Path, roots: &[PathBuf]) -> Result<Vec<PathBuf>, ConfigError> {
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

/// Merge `extra_headers` with `env_http_headers` (header name -> env var
/// name), validating every name and value. Nothing is silently dropped.
fn resolve_headers(file: &FileConfig) -> Result<Vec<(String, String)>, ConfigError> {
    let mut headers = Vec::new();
    for (name, value) in &file.extra_headers {
        validate_header(name, value).map_err(ConfigError::BadHeader)?;
        upsert_header(&mut headers, name.clone(), value.clone());
    }
    for (name, env_var) in &file.env_http_headers {
        let value = std::env::var(env_var)
            .ok()
            .and_then(|value| nonempty(Some(&value)))
            .ok_or_else(|| ConfigError::MissingEnvVar {
                header: name.clone(),
                var: env_var.clone(),
            })?;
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
            eprintln!("Set NANOBUILD_API_KEY, or add api_key to ~/.nanobuild/config.toml.");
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

fn parse_one_mcp_server(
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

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
        std::fs::write(&path, "model = \"grok-4\"\n").unwrap();
        write_follow_up_behavior(&path, FollowUpBehavior::Steer).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"grok-4\""));
        assert!(text.contains("follow_up_behavior = \"steer\""));
        write_follow_up_behavior(&path, FollowUpBehavior::Queue).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("follow_up_behavior = \"queue\""));
    }

    #[test]
    fn follow_up_behavior_non_string_toml_falls_back_to_queue() {
        let cli = crate::cli::Cli::try_parse_from(["nanobuild"]).unwrap();
        let env = EnvSnapshot {
            api_key: Some("test-key".into()),
            ..Default::default()
        };
        let cfg = load_config(
            &cli,
            &env,
            Some("model = \"grok-4\"\nfollow_up_behavior = true\n"),
        )
        .expect("boolean follow_up_behavior must not fail config load");
        assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Queue);
        let cfg = load_config(
            &cli,
            &env,
            Some("model = \"grok-4\"\nfollow_up_behavior = 1\n"),
        )
        .expect("integer follow_up_behavior must not fail config load");
        assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Queue);
        let cfg = load_config(
            &cli,
            &env,
            Some("model = \"grok-4\"\nfollow_up_behavior = \"steer\"\n"),
        )
        .unwrap();
        assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Steer);
    }

    fn settings_cli() -> crate::cli::Cli {
        crate::cli::Cli::try_parse_from(["nanobuild"]).unwrap()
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
    }

    #[test]
    fn settings_write_theme_preserves_other_keys() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"grok-4\"\napi_key = \"secret\"\n").unwrap();
        write_top_level_string(&path, "theme", "terminal").unwrap();
        write_top_level_string(&path, "run_edit_cards", "collapsed").unwrap();
        write_top_level_u8(&path, "auto_compact_threshold_percent", 90).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"grok-4\""));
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
        assert_eq!(read_startup_model(&missing).unwrap(), "grok-4");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "api_key = \"x\"\n").unwrap();
        assert_eq!(read_startup_model(&path).unwrap(), "grok-4");
        std::fs::write(&path, "model = \"grok-3\"\n").unwrap();
        assert_eq!(read_startup_model(&path).unwrap(), "grok-3");
        std::fs::write(&path, "model = [\n").unwrap();
        assert_eq!(
            read_startup_model(&path),
            Err(ConfigWriteError::InvalidToml)
        );
    }
}
