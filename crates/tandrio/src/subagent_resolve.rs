use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use protocol::AuthScheme;
use sampler::EndpointUpdate;
use shell::{
    definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedChildConfig, PersistedSessionPolicy, ProviderOrigin, ReloadConfigError,
    RouteSnapshot, SubagentOrigins, AGENT_RECORD_VERSION,
};
use toml_edit::{ImDocument, InlineTable, Item, Table, Value};
use tools::SessionPolicy;

use crate::cli::Cli;
use crate::config::{
    config_path, headers_from_map, load_acp_document, load_app_document, merge_headers, AcpConfig,
    AppConfig, CatalogFile, ConfigDocument, ConfigError, CredentialPolicy, EnvSnapshot,
    ProviderCatalog,
};

/// Load config the way `run` does. A file that was actually read keeps its path
/// on provider and MCP origins. A missing file or a path-less load stays ephemeral.
pub fn load_startup_config(
    cli: &Cli,
    env: &EnvSnapshot,
    home: Option<&Path>,
) -> Result<AppConfig, ConfigError> {
    let Some(home) = home else {
        let doc = ConfigDocument::parse(None)?;
        return load_with_source(cli, env, &doc, None, None);
    };
    let path = config_path(home);
    let (doc, source_path) = read_startup_document(&path, |path| std::fs::read_to_string(path))?;
    load_with_source(cli, env, &doc, path.parent(), source_path)
}

/// Load application and ACP settings from a single read of the startup file.
pub(crate) fn load_startup_config_with_acp(
    cli: &Cli,
    env: &EnvSnapshot,
    state_dir: &Path,
) -> Result<(AppConfig, AcpConfig), ConfigError> {
    load_startup_config_with_acp_using(cli, env, state_dir, |path| std::fs::read_to_string(path))
}

fn load_startup_config_with_acp_using(
    cli: &Cli,
    env: &EnvSnapshot,
    state_dir: &Path,
    read: impl FnMut(&Path) -> std::io::Result<String>,
) -> Result<(AppConfig, AcpConfig), ConfigError> {
    let path = config_path(state_dir);
    let config_dir = path.parent();
    let (doc, source_path) = read_startup_document(&path, read)?;
    let app = load_with_source(cli, env, &doc, config_dir, source_path)?;
    let acp = load_acp_document(&doc, state_dir, config_dir)?;
    Ok((app, acp))
}

fn read_startup_document(
    path: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<String>,
) -> Result<(ConfigDocument, Option<&Path>), ConfigError> {
    match read(path) {
        Ok(text) => Ok((ConfigDocument::parse(Some(&text))?, Some(path))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok((ConfigDocument::parse(None)?, None))
        }
        Err(_) => Err(ConfigError::StartupFailed(
            "configuration file is unavailable".into(),
        )),
    }
}

pub fn load_config_from_path(
    cli: &Cli,
    env: &EnvSnapshot,
    path: &Path,
) -> Result<AppConfig, ConfigError> {
    let text =
        std::fs::read_to_string(path).map_err(|err| ConfigError::StartupFailed(err.to_string()))?;
    let doc = ConfigDocument::parse(Some(&text))?;
    load_with_source(cli, env, &doc, path.parent(), Some(path))
}

fn load_with_source(
    cli: &Cli,
    env: &EnvSnapshot,
    doc: &ConfigDocument,
    config_dir: Option<&Path>,
    source_path: Option<&Path>,
) -> Result<AppConfig, ConfigError> {
    let policy = if cli.acp {
        CredentialPolicy::AllowMissingCredentials
    } else {
        CredentialPolicy::RequireCredentials
    };
    let mut cfg = load_app_document(cli, env, doc, config_dir, policy)?;
    if let Some(path) = source_path {
        cfg.subagent_origins = file_origins(doc.source().raw(), path, &cfg, env, cli);
    }
    Ok(cfg)
}

impl AppConfig {
    pub fn subagent_origins(&self) -> &SubagentOrigins {
        &self.subagent_origins
    }

    pub fn child_config_resolver(&self) -> Arc<dyn ChildConfigResolver> {
        let (_, catalog_routes) = crate::route_snapshots(self);
        Arc::new(SourceChildConfigResolver {
            catalog_routes: std::sync::Mutex::new((
                self.catalog.prompt_cache_enabled,
                catalog_routes,
            )),
            catalog_provider_origins: std::sync::Mutex::new(Some(
                self.subagent_origins.providers.clone(),
            )),
        })
    }
}

/// Tighten a child's saved creation-time policy against the live root policy.
pub fn tighten_session_policy(saved: &SessionPolicy, live_root: &SessionPolicy) -> SessionPolicy {
    saved.tighten_with(live_root)
}

