use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use protocol::AuthScheme;
use sampler::EndpointUpdate;
use shell::{
    ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef, CredentialRef,
    PersistedChildConfig, PersistedSessionPolicy, ProviderOrigin, ReloadConfigError, RouteSnapshot,
    SubagentOrigins, AGENT_RECORD_VERSION,
};
use tools::SessionPolicy;

#[cfg(test)]
use crate::config::ConfigReader;
use crate::config::{AppConfig, ConfigSources, ProviderRequest, RecoveryConfigFiles};

impl AppConfig {
    pub fn subagent_origins(&self) -> &SubagentOrigins {
        &self.subagent_origins
    }

    pub fn child_config_resolver(&self) -> Arc<dyn ChildConfigResolver> {
        let (_, catalog_routes) = crate::route_snapshots(self);
        Arc::new(SourceChildConfigResolver {
            #[cfg(test)]
            read_config: None,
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
    #[cfg(test)]
    read_config: Option<Arc<ConfigReader>>,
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
        let mut files = RecoveryConfigFiles::default();
        #[cfg(test)]
        if let Some(read) = &self.read_config {
            files = RecoveryConfigFiles::with_reader(read.clone());
        }
        ConfigSources::new(files.document(&saved.provider.source)?).verify(&saved.provider)?;
        let mut mcp_servers = BTreeMap::new();
        for (name, mcp_ref) in &saved.mcp {
            let sources = ConfigSources::new(files.document(&mcp_ref.source)?);
            sources.verify(mcp_ref)?;
            let value = sources.mcp_value(name)?;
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
                    ConfigSources::new(files.document(source)?).verify(&ConfigRef {
                        source: source.clone(),
                        selector: selector.clone(),
                        revision: revision.clone(),
                    })?;
                }
            }
        }
        let provider_id = selector_id(&saved.provider.selector, "provider")?;
        let sources = ConfigSources::new(files.document(&saved.provider.source)?);
        let mut request = sources.provider_request(provider_id, &saved.route.model_id);
        // Credential errors historically precede provider request validation.
        let file_key = match request.as_mut() {
            Ok(request) => request.api_key.take(),
            Err(_) => sources.provider_api_key(provider_id)?,
        };
        let api_key = expanded_api_key(file_key, &saved.credential_refs)?;
        if saved.route.auth_scheme != AuthScheme::None && api_key.is_none() {
            return Err(ReloadConfigError::CredentialMissing);
        }
        let mut request = request?;
        request.api_key = api_key;
        let prompt_profile = saved
            .definition
            .to_prompt_profile()
            .map_err(|_| ReloadConfigError::ConfigChanged)?;
        let policy = saved
            .policy
            .to_policy()
            .map_err(|_| ReloadConfigError::ConfigChanged)?;
        let mut route = route_from_parts(&saved.route, request, &saved.cwd);
        let (global, mut routes) = self
            .catalog_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let local = match &saved.route.prompt_cache_overrides {
            Some(local) => local.clone(),
            None => std::mem::take(&mut route.endpoint.prompt_cache_overrides),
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
            service_handoff: false,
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

fn selector_id<'a>(selector: &'a str, kind: &str) -> Result<&'a str, ReloadConfigError> {
    let (found, id) = selector
        .split_once(':')
        .ok_or(ReloadConfigError::ConfigChanged)?;
    if found != kind || id.is_empty() {
        return Err(ReloadConfigError::ConfigChanged);
    }
    Ok(id)
}

fn expanded_api_key(
    file_key: Option<String>,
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
        CredentialRef::ConfigEntry { .. } => Ok(file_key),
    }
}

fn env_missing(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => value.trim().is_empty(),
        Err(_) => true,
    }
}

