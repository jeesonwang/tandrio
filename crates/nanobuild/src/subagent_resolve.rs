use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use mcp::{McpServerConfig, DEFAULT_STARTUP_TIMEOUT_SEC, DEFAULT_TOOL_TIMEOUT_SEC};
use protocol::AuthScheme;
use sampler::EndpointUpdate;
use shell::{
    definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedChildConfig, ProviderOrigin, ReloadConfigError, RouteSnapshot,
    SubagentOrigins,
};
use toml_edit::{DocumentMut, Item, Table};

use crate::cli::Cli;
use crate::config::{load_config_with_dir, AppConfig, ConfigError, EnvSnapshot};

pub fn load_config_from_path(
    cli: &Cli,
    env: &EnvSnapshot,
    path: &Path,
) -> Result<AppConfig, ConfigError> {
    let text =
        std::fs::read_to_string(path).map_err(|err| ConfigError::StartupFailed(err.to_string()))?;
    let mut cfg = load_config_with_dir(cli, env, Some(&text), path.parent())?;
    cfg.subagent_origins = file_origins(&text, path, &cfg);
    Ok(cfg)
}

impl AppConfig {
    pub fn subagent_origins(&self) -> &SubagentOrigins {
        &self.subagent_origins
    }

    pub fn child_config_resolver(&self) -> Arc<dyn ChildConfigResolver> {
        Arc::new(SourceChildConfigResolver)
    }
}

struct SourceChildConfigResolver;

#[async_trait]
impl ChildConfigResolver for SourceChildConfigResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        ensure_reloadable(saved)?;
        let provider_loaded = verify_ref(&saved.provider)?;
        let mut mcp_servers = BTreeMap::new();
        for (name, mcp_ref) in &saved.mcp {
            let loaded = verify_ref(mcp_ref)?;
            let item = mcp_item(&loaded.doc, name).ok_or(ReloadConfigError::ConfigChanged)?;
            mcp_servers.insert(name.clone(), mcp_from_item(name, item)?);
        }
        for credential in &saved.credential_refs {
            match credential {
                CredentialRef::Unavailable => return Err(ReloadConfigError::CredentialMissing),
                CredentialRef::Env { name } => {
                    if env_missing(name) {
                        return Err(ReloadConfigError::CredentialMissing);
                    }
                }
                CredentialRef::ConfigEntry {
                    source,
                    selector,
                    revision,
                } => {
                    verify_ref(&ConfigRef {
                        source: source.clone(),
                        selector: selector.clone(),
                        revision: revision.clone(),
                    })?;
                }
            }
        }
        let provider_id = selector_id(&saved.provider.selector, "provider")?;
        let table = provider_table(&provider_loaded.doc, &provider_id)
            .ok_or(ReloadConfigError::ConfigChanged)?;
        let api_key = expanded_api_key(table)?;
        if saved.route.auth_scheme != AuthScheme::None && api_key.is_none() {
            return Err(ReloadConfigError::CredentialMissing);
        }
        let base_url = table
            .get("base_url")
            .and_then(nonempty_item_str)
            .unwrap_or_else(|| saved.route.base_url.clone());
        let headers = string_map_item(table.get("extra_headers"));
        let query_params = string_map_item(table.get("query_params"));
        let definition = saved
            .definition
            .to_definition()
            .map_err(|_| ReloadConfigError::ConfigChanged)?;
        let policy = saved
            .policy
            .to_policy()
            .map_err(|_| ReloadConfigError::ConfigChanged)?;
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            definition,
            route: route_from_parts(&saved.route, base_url, api_key, headers, query_params),
            thinking_level: saved.route.thinking_level,
            policy,
            mcp_servers,
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            reload_spec: saved.clone(),
        })
    }
}

struct LoadedFile {
    text: String,
    doc: DocumentMut,
}

fn file_origins(text: &str, path: &Path, cfg: &AppConfig) -> SubagentOrigins {
    let Ok(doc) = text.parse::<DocumentMut>() else {
        return cfg.subagent_origins.clone();
    };
    let loaded = LoadedFile {
        text: text.to_string(),
        doc,
    };
    let mut providers = BTreeMap::new();
    for provider in &cfg.catalog.providers {
        let Some(definition) = provider_definition_text(&loaded, &provider.route_name) else {
            providers.insert(
                provider.route_name.clone(),
                ephemeral_provider(&provider.route_name),
            );
            continue;
        };
        let revision = definition_fingerprint(&definition);
        let source = ConfigSourceRef::File {
            path: path.to_path_buf(),
        };
        let selector = format!("provider:{}", provider.route_name);
        let credential_refs = match provider_table(&loaded.doc, &provider.route_name) {
            Some(table) => {
                provider_credentials(table, source.clone(), selector.clone(), revision.clone())
            }
            None => vec![CredentialRef::Unavailable],
        };
        providers.insert(
            provider.route_name.clone(),
            ProviderOrigin {
                config_ref: ConfigRef {
                    source,
                    selector,
                    revision,
                },
                credential_refs,
            },
        );
    }
    let mut mcp = BTreeMap::new();
    for name in cfg.mcp_servers.keys() {
        let Some(definition) = mcp_definition_text(&loaded, name) else {
            continue;
        };
        mcp.insert(
            name.clone(),
            ConfigRef {
                source: ConfigSourceRef::File {
                    path: path.to_path_buf(),
                },
                selector: format!("mcp:{name}"),
                revision: definition_fingerprint(&definition),
            },
        );
    }
    SubagentOrigins { providers, mcp }
}

