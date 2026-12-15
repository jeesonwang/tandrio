use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mcp::{
    resolve_http_config, McpServerConfig, DEFAULT_STARTUP_TIMEOUT_SEC, DEFAULT_TOOL_TIMEOUT_SEC,
    MAX_TIMEOUT_SEC, MIN_TIMEOUT_SEC,
};
use serde::{de::IntoDeserializer, Deserialize};
use shell::ReloadConfigError;
use toml_edit::{Item, Table};

use super::ConfigDiagnostic;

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

pub(super) fn parse_mcp_servers(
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

/// Decode the selected server with the same table body used by cold recovery.
pub(super) fn recovery_value(item: &Item) -> Result<toml::Value, ReloadConfigError> {
    let item = if let Item::Table(table) = item {
        // The old table display included dotted keys and omitted separately
        // declared subtables. Rebuild that body directly from its AST paths.
        let mut body = Item::Table(Table::new());
        for (path, value) in table.get_values() {
            let mut entry = &mut body;
            for key in path {
                entry = &mut entry[key.get()];
            }
            *entry = Item::Value(value.clone());
        }
        body
    } else {
        item.clone()
    };
    let value = item
        .into_value()
        .map_err(|_| ReloadConfigError::ConfigChanged)?;
    toml::Value::deserialize(value.into_deserializer())
        .map_err(|_| ReloadConfigError::ConfigChanged)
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

pub(crate) fn valid_mcp_server_name(name: &str) -> bool {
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