fn route_from_parts(
    route: &shell::PersistedRouteSettings,
    request: ProviderRequest,
    cwd: &std::path::Path,
) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route.provider_id.clone(),
        model_id: route.model_id.clone(),
        endpoint: EndpointUpdate {
            base_url: request.base_url.unwrap_or_else(|| route.base_url.clone()),
            api_key: request.api_key,
            api_backend: route.api_backend,
            auth_scheme: route.auth_scheme,
            headers: request.headers,
            header_values: sampler::HeaderValues::Config,
            command_cwd: Some(cwd.to_path_buf()),
            query_params: request.query_params,
            model: route.model_id.clone(),
            context_window: route.context_window,
            max_completion_tokens: route.max_completion_tokens,
            context_window_overridden: route.context_window_overridden,
            max_completion_tokens_overridden: route.max_completion_tokens_overridden,
            parallel_tool_calls: route.parallel_tool_calls,
            parallel_tool_calls_overridden: route.parallel_tool_calls.is_some(),
            model_discovery: route.model_discovery,
            models_url: request.models_url,
            models_inherit_request_config: request.models_inherit_request_config,
            prompt_cache: Default::default(),
            prompt_cache_overrides: request.prompt_cache_overrides,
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
    use protocol::ApiBackend;

    use crate::cli::Cli;
    use crate::config::{load_config_from_path, EnvSnapshot};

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
            ProviderRequest::default(),
            std::path::Path::new("."),
        );
        assert_eq!(route.parallel_tool_calls, Some(false));
        assert_eq!(route.endpoint.parallel_tool_calls, Some(false));
        assert!(route.endpoint.parallel_tool_calls_overridden);

        settings.parallel_tool_calls = Some(true);
        let route = route_from_parts(
            &settings,
            ProviderRequest::default(),
            std::path::Path::new("."),
        );
        assert_eq!(route.parallel_tool_calls, Some(true));
        assert_eq!(route.endpoint.parallel_tool_calls, Some(true));
        assert!(route.endpoint.parallel_tool_calls_overridden);

        settings.parallel_tool_calls = None;
        let route = route_from_parts(
            &settings,
            ProviderRequest::default(),
            std::path::Path::new("."),
        );
        assert_eq!(route.parallel_tool_calls, None);
        assert_eq!(route.endpoint.parallel_tool_calls, None);
        assert!(!route.endpoint.parallel_tool_calls_overridden);
        assert_eq!(route.endpoint.header_values, sampler::HeaderValues::Config);
    }

    #[tokio::test]
    async fn recovery_reads_each_path_once() {
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let text = r#"
[[providers]]
id = "a"
api = "chat_completions"
base_url = "https://inference.example/v1"
auth = "api_key"
api_key = "recovery-test-key"
model_discovery = false

[[providers.models]]
id = "a-model"

[mcp_servers.probe]
command = "mcp-recovery-probe"
"#;
        std::fs::write(&path, text).unwrap();
        let cli = Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap();
        let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &path).unwrap();
        let wiring = crate::session_wiring_from_app_config(
            &cfg,
            dir.path(),
            protocol::ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
        )
        .unwrap();
        let route = wiring.routing().active_route.as_ref().unwrap();
        let origin = &wiring.subagent_origins().providers[&route.route_name];
        let role = shell::default_child_role();
        let saved = PersistedChildConfig {
            version: AGENT_RECORD_VERSION,
            cwd: dir.path().to_path_buf(),
            definition: shell::PersistedAgentDefinition::from_prompt_profile(&Default::default()),
            policy: PersistedSessionPolicy::from_policy(&wiring.workspace_config().policy),
            skills: wiring.extensions().skills.clone(),
            discovery_roots: skills::DiscoveryRoots {
                cwd: dir.path().to_path_buf(),
                ..Default::default()
            },
            auto_compact_threshold_percent: 60,
            max_turns: 100,
            route: shell::PersistedRouteSettings::from_route(route, route.startup_thinking),
            provider: origin.config_ref.clone(),
            mcp: wiring.subagent_origins().mcp.clone(),
            credential_refs: origin.credential_refs.clone(),
            role_name: role.name,
            role_instructions: role.instructions,
            effective_tool_scope: tools::ToolScope::All,
            tools_config: wiring.workspace_config().tools_config.clone(),
            can_delegate: role.can_delegate,
            can_background_bash: role.can_background_bash,
            fork_turns: tools::ForkTurns::None,
            output: None,
            fork_surface_path: None,
            wait_bounds: tools::WaitBounds::default(),
            max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
        };
        let snapshot = serde_json::to_string(&saved).unwrap();
        assert!(!snapshot.contains("recovery-test-key"));
        let saved: PersistedChildConfig = serde_json::from_str(&snapshot).unwrap();
        let source = ConfigSourceRef::File { path: path.clone() };
        assert_eq!(saved.provider.source, source);
        assert_eq!(saved.mcp["probe"].source, source);
        assert!(matches!(
            saved.credential_refs.as_slice(),
            [CredentialRef::ConfigEntry { source: credential_source, .. }] if credential_source == &source
        ));

        let reads = Arc::new(AtomicUsize::new(0));
        let read_count = reads.clone();
        let (_, routes) = crate::route_snapshots(&cfg);
        let resolver = SourceChildConfigResolver {
            read_config: Some(Arc::new(move |path| {
                read_count.fetch_add(1, Ordering::Relaxed);
                std::fs::read_to_string(path)
            })),
            catalog_routes: std::sync::Mutex::new((cfg.catalog.prompt_cache_enabled, routes)),
            catalog_provider_origins: std::sync::Mutex::new(None),
        };
        let restored = ChildConfigResolver::resolve(&resolver, &saved)
            .await
            .unwrap();
        assert!(restored.mcp_servers.contains_key("probe"));
        assert!(restored.route.endpoint.api_key.as_deref() == Some("recovery-test-key"));
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        std::fs::write(&path, text.replace("a-model", "changed-model")).unwrap();
        let error = ChildConfigResolver::resolve(&resolver, &saved)
            .await
            .unwrap_err();
        assert_eq!(error, ReloadConfigError::ConfigChanged);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert!(!format!("{error} {error:?}").contains("recovery-test-key"));
    }

    #[tokio::test]
    async fn resolver_preserves_historical_definition_and_rejects_unknown_permission_mode() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"providers = [
  { id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth = "none", model_discovery = false, models = [{ id = "a-model" }] }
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
