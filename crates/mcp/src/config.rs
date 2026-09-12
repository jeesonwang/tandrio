use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const DEFAULT_STARTUP_TIMEOUT_SEC: u64 = 10;
pub const DEFAULT_TOOL_TIMEOUT_SEC: u64 = 60;
pub const MIN_TIMEOUT_SEC: u64 = 1;
pub const MAX_TIMEOUT_SEC: u64 = 3600;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("mcp config error: {0}")]
    Config(String),
    #[error("mcp transport error: {0}")]
    Transport(String),
    #[error("mcp timeout")]
    Timeout,
    #[error("mcp cancelled")]
    Cancelled,
    #[error("mcp authentication required: {0}")]
    AuthRequired(String),
    #[error("mcp catalog limit: {0}")]
    CatalogLimit(String),
    #[error("mcp invalid catalog: {0}")]
    InvalidCatalog(String),
}

fn default_true() -> bool {
    true
}

fn default_startup() -> u64 {
    DEFAULT_STARTUP_TIMEOUT_SEC
}

fn default_tool() -> u64 {
    DEFAULT_TOOL_TIMEOUT_SEC
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct McpServerConfig {
    #[serde(default, skip)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub env_vars: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub bearer_token_env_var: Option<String>,
    #[serde(default = "default_startup")]
    pub startup_timeout_sec: u64,
    #[serde(default = "default_tool")]
    pub tool_timeout_sec: u64,
}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("env_vars", &self.env_vars)
            .field("has_url", &self.url.is_some())
            .field("header_keys", &self.headers.keys().collect::<Vec<_>>())
            .field(
                "has_bearer_token_env_var",
                &self.bearer_token_env_var.is_some(),
            )
            .field("startup_timeout_sec", &self.startup_timeout_sec)
            .field("tool_timeout_sec", &self.tool_timeout_sec)
            .finish()
    }
}