fn ephemeral_provider(route_name: &str) -> ProviderOrigin {
    ProviderOrigin {
        config_ref: ConfigRef {
            source: ConfigSourceRef::Ephemeral,
            selector: format!("provider:{route_name}"),
            revision: definition_fingerprint(""),
        },
        credential_refs: vec![CredentialRef::Unavailable],
    }
}

fn provider_credentials(
    table: &Table,
    source: ConfigSourceRef,
    selector: String,
    revision: String,
) -> Vec<CredentialRef> {
    if table.get("api_key").and_then(nonempty_item_str).is_some() {
        return vec![CredentialRef::ConfigEntry {
            source,
            selector,
            revision,
        }];
    }
    if let Some(name) = table.get("api_key_env").and_then(nonempty_item_str) {
        return vec![CredentialRef::Env { name }];
    }
    vec![CredentialRef::Unavailable]
}

fn ensure_reloadable(saved: &PersistedChildConfig) -> Result<(), ReloadConfigError> {
    if source_is_ephemeral(&saved.provider.source) {
        return Err(ReloadConfigError::EphemeralConfig);
    }
    for mcp_ref in saved.mcp.values() {
        if source_is_ephemeral(&mcp_ref.source) {
            return Err(ReloadConfigError::EphemeralConfig);
        }
    }
    for credential in &saved.credential_refs {
        match credential {
            CredentialRef::ConfigEntry { source, .. } if source_is_ephemeral(source) => {
                return Err(ReloadConfigError::EphemeralConfig);
            }
            CredentialRef::Unavailable => return Err(ReloadConfigError::CredentialMissing),
            CredentialRef::ConfigEntry { .. } | CredentialRef::Env { .. } => {}
        }
    }
    Ok(())
}

fn source_is_ephemeral(source: &ConfigSourceRef) -> bool {
    matches!(source, ConfigSourceRef::Ephemeral)
}

fn verify_ref(config_ref: &ConfigRef) -> Result<LoadedFile, ReloadConfigError> {
    let path = match &config_ref.source {
        ConfigSourceRef::File { path } => path,
        ConfigSourceRef::Ephemeral => return Err(ReloadConfigError::EphemeralConfig),
        ConfigSourceRef::Builtin { .. } => return Err(ReloadConfigError::ConfigChanged),
    };
    if !path.exists() {
        return Err(ReloadConfigError::SourceMissing);
    }
    let text = std::fs::read_to_string(path).map_err(|_| ReloadConfigError::SourceMissing)?;
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ReloadConfigError::ConfigChanged)?;
    let loaded = LoadedFile { text, doc };
    let definition = definition_text(&loaded, &config_ref.selector)?;
    if definition_fingerprint(&definition) != config_ref.revision {
        return Err(ReloadConfigError::ConfigChanged);
    }
    Ok(loaded)
}

fn definition_text(loaded: &LoadedFile, selector: &str) -> Result<String, ReloadConfigError> {
    let (kind, id) = selector
        .split_once(':')
        .ok_or(ReloadConfigError::ConfigChanged)?;
    let text = match kind {
        "provider" => provider_definition_text(loaded, id),
        "mcp" => mcp_definition_text(loaded, id),
        _ => None,
    };
    text.ok_or(ReloadConfigError::ConfigChanged)
}

fn provider_definition_text(loaded: &LoadedFile, id: &str) -> Option<String> {
    let table = provider_table(&loaded.doc, id)?;
    Some(table_text(&loaded.text, table))
}

fn mcp_definition_text(loaded: &LoadedFile, name: &str) -> Option<String> {
    let item = mcp_item(&loaded.doc, name)?;
    Some(item_text(&loaded.text, item))
}

fn provider_table<'a>(doc: &'a DocumentMut, id: &str) -> Option<&'a Table> {
    let array = doc.get("providers")?.as_array_of_tables()?;
    for table in array.iter() {
        let found = table.get("id").and_then(|item| item.as_str()).unwrap_or("");
        if found == id {
            return Some(table);
        }
    }
    None
}