/// Resolve a persisted child configuration from its verified sources and
/// apply live root policy tightening without widening creation-time ceilings.
pub async fn resolve_child_config_with_live_policy(
    resolver: &dyn ChildConfigResolver,
    saved: &PersistedChildConfig,
    live_root_policy: &SessionPolicy,
) -> Result<ChildSessionConfig, ReloadConfigError> {
    let mut resolved = resolver.resolve(saved).await?;
    let tightened = tighten_session_policy(&resolved.policy, live_root_policy);
    resolved.policy = tightened.clone();
    resolved.reload_spec.policy = PersistedSessionPolicy::from_policy(&tightened);
    Ok(resolved)
}

struct SourceChildConfigResolver {
    catalog_routes: std::sync::Mutex<(bool, Vec<RouteSnapshot>)>,
    catalog_provider_origins: std::sync::Mutex<Option<BTreeMap<String, ProviderOrigin>>>,
}

#[async_trait]
impl ChildConfigResolver for SourceChildConfigResolver {
    fn sync_catalog_routes(&self, routes: &[RouteSnapshot]) {
        self.catalog_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .1 = routes.to_vec();
    }

    fn sync_catalog_with_prompt_cache(&self, routes: &[RouteSnapshot], global: bool) {
        *self
            .catalog_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = (global, routes.to_vec());
    }

    fn sync_catalog_provider_origins(&self, providers: &BTreeMap<String, ProviderOrigin>) {
        *self
            .catalog_provider_origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(providers.clone());
    }

    fn live_catalog_provider_origins(&self) -> Option<BTreeMap<String, ProviderOrigin>> {
        self.catalog_provider_origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        ensure_reloadable(saved)?;
        let provider_loaded = verify_ref(&saved.provider)?;
        let mut mcp_servers = BTreeMap::new();
        for (name, mcp_ref) in &saved.mcp {
            let loaded = verify_ref(mcp_ref)?;
            let value = mcp_server_value(&loaded.doc, name)
                .map_err(|_| ReloadConfigError::ConfigChanged)?;
            let config_dir = match &mcp_ref.source {
                ConfigSourceRef::File { path } => path.parent(),
                ConfigSourceRef::Ephemeral | ConfigSourceRef::Builtin { .. } => None,
            };
            let server = crate::config::parse_one_mcp_server(name, value, config_dir)
                .map_err(|_| ReloadConfigError::ConfigChanged)?;
            if mcp_credentials_missing(&server) {
                return Err(ReloadConfigError::CredentialMissing);
            }
            mcp_servers.insert(name.clone(), server);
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
        let source = provider_loaded
            .provider_catalog
            .as_ref()
            .ok_or(ReloadConfigError::ConfigChanged)?;
        let view = provider_view(
            &provider_loaded.doc,
            &provider_id,
            source.provider_source_index(&provider_id),
        )
        .ok_or(ReloadConfigError::ConfigChanged)?;
        let api_key = expanded_api_key(view, &saved.credential_refs)?;
        if saved.route.auth_scheme != AuthScheme::None && api_key.is_none() {
            return Err(ReloadConfigError::CredentialMissing);
        }
        let base_url = view_str(view, "base_url").unwrap_or_else(|| saved.route.base_url.clone());
        let headers = resolved_headers(source, view, &provider_id, &saved.route.model_id)?;
        let query_params = view_map(view, "query_params").into_iter().collect();
        let models_url = view_str(view, "models_url");
        let models_inherit_request_config =
            view_bool(view, "models_inherit_request_config").unwrap_or(false);
        let prompt_profile = saved
            .definition
            .to_prompt_profile()
            .map_err(|_| ReloadConfigError::ConfigChanged)?;
        let policy = saved
            .policy
            .to_policy()
            .map_err(|_| ReloadConfigError::ConfigChanged)?;
        let mut route = route_from_parts(
            &saved.route,
            base_url,
            api_key,
            headers,
            query_params,
            models_url,
            models_inherit_request_config,
        );
        let (global, mut routes) = self
            .catalog_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let local = match &saved.route.prompt_cache_overrides {
            Some(local) => local.clone(),
            None => source.local(&provider_id, &route.model_id),
        };
        route.endpoint.prompt_cache = crate::config::resolve_prompt_cache(
            global,
            &local,
            route.endpoint.api_backend,
            &route.endpoint.base_url,
            &route.model_id,
            &mut Vec::new(),
        )
        .map_err(|_| ReloadConfigError::ConfigChanged)?;
        route.endpoint.prompt_cache_overrides = local;
        if let Some(existing) = routes
            .iter_mut()
            .find(|r| r.route_name == route.route_name && r.model_id == route.model_id)
        {
            *existing = route.clone();
        } else {
            routes.push(route.clone());
        }
        let effective_tool_scope = saved.effective_tool_scope.clone();
        let mut reload_spec = saved.clone();
        reload_spec
            .definition
            .sync_from_prompt_profile(&prompt_profile);
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile,
            route,
            routes,
            thinking_level: saved.route.thinking_level,
            policy,
            mcp_servers,
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            role: reload_spec.to_role(),
            effective_tool_scope,
            can_background_bash: saved.can_background_bash,
            initial_items: None,
            fork_surface: None,
            reload_spec,
        })
    }

    fn preflight_runtime(&self, config: &ChildSessionConfig) -> Result<(), ReloadConfigError> {
        if config.mcp_servers.values().any(mcp_credentials_missing) {
            Err(ReloadConfigError::CredentialMissing)
        } else {
            Ok(())
        }
    }
}