impl McpServerConfig {
    pub fn stdio(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            command: Some(command.into()),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            env_vars: Vec::new(),
            url: None,
            headers: BTreeMap::new(),
            bearer_token_env_var: None,
            startup_timeout_sec: DEFAULT_STARTUP_TIMEOUT_SEC,
            tool_timeout_sec: DEFAULT_TOOL_TIMEOUT_SEC,
        }
    }

    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            command: None,
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            env_vars: Vec::new(),
            url: Some(url.into()),
            headers: BTreeMap::new(),
            bearer_token_env_var: None,
            startup_timeout_sec: DEFAULT_STARTUP_TIMEOUT_SEC,
            tool_timeout_sec: DEFAULT_TOOL_TIMEOUT_SEC,
        }
    }

    pub fn transport_kind(&self) -> &'static str {
        if self.url.is_some() {
            "http"
        } else {
            "stdio"
        }
    }

    pub fn validate(&self) -> Result<(), McpError> {
        if self.name.is_empty()
            || self.name.contains("__")
            || !crate::names::is_name_segment(&self.name)
        {
            return Err(McpError::Config(format!(
                "invalid MCP server name '{}'",
                self.name
            )));
        }
        let has_command = self
            .command
            .as_ref()
            .is_some_and(|command| !command.trim().is_empty());
        let has_url = self.url.as_ref().is_some_and(|url| !url.trim().is_empty());
        match (has_command, has_url) {
            (true, false) | (false, true) => {}
            (false, false) => {
                return Err(McpError::Config(format!(
                    "server '{}' must set command or url",
                    self.name
                )));
            }
            (true, true) => {
                return Err(McpError::Config(format!(
                    "server '{}' must not set both command and url",
                    self.name
                )));
            }
        }
        for timeout in [self.startup_timeout_sec, self.tool_timeout_sec] {
            if !(MIN_TIMEOUT_SEC..=MAX_TIMEOUT_SEC).contains(&timeout) {
                return Err(McpError::Config(format!(
                    "server '{}' timeout must be {MIN_TIMEOUT_SEC}..={MAX_TIMEOUT_SEC}",
                    self.name
                )));
            }
        }
        if !self.enabled {
            return Err(McpError::Config(format!(
                "server '{}' is disabled",
                self.name
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct ResolvedSecrets {
    pub env_vars_resolved: BTreeMap<String, String>,
    pub bearer_value: Option<String>,
}

impl fmt::Debug for ResolvedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedSecrets")
            .field(
                "env_var_keys",
                &self.env_vars_resolved.keys().collect::<Vec<_>>(),
            )
            .field("has_bearer", &self.bearer_value.is_some())
            .finish()
    }
}

pub fn config_fingerprint(config: &McpServerConfig, resolved: &ResolvedSecrets) -> String {
    let mut map = serde_json::Map::new();
    map.insert(
        "transport".into(),
        serde_json::json!(config.transport_kind()),
    );
    map.insert("command".into(), serde_json::json!(config.command));
    map.insert("args".into(), serde_json::json!(config.args));
    map.insert(
        "cwd".into(),
        serde_json::json!(config
            .cwd
            .as_ref()
            .map(|cwd| cwd.to_string_lossy().into_owned())),
    );
    map.insert("env".into(), serde_json::json!(config.env));
    map.insert(
        "env_vars_resolved".into(),
        serde_json::json!(resolved.env_vars_resolved),
    );
    map.insert("url".into(), serde_json::json!(config.url));
    map.insert("headers".into(), serde_json::json!(config.headers));
    map.insert(
        "bearer_value".into(),
        serde_json::json!(resolved.bearer_value),
    );
    map.insert(
        "startup_timeout_sec".into(),
        serde_json::json!(config.startup_timeout_sec),
    );
    map.insert(
        "tool_timeout_sec".into(),
        serde_json::json!(config.tool_timeout_sec),
    );
    map.insert("enabled".into(), serde_json::json!(config.enabled));

    let encoded = serde_json::Value::Object(map).to_string();
    let digest = Sha256::digest(encoded.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub struct ResolvedHttpConfig {
    name: String,
    url: String,
    headers: BTreeMap<String, String>,
    bearer_value: Option<String>,
    startup_timeout_sec: u64,
    tool_timeout_sec: u64,
}

impl fmt::Debug for ResolvedHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedHttpConfig")
            .field("transport", &"http")
            .field("name", &self.name)
            .field(
                "credentials_configured",
                &(self.bearer_value.is_some() || !self.headers.is_empty()),
            )
            .finish()
    }
}

impl ResolvedHttpConfig {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub(crate) fn bearer_value(&self) -> Option<&str> {
        self.bearer_value.as_deref()
    }

    pub(crate) fn startup_timeout_sec(&self) -> u64 {
        self.startup_timeout_sec
    }

    pub(crate) fn tool_timeout_sec(&self) -> u64 {
        self.tool_timeout_sec
    }
}

pub fn resolve_http_config(
    config: &McpServerConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedHttpConfig, McpError> {
    let raw_url = config
        .url
        .as_ref()
        .map(|url| url.trim())
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            McpError::Config(format!(
                "server '{}' is missing a streamable HTTP url",
                config.name
            ))
        })?;
    let url = validate_http_url(&config.name, raw_url)?;
    for (name, value) in &config.headers {
        http::HeaderName::try_from(name.as_str()).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has invalid HTTP header name '{name}'",
                config.name
            ))
        })?;
        http::HeaderValue::try_from(value.as_str()).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has invalid HTTP header value for '{name}'",
                config.name
            ))
        })?;
    }
    let bearer_value = match &config.bearer_token_env_var {
        Some(key) if !key.is_empty() => Some(lookup(key).ok_or_else(|| {
            McpError::Config(format!(
                "server '{}' missing bearer env var '{key}'",
                config.name
            ))
        })?),
        _ => None,
    };
    Ok(ResolvedHttpConfig {
        name: config.name.clone(),
        url,
        headers: config.headers.clone(),
        bearer_value,
        startup_timeout_sec: config.startup_timeout_sec,
        tool_timeout_sec: config.tool_timeout_sec,
    })
}

fn validate_http_url(server: &str, raw: &str) -> Result<String, McpError> {
    let parsed = url::Url::parse(raw)
        .map_err(|_| McpError::Config(format!("server '{server}' has invalid HTTP url")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(McpError::Config(format!(
            "server '{server}' HTTP url must not contain userinfo"
        )));
    }
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback_url(&parsed) => {}
        "http" => {
            return Err(McpError::Config(format!(
                "server '{server}' HTTP url must use https except for loopback"
            )));
        }
        _ => {
            return Err(McpError::Config(format!(
                "server '{server}' HTTP url must use http or https"
            )));
        }
    }
    if parsed.host().is_none() {
        return Err(McpError::Config(format!(
            "server '{server}' HTTP url is missing a host"
        )));
    }
    Ok(parsed.to_string())
}

fn is_loopback_url(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("localhost.")
        }
        None => false,
    }
}

pub fn resolve_env_vars(config: &McpServerConfig) -> Result<ResolvedSecrets, McpError> {
    let mut env_vars_resolved = BTreeMap::new();
    for key in &config.env_vars {
        match std::env::var(key) {
            Ok(value) => {
                env_vars_resolved.insert(key.clone(), value);
            }
            Err(_) => {
                return Err(McpError::Config(format!(
                    "server '{}' missing env var '{key}'",
                    config.name
                )));
            }
        }
    }
    let bearer_value = match &config.bearer_token_env_var {
        Some(key) => match std::env::var(key) {
            Ok(value) => Some(value),
            Err(_) => {
                return Err(McpError::Config(format!(
                    "server '{}' missing bearer env var '{key}'",
                    config.name
                )));
            }
        },
        None => None,
    };
    Ok(ResolvedSecrets {
        env_vars_resolved,
        bearer_value,
    })
}