fn mcp_item<'a>(doc: &'a DocumentMut, name: &str) -> Option<&'a Item> {
    doc.get("mcp_servers")?.as_table()?.get(name)
}

fn table_text(full: &str, table: &Table) -> String {
    if let Some(span) = table.span() {
        if let Some(text) = full.get(span.start..span.end) {
            if !text.is_empty() {
                return text.to_string();
            }
        }
    }
    table.to_string()
}

fn item_text(full: &str, item: &Item) -> String {
    if let Some(span) = item.span() {
        if let Some(text) = full.get(span.start..span.end) {
            if !text.is_empty() {
                return text.to_string();
            }
        }
    }
    item.to_string()
}

fn selector_id(selector: &str, kind: &str) -> Result<String, ReloadConfigError> {
    let (found, id) = selector
        .split_once(':')
        .ok_or(ReloadConfigError::ConfigChanged)?;
    if found != kind || id.is_empty() {
        return Err(ReloadConfigError::ConfigChanged);
    }
    Ok(id.to_string())
}

fn expanded_api_key(table: &Table) -> Result<Option<String>, ReloadConfigError> {
    if let Some(inline) = table.get("api_key").and_then(nonempty_item_str) {
        return Ok(Some(inline));
    }
    if let Some(name) = table.get("api_key_env").and_then(nonempty_item_str) {
        if env_missing(&name) {
            return Err(ReloadConfigError::CredentialMissing);
        }
        let value = std::env::var(&name).unwrap_or_default();
        return Ok(Some(value));
    }
    Ok(None)
}

fn env_missing(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => value.trim().is_empty(),
        Err(_) => true,
    }
}

fn nonempty_item_str(item: &Item) -> Option<String> {
    item.as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn string_map_item(item: Option<&Item>) -> Vec<(String, String)> {
    let Some(item) = item else {
        return Vec::new();
    };
    let mut pairs = BTreeMap::new();
    if let Some(table) = item.as_inline_table() {
        for (key, value) in table.iter() {
            if let Some(text) = value.as_str() {
                pairs.insert(key.to_string(), text.to_string());
            }
        }
    } else if let Some(table) = item.as_table() {
        for (key, value) in table.iter() {
            if let Some(text) = value.as_str() {
                pairs.insert(key.to_string(), text.to_string());
            }
        }
    }
    pairs.into_iter().collect()
}

fn field<'a>(item: &'a Item, key: &str) -> Option<&'a Item> {
    item.as_table().and_then(|table| table.get(key))
}

fn optional_string(item: &Item, key: &str) -> Option<String> {
    field(item, key).and_then(nonempty_item_str)
}

fn string_list(item: Option<&Item>) -> Vec<String> {
    let Some(item) = item else {
        return Vec::new();
    };
    item.as_array()
        .map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn mcp_from_item(name: &str, item: &Item) -> Result<McpServerConfig, ReloadConfigError> {
    let startup_timeout_sec = field(item, "startup_timeout_sec")
        .and_then(|value| value.as_integer())
        .map(|value| value as u64)
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SEC);
    let tool_timeout_sec = field(item, "tool_timeout_sec")
        .and_then(|value| value.as_integer())
        .map(|value| value as u64)
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_SEC);
    Ok(McpServerConfig {
        name: name.to_string(),
        enabled: field(item, "enabled")
            .and_then(|value| value.as_bool())
            .unwrap_or(true),
        command: optional_string(item, "command"),
        args: string_list(field(item, "args")),
        cwd: optional_string(item, "cwd").map(PathBuf::from),
        env: string_map_item(field(item, "env")).into_iter().collect(),
        env_vars: string_list(field(item, "env_vars")),
        url: optional_string(item, "url"),
        headers: string_map_item(field(item, "headers"))
            .into_iter()
            .collect(),
        bearer_token_env_var: optional_string(item, "bearer_token_env_var"),
        startup_timeout_sec,
        tool_timeout_sec,
    })
}

fn route_from_parts(
    route: &shell::PersistedRouteSettings,
    base_url: String,
    api_key: Option<String>,
    headers: Vec<(String, String)>,
    query_params: Vec<(String, String)>,
) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route.provider_id.clone(),
        model_id: route.model_id.clone(),
        endpoint: EndpointUpdate {
            base_url,
            api_key,
            api_backend: route.api_backend,
            auth_scheme: route.auth_scheme,
            headers,
            query_params,
            model: route.model_id.clone(),
            context_window: route.context_window,
            max_completion_tokens: route.max_completion_tokens,
            context_window_overridden: route.context_window_overridden,
            max_completion_tokens_overridden: route.max_completion_tokens_overridden,
            model_discovery: route.model_discovery,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: route.include_stream_options,
            accepts_images: route.accepts_images,
        },
        reasoning: route.reasoning,
        startup_thinking: route.thinking_level,
        thinking_map: route.thinking_map.clone(),
    }
}