fn mcp_credentials_missing(server: &shell::McpServerConfig) -> bool {
    server.enabled
        && (server
            .bearer_token_env_var
            .as_deref()
            .is_some_and(env_missing)
            || (server.url.is_none() && server.env_vars.iter().any(|name| env_missing(name))))
}

struct LoadedFile {
    doc: ImDocument<String>,
    provider_catalog: Option<CatalogFile>,
}

/// Top-level keys that build the implicit `default` provider.
const TOP_LEVEL_DEFINITION_KEYS: &[&str] = &[
    "supports_prompt_cache_key",
    "shared_prompt_cache",
    "supports_prompt_cache_breakpoints",
    "prompt_cache_key",
    "prompt_cache_session_header",
    "prompt_cache_mode",
    "prompt_cache_ttl",
    "prompt_cache_breakpoint",
    "api",
    "base_url",
    "api_key",
    "auth_scheme",
    "headers",
    "extra_headers",
    "query_params",
    "env_http_headers",
    "model_discovery",
    "models_url",
    "models_inherit_request_config",
    "include_stream_options",
    "models",
    "context_window",
    "max_completion_tokens",
    "model",
    "provider",
];

fn file_origins(
    text: &str,
    path: &Path,
    cfg: &AppConfig,
    env: &EnvSnapshot,
    cli: &Cli,
) -> SubagentOrigins {
    let Ok(doc) = text.parse::<ImDocument<String>>() else {
        return cfg.subagent_origins.clone();
    };
    let providers = provider_origins_from_catalog(Some(text), Some(path), &cfg.catalog, env, cli);
    let mut mcp = BTreeMap::new();
    for name in cfg.mcp_servers.keys() {
        let Some(definition) = mcp_definition(text, &doc, name) else {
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

pub(crate) fn provider_origins_from_catalog(
    text: Option<&str>,
    path: Option<&Path>,
    catalog: &ProviderCatalog,
    env: &EnvSnapshot,
    cli: &Cli,
) -> BTreeMap<String, ProviderOrigin> {
    let doc = text.and_then(|text| text.parse::<ImDocument<String>>().ok());
    let source_catalog = text.and_then(|text| crate::config::cache_source(Some(text)).ok());
    let mut providers = BTreeMap::new();
    for provider in &catalog.providers {
        let (Some(text), Some(path), Some(doc), Some(source_catalog)) =
            (text, path, doc.as_ref(), source_catalog.as_ref())
        else {
            providers.insert(
                provider.route_name.clone(),
                ephemeral_provider(&provider.route_name, provider.auth),
            );
            continue;
        };
        if provider.route_name == "default" && process_base_url_override(cli, env) {
            providers.insert(
                provider.route_name.clone(),
                ephemeral_provider(&provider.route_name, provider.auth),
            );
            continue;
        }
        let view = provider_view(
            doc,
            &provider.route_name,
            source_catalog.provider_source_index(&provider.route_name),
        );
        let Some((view, definition)) =
            view.and_then(|view| view.definition(text).map(|definition| (view, definition)))
        else {
            providers.insert(
                provider.route_name.clone(),
                ephemeral_provider(&provider.route_name, provider.auth),
            );
            continue;
        };
        let revision = definition_fingerprint(&definition);
        let source = ConfigSourceRef::File {
            path: path.to_path_buf(),
        };
        let selector = format!("provider:{}", provider.route_name);
        let credential_refs = if provider.route_name == "default" {
            implicit_credentials(
                doc,
                env,
                provider.auth,
                source.clone(),
                selector.clone(),
                revision.clone(),
            )
        } else {
            named_credentials(
                view,
                provider.auth,
                source.clone(),
                selector.clone(),
                revision.clone(),
            )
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
    providers
}

fn process_base_url_override(cli: &Cli, env: &EnvSnapshot) -> bool {
    let cli_set = cli
        .base_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let env_set = env
        .base_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    cli_set || env_set
}

fn ephemeral_provider(route_name: &str, auth: AuthScheme) -> ProviderOrigin {
    ProviderOrigin {
        config_ref: ConfigRef {
            source: ConfigSourceRef::Ephemeral,
            selector: format!("provider:{route_name}"),
            revision: definition_fingerprint(""),
        },
        credential_refs: missing_credentials(auth),
    }
}

fn missing_credentials(auth: AuthScheme) -> Vec<CredentialRef> {
    if auth == AuthScheme::None {
        Vec::new()
    } else {
        vec![CredentialRef::Unavailable]
    }
}

fn config_entry(source: ConfigSourceRef, selector: String, revision: String) -> CredentialRef {
    CredentialRef::ConfigEntry {
        source,
        selector,
        revision,
    }
}

fn implicit_credentials(
    doc: &ImDocument<String>,
    env: &EnvSnapshot,
    auth: AuthScheme,
    source: ConfigSourceRef,
    selector: String,
    revision: String,
) -> Vec<CredentialRef> {
    if auth == AuthScheme::None {
        return Vec::new();
    }
    let file_key = doc.get("api_key").and_then(nonempty_item_str).is_some();
    let env_key = env
        .api_key
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let legacy = doc.get("providers").is_none();
    if legacy && env_key {
        return vec![CredentialRef::Env {
            name: "TANDRIO_API_KEY".to_string(),
        }];
    }
    if file_key {
        return vec![config_entry(source, selector, revision)];
    }
    if env_key {
        return vec![CredentialRef::Env {
            name: "TANDRIO_API_KEY".to_string(),
        }];
    }
    vec![CredentialRef::Unavailable]
}

fn named_credentials(
    view: ProviderView<'_>,
    auth: AuthScheme,
    source: ConfigSourceRef,
    selector: String,
    revision: String,
) -> Vec<CredentialRef> {
    if auth == AuthScheme::None {
        return Vec::new();
    }
    if view_str(view, "api_key").is_some() {
        return vec![config_entry(source, selector, revision)];
    }
    if let Some(name) = view_str(view, "api_key_env") {
        return vec![CredentialRef::Env { name }];
    }
    vec![CredentialRef::Unavailable]
}

fn ensure_reloadable(saved: &PersistedChildConfig) -> Result<(), ReloadConfigError> {
    if saved.version != AGENT_RECORD_VERSION {
        return Err(ReloadConfigError::ConfigChanged);
    }
    if saved.role_name.trim().is_empty() || saved.wait_bounds.validate().is_err() {
        return Err(ReloadConfigError::ConfigChanged);
    }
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
        .parse::<ImDocument<String>>()
        .map_err(|_| ReloadConfigError::ConfigChanged)?;
    let (kind, id) = config_ref
        .selector
        .split_once(':')
        .ok_or(ReloadConfigError::ConfigChanged)?;
    let (definition, provider_catalog) = match kind {
        "provider" => {
            let catalog = crate::config::cache_source(Some(&text))
                .map_err(|_| ReloadConfigError::ConfigChanged)?;
            let definition = provider_view(&doc, id, catalog.provider_source_index(id))
                .and_then(|view| view.definition(&text));
            (definition, Some(catalog))
        }
        "mcp" => (mcp_definition(&text, &doc, id), None),
        _ => return Err(ReloadConfigError::ConfigChanged),
    };
    let definition = definition.ok_or(ReloadConfigError::ConfigChanged)?;
    if definition_fingerprint(&definition) != config_ref.revision {
        return Err(ReloadConfigError::ConfigChanged);
    }
    Ok(LoadedFile {
        doc,
        provider_catalog,
    })
}

fn mcp_definition(text: &str, doc: &ImDocument<String>, name: &str) -> Option<String> {
    let parent = doc.get("mcp_servers")?;
    if let Some(servers) = parent.as_table() {
        let item = servers.get(name)?;
        let mut bounds = None;
        if let Some(key) = servers.key(name) {
            consider(&mut bounds, key.span());
        }
        extend_item(item, &mut bounds);
        return span_text(text, bounds).or_else(|| nonempty_rendered(&item.to_string()));
    }
    let servers = parent.as_inline_table()?;
    let value = servers.get(name)?;
    let mut bounds = None;
    if let Some(key) = servers.key(name) {
        consider(&mut bounds, key.span());
    }
    consider(&mut bounds, value.span());
    if let Some(nested) = value.as_inline_table() {
        extend_inline(nested, &mut bounds);
    }
    span_text(text, bounds).or_else(|| nonempty_rendered(&value.to_string()))
}

fn mcp_server_value(doc: &ImDocument<String>, name: &str) -> Result<toml::Value, ()> {
    let parent = doc.get("mcp_servers").ok_or(())?;
    if let Some(servers) = parent.as_table() {
        let item = servers.get(name).ok_or(())?;
        return edit_item_to_toml(item);
    }
    let servers = parent.as_inline_table().ok_or(())?;
    let value = servers.get(name).ok_or(())?;
    toml_value_from_display(value)
}

fn toml_value_from_display(value: &impl std::fmt::Display) -> Result<toml::Value, ()> {
    let wrapped = format!("value = {value}");
    let parsed: toml::Value = toml::from_str(&wrapped).map_err(|_| ())?;
    match parsed {
        toml::Value::Table(mut table) => table.remove("value").ok_or(()),
        other => Ok(other),
    }
}

fn edit_item_to_toml(item: &Item) -> Result<toml::Value, ()> {
    if item.is_table() {
        return toml::from_str(&item.to_string()).map_err(|_| ());
    }
    let wrapped = format!("value = {item}");
    let parsed: toml::Value = toml::from_str(&wrapped).map_err(|_| ())?;
    match parsed {
        toml::Value::Table(mut table) => table.remove("value").ok_or(()),
        other => Ok(other),
    }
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

fn expanded_api_key(
    view: ProviderView<'_>,
    creds: &[CredentialRef],
) -> Result<Option<String>, ReloadConfigError> {
    let Some(credential) = creds.first() else {
        return Ok(None);
    };
    match credential {
        CredentialRef::Unavailable => Err(ReloadConfigError::CredentialMissing),
        CredentialRef::Env { name } => {
            if env_missing(name) {
                return Err(ReloadConfigError::CredentialMissing);
            }
            let value = std::env::var(name).unwrap_or_default();
            Ok(Some(value))
        }
        CredentialRef::ConfigEntry { .. } => Ok(view_str(view, "api_key")),
    }
}

fn resolved_headers(
    source: &CatalogFile,
    view: ProviderView<'_>,
    provider_id: &str,
    model_id: &str,
) -> Result<Vec<(String, String)>, ReloadConfigError> {
    let provider_map = view_map_with_mode(view, "headers", true)?;
    let provider_headers =
        headers_from_map(&provider_map).map_err(|_| ReloadConfigError::ConfigChanged)?;
    let (_, models, raw_count) = source
        .parsed_models_for(provider_id, model_id)
        .ok_or(ReloadConfigError::ConfigChanged)?;
    if raw_count > 0 && models.is_empty() {
        return Err(ReloadConfigError::ConfigChanged);
    }
    let model_discovery = view_bool(view, "model_discovery").unwrap_or(true);
    let model_headers = match models.iter().find(|model| model.id == model_id) {
        Some(model) => model.headers.as_slice(),
        None if provider_id == "default" || model_discovery => &[],
        None => return Err(ReloadConfigError::ConfigChanged),
    };
    Ok(merge_headers(&provider_headers, model_headers))
}

#[derive(Clone, Copy)]
enum ProviderView<'a> {
    Table(&'a Table),
    Inline(&'a InlineTable),
    Top(&'a ImDocument<String>),
}

impl ProviderView<'_> {
    fn definition(self, text: &str) -> Option<String> {
        match self {
            Self::Table(table) => table_definition(text, table),
            Self::Inline(table) => inline_definition(text, table),
            Self::Top(doc) => nonempty_rendered(&top_level_definition(text, doc)),
        }
    }
}

fn provider_view<'a>(
    doc: &'a ImDocument<String>,
    id: &str,
    source_index: Option<usize>,
) -> Option<ProviderView<'a>> {
    if id == "default" {
        return Some(ProviderView::Top(doc));
    }
    // The lenient catalog retains original array positions when skipping malformed entries.
    // Use its selected entry for the fingerprint, provider headers, and credentials.
    let index = source_index?;
    let providers = doc.get("providers")?;
    if let Some(tables) = providers.as_array_of_tables() {
        return tables.iter().nth(index).map(ProviderView::Table);
    }
    providers
        .as_array()?
        .get(index)?
        .as_inline_table()
        .map(ProviderView::Inline)
}

fn view_str(view: ProviderView<'_>, key: &str) -> Option<String> {
    let raw = match view {
        ProviderView::Table(table) => table.get(key).and_then(|item| item.as_str()),
        ProviderView::Inline(table) => table.get(key).and_then(|value| value.as_str()),
        ProviderView::Top(doc) => doc.get(key).and_then(|item| item.as_str()),
    };
    raw.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn view_map(view: ProviderView<'_>, key: &str) -> BTreeMap<String, String> {
    view_map_with_mode(view, key, false).unwrap_or_default()
}

fn view_map_with_mode(
    view: ProviderView<'_>,
    key: &str,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    match view {
        ProviderView::Table(table) => map_from_item(table.get(key), strict),
        ProviderView::Inline(table) => match table.get(key) {
            Some(value) => map_from_value(value, strict),
            None => Ok(BTreeMap::new()),
        },
        ProviderView::Top(doc) => map_from_item(doc.get(key), strict),
    }
}

fn view_bool(view: ProviderView<'_>, key: &str) -> Option<bool> {
    match view {
        ProviderView::Table(table) => table.get(key).and_then(Item::as_bool),
        ProviderView::Inline(table) => table.get(key).and_then(Value::as_bool),
        ProviderView::Top(doc) => doc.get(key).and_then(Item::as_bool),
    }
}

fn top_level_definition(text: &str, doc: &ImDocument<String>) -> String {
    let table = doc.as_table();
    let mut parts = Vec::new();
    for (key, item) in table.iter() {
        if !TOP_LEVEL_DEFINITION_KEYS.contains(&key) {
            continue;
        }
        let mut bounds = None;
        if let Some(key) = table.key(key) {
            consider(&mut bounds, key.span());
        }
        extend_item(item, &mut bounds);
        if let Some(slice) = span_text(text, bounds) {
            parts.push(slice);
        }
    }
    parts.concat()
}

fn table_definition(text: &str, table: &Table) -> Option<String> {
    let mut bounds = None;
    extend_table(table, &mut bounds);
    span_text(text, bounds).or_else(|| nonempty_rendered(&table.to_string()))
}

fn inline_definition(text: &str, table: &InlineTable) -> Option<String> {
    let mut bounds = None;
    extend_inline(table, &mut bounds);
    span_text(text, bounds).or_else(|| nonempty_rendered(&table.to_string()))
}

fn span_text(text: &str, bounds: Option<(usize, usize)>) -> Option<String> {
    let (start, end) = bounds?;
    text.get(start..end)
        .filter(|slice| !slice.is_empty())
        .map(str::to_string)
}

fn nonempty_rendered(rendered: &str) -> Option<String> {
    if rendered.is_empty() {
        None
    } else {
        Some(rendered.to_string())
    }
}

fn consider(bounds: &mut Option<(usize, usize)>, span: Option<std::ops::Range<usize>>) {
    let Some(span) = span else {
        return;
    };
    if span.start > span.end {
        return;
    }
    match bounds {
        Some((start, end)) => {
            if span.start < *start {
                *start = span.start;
            }
            if span.end > *end {
                *end = span.end;
            }
        }
        None => *bounds = Some((span.start, span.end)),
    }
}

fn extend_item(item: &Item, bounds: &mut Option<(usize, usize)>) {
    consider(bounds, item.span());
    if let Some(table) = item.as_table() {
        extend_table(table, bounds);
    } else if let Some(tables) = item.as_array_of_tables() {
        for table in tables.iter() {
            extend_table(table, bounds);
        }
    } else if let Some(array) = item.as_array() {
        for value in array.iter() {
            consider(bounds, value.span());
            if let Some(table) = value.as_inline_table() {
                extend_inline(table, bounds);
            }
        }
    } else if let Some(table) = item.as_inline_table() {
        extend_inline(table, bounds);
    }
}

fn extend_table(table: &Table, bounds: &mut Option<(usize, usize)>) {
    consider(bounds, table.span());
    for (key, child) in table.iter() {
        if let Some(key) = table.key(key) {
            consider(bounds, key.span());
        }
        extend_item(child, bounds);
    }
}

fn extend_inline(table: &InlineTable, bounds: &mut Option<(usize, usize)>) {
    consider(bounds, table.span());
    for (key, value) in table.iter() {
        if let Some(key) = table.key(key) {
            consider(bounds, key.span());
        }
        consider(bounds, value.span());
        if let Some(nested) = value.as_inline_table() {
            extend_inline(nested, bounds);
        }
    }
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

fn map_from_item(
    item: Option<&Item>,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    let Some(item) = item else {
        return Ok(BTreeMap::new());
    };
    if let Some(table) = item.as_inline_table() {
        return map_from_inline(table, strict);
    }
    if let Some(table) = item.as_table() {
        return collect_string_entries(table.iter().map(|(k, v)| (k, v.as_str())), strict);
    }
    if strict {
        Err(ReloadConfigError::ConfigChanged)
    } else {
        Ok(BTreeMap::new())
    }
}

fn map_from_value(
    value: &Value,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    match value.as_inline_table() {
        Some(table) => map_from_inline(table, strict),
        None if strict => Err(ReloadConfigError::ConfigChanged),
        None => Ok(BTreeMap::new()),
    }
}

fn map_from_inline(
    table: &InlineTable,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    collect_string_entries(table.iter().map(|(k, v)| (k, v.as_str())), strict)
}

fn collect_string_entries<'a>(
    entries: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    strict: bool,
) -> Result<BTreeMap<String, String>, ReloadConfigError> {
    let mut pairs = BTreeMap::new();
    for (key, value) in entries {
        match value {
            Some(text) => {
                pairs.insert(key.to_string(), text.to_string());
            }
            None if strict => return Err(ReloadConfigError::ConfigChanged),
            None => {}
        }
    }
    Ok(pairs)
}

fn route_from_parts(
    route: &shell::PersistedRouteSettings,
    base_url: String,
    api_key: Option<String>,
    headers: Vec<(String, String)>,
    query_params: Vec<(String, String)>,
    models_url: Option<String>,
    models_inherit_request_config: bool,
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
            header_values: sampler::HeaderValues::Config,
            query_params,
            model: route.model_id.clone(),
            context_window: route.context_window,
            max_completion_tokens: route.max_completion_tokens,
            context_window_overridden: route.context_window_overridden,
            max_completion_tokens_overridden: route.max_completion_tokens_overridden,
            parallel_tool_calls: route.parallel_tool_calls,
            parallel_tool_calls_overridden: route.parallel_tool_calls.is_some(),
            model_discovery: route.model_discovery,
            models_url,
            models_inherit_request_config,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: route.include_stream_options,
            accepts_images: route.accepts_images,
        },
        parallel_tool_calls: route.parallel_tool_calls,
        reasoning: route.reasoning,
        startup_thinking: route.thinking_level,
        thinking_map: route.thinking_map.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ApiBackend, AuthScheme};

    #[test]
    fn acp_startup_reads_config_once() {
        use clap::Parser;

        let state_dir = tempfile::tempdir().unwrap();
        let path = config_path(state_dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
                auth_scheme = "none"
                model = "first"

                [acp.limits]
                frame_bytes = 201326592
            "#,
        )
        .unwrap();
        let cli = Cli::parse_from(["tandrio", "--acp"]);
        let mut reads = 0;
        let (app, acp) = load_startup_config_with_acp_using(
            &cli,
            &EnvSnapshot::default(),
            state_dir.path(),
            |path| {
                reads += 1;
                let text = std::fs::read_to_string(path)?;
                std::fs::write(
                    path,
                    r#"
                        auth_scheme = "none"
                        model = "second"

                        [acp.limits]
                        frame_bytes = 268435456
                    "#,
                )?;
                Ok(text)
            },
        )
        .unwrap();

        assert_eq!(reads, 1);
        assert_eq!(app.model, "first");
        assert_eq!(acp.limits.frame_bytes, 201_326_592);
    }

    #[test]
    fn route_from_parts_inherits_parallel_tool_calls() {
        let mut settings = shell::PersistedRouteSettings {
            provider_id: "test-provider".into(),
            model_id: "test-model".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            base_url: "https://api.example.com".into(),
            context_window: 100_000,
            max_completion_tokens: 4096,
            context_window_overridden: false,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: Some(false),
            accepts_images: false,
            reasoning: false,
            thinking_level: None,
            thinking_map: Default::default(),
            model_discovery: false,
            prompt_cache_overrides: None,
            include_stream_options: false,
        };

        let route = route_from_parts(
            &settings,
            "https://api.example.com".into(),
            None,
            vec![],
            vec![],
            None,
            false,
        );
        assert_eq!(route.parallel_tool_calls, Some(false));
        assert_eq!(route.endpoint.parallel_tool_calls, Some(false));
        assert!(route.endpoint.parallel_tool_calls_overridden);

        settings.parallel_tool_calls = Some(true);
        let route = route_from_parts(
            &settings,
            "https://api.example.com".into(),
            None,
            vec![],
            vec![],
            None,
            false,
        );
        assert_eq!(route.parallel_tool_calls, Some(true));
        assert_eq!(route.endpoint.parallel_tool_calls, Some(true));
        assert!(route.endpoint.parallel_tool_calls_overridden);

        settings.parallel_tool_calls = None;
        let route = route_from_parts(
            &settings,
            "https://api.example.com".into(),
            None,
            vec![],
            vec![],
            None,
            false,
        );
        assert_eq!(route.parallel_tool_calls, None);
        assert_eq!(route.endpoint.parallel_tool_calls, None);
        assert!(!route.endpoint.parallel_tool_calls_overridden);
        assert_eq!(route.endpoint.header_values, sampler::HeaderValues::Config);
    }

    #[test]
    fn headers_resolved_headers_maps_invalid_raw_config_to_config_changed() {
        let valid_text = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "X-Ok" = "1" }
[[providers.models]]
id = "m1"
"#;
        let source = crate::config::cache_source(Some(valid_text)).unwrap();
        let doc = valid_text.parse::<ImDocument<String>>().unwrap();
        let view = provider_view(&doc, "p", Some(0)).unwrap();
        assert_eq!(
            resolved_headers(&source, view, "p", "m1").unwrap(),
            vec![("X-Ok".to_string(), "1".to_string())]
        );
        // Discovered/unlisted model inherits provider headers when model_discovery defaults to true.
        assert_eq!(
            resolved_headers(&source, view, "p", "discovered-model").unwrap(),
            vec![("X-Ok".to_string(), "1".to_string())]
        );
        // Unlisted named model with model_discovery = false maps to ConfigChanged.
        let closed_text = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
model_discovery = false
headers = { "X-Ok" = "1" }
[[providers.models]]
id = "m1"
"#;
        let closed_source = crate::config::cache_source(Some(closed_text)).unwrap();
        let closed_doc = closed_text.parse::<ImDocument<String>>().unwrap();
        let closed_view = provider_view(&closed_doc, "p", Some(0)).unwrap();
        assert_eq!(
            resolved_headers(&closed_source, closed_view, "p", "missing-model"),
            Err(ReloadConfigError::ConfigChanged)
        );
        // All-invalid models on provider maps to ConfigChanged.
        let invalid_models_text = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "X-Ok" = "1" }
[[providers.models]]
id = "m1"
headers = { "bad model hdr" = "1" }
"#;
        let invalid_models_source = crate::config::cache_source(Some(invalid_models_text)).unwrap();
        let invalid_models_doc = invalid_models_text.parse::<ImDocument<String>>().unwrap();
        let invalid_models_view = provider_view(&invalid_models_doc, "p", Some(0)).unwrap();
        assert_eq!(
            resolved_headers(&invalid_models_source, invalid_models_view, "p", "m1"),
            Err(ReloadConfigError::ConfigChanged)
        );
        // Missing named provider in CatalogFile maps to ConfigChanged.
        assert_eq!(
            resolved_headers(&source, view, "other", "m1"),
            Err(ReloadConfigError::ConfigChanged)
        );

        // Invalid header name on provider maps to ConfigChanged.
        let bad_name = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "bad name" = "1" }
[[providers.models]]
id = "m1"
"#;
        let source_bad_name = crate::config::cache_source(Some(bad_name)).unwrap();
        let doc_bad_name = bad_name.parse::<ImDocument<String>>().unwrap();
        let view_bad_name = provider_view(&doc_bad_name, "p", Some(0)).unwrap();
        assert_eq!(
            resolved_headers(&source_bad_name, view_bad_name, "p", "m1"),
            Err(ReloadConfigError::ConfigChanged)
        );

        // Non-string header value maps to ConfigChanged.
        let bad_val = r#"
[[providers]]
id = "p"
api = "chat_completions"
base_url = "https://p.example/v1"
auth_scheme = "none"
headers = { "X-Num" = 42 }
[[providers.models]]
id = "m1"
"#;
        let source_bad_val = crate::config::cache_source(Some(bad_val)).unwrap();
        let doc_bad_val = bad_val.parse::<ImDocument<String>>().unwrap();
        let view_bad_val = provider_view(&doc_bad_val, "p", Some(0)).unwrap();
        assert_eq!(
            resolved_headers(&source_bad_val, view_bad_val, "p", "m1"),
            Err(ReloadConfigError::ConfigChanged)
        );

        // Top-level default provider with non-table headers maps to ConfigChanged.
        let bad_top = r#"
api = "chat_completions"
base_url = "https://top.example/v1"
auth_scheme = "none"
headers = "not-a-table"
"#;
        assert!(crate::config::cache_source(Some(bad_top)).is_err());
        let doc_bad_top = bad_top.parse::<ImDocument<String>>().unwrap();
        let view_bad_top = provider_view(&doc_bad_top, "default", None).unwrap();
        assert_eq!(
            resolved_headers(&CatalogFile::default(), view_bad_top, "default", "gpt-5"),
            Err(ReloadConfigError::ConfigChanged)
        );
    }

    #[tokio::test]
    async fn resolver_preserves_historical_definition_and_rejects_unknown_permission_mode() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"providers = [
  { id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }] }
]
"#,
        )
        .unwrap();
        let cli = Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap();
        let app_cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &cfg_path).unwrap();
        let resolver = app_cfg.child_config_resolver();
        let origin = &app_cfg.subagent_origins().providers["a"];
        let (_, routes) = crate::route_snapshots(&app_cfg);
        let route = routes[0].clone();

        let hist_def = shell::PersistedAgentDefinition {
            name: "legacy-hist-name".to_string(),
            description: "Legacy historical description".to_string(),
            prompt_mode: "full".to_string(),
            custom_system_prompt: None,
            permission_mode: "bypass_permissions".to_string(),
            tools: vec!["read_file".to_string()],
            agents_md: false,
            model: Some("legacy-hist-model".to_string()),
        };

        let mut saved = PersistedChildConfig {
            version: AGENT_RECORD_VERSION,
            cwd: dir.path().to_path_buf(),
            definition: hist_def.clone(),
            policy: PersistedSessionPolicy::from_policy(&SessionPolicy::default()),
            skills: Default::default(),
            discovery_roots: Default::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 50,
            route: shell::PersistedRouteSettings::from_route(&route, None),
            provider: origin.config_ref.clone(),
            mcp: BTreeMap::new(),
            credential_refs: origin.credential_refs.clone(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            effective_tool_scope: tools::ToolScope::All,
            tools_config: tools::ToolsConfig::default(),
            can_delegate: true,
            can_background_bash: true,
            fork_turns: tools::ForkTurns::None,
            output: None,
            fork_surface_path: None,
            wait_bounds: tools::WaitBounds::default(),
            max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
        };

        let resolved = resolver.resolve(&saved).await.unwrap();
        assert_eq!(resolved.reload_spec.definition, hist_def);

        saved.definition.permission_mode = "unknown_v1_perm".to_string();
        assert_eq!(
            resolver.resolve(&saved).await.unwrap_err(),
            ReloadConfigError::ConfigChanged
        );
    }
}
