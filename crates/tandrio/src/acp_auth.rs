//! Read-only credential loading through the existing application configuration.
use crate::config::{
    load_app_document, load_process_catalog_document, ConfigDocument, ConfigError, CredentialPolicy,
};
use crate::{Cli, EnvSnapshot};
use acp::{AuthError, CredentialSource, CredentialState, ProviderEndpointOverride};
use std::{collections::BTreeSet, fmt, path::PathBuf, sync::Arc};
pub struct AppCredentialSource {
    path: Option<PathBuf>,
    cli: Cli,
    env: Arc<dyn Fn() -> EnvSnapshot + Send + Sync>,
}
impl fmt::Debug for AppCredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppCredentialSource(<redacted>)")
    }
}
impl AppCredentialSource {
    pub fn new(path: Option<PathBuf>, cli: Cli) -> Self {
        Self::with_env_reader(path, cli, EnvSnapshot::from_env)
    }
    pub fn with_env_reader<F: Fn() -> EnvSnapshot + Send + Sync + 'static>(
        path: Option<PathBuf>,
        cli: Cli,
        env: F,
    ) -> Self {
        Self {
            path,
            cli,
            env: Arc::new(env),
        }
    }
}
impl CredentialSource for AppCredentialSource {
    fn configure_discovered_cache(
        &self,
        provider: &str,
        mut state: CredentialState,
    ) -> Result<CredentialState, AuthError> {
        let doc = read_document(self.path.as_deref())?;
        // Discovery can introduce a new provider. If a definition exists,
        // validate its original fields before the lenient catalog drops it.
        let values = doc.values().map_err(config_error)?;
        match SelectedSource::select(values, provider, false) {
            Ok(_) | Err(AuthError::AuthRequired | AuthError::InvalidProvider) => {}
            Err(err) => return Err(err),
        }
        let source = &doc.catalog_projection().map_err(config_error)?.file;
        let mut warnings = Vec::new();
        state.update_discovered_cache_with_diagnostics(|scope, url, redactor| {
            let local = source.local(provider, &scope.model);
            let policy = acp_cache_policy(
                redactor,
                scope,
                url,
                source.cache_enabled(),
                &local,
                &mut warnings,
            )?;
            Ok((local, policy))
        })?;
        Ok(state.with_warnings(warnings))
    }

    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        let doc = read_document(self.path.as_deref())?;
        let env = (self.env)();
        // Metadata scans the root as a table so catalog projection errors can use the fallback below.
        let values = doc.decode::<toml::Table>().map_err(config_error)?;
        let mut invalid = invalid_cache_provider_ids(&values);
        let catalog = load_process_catalog_document(
            &doc,
            &self.cli,
            &env,
            CredentialPolicy::AllowMissingCredentials,
            None,
        );
        let mut ids: Vec<String> = match catalog {
            Ok(catalog) => catalog
                .providers
                .into_iter()
                .map(|p| p.route_name)
                .collect(),
            // A typed error in the implicit root prevents the lenient catalog
            // from loading at all. An invalid sole named provider leaves it empty.
            Err(err) if err.is_invalid_toml() && invalid.contains("default") => Vec::new(),
            Err(err)
                if matches!(err.root(), ConfigError::StartupFailed(_)) && !invalid.is_empty() =>
            {
                Vec::new()
            }
            Err(err) => return Err(config_error(err)),
        };
        invalid.retain(|id| !ids.contains(id));
        ids.extend(invalid);
        Ok(ids)
    }
    fn reload(&self, provider: &str) -> Result<CredentialState, AuthError> {
        self.reload_with_overlay(provider, None)
    }
    fn reload_with_overlay(
        &self,
        provider: &str,
        overlay: Option<&ProviderEndpointOverride>,
    ) -> Result<CredentialState, AuthError> {
        if provider.is_empty() || provider.trim() != provider {
            return Err(AuthError::InvalidProvider);
        }
        // Only sanitized cache diagnostics cross this secret-bearing boundary.
        let mut doc = read_document(self.path.as_deref())?;
        let mut env = (self.env)();
        let mut startup = self.cli.clone();
        // Inspect the selected raw identity before the CLI's lenient catalog
        // collapses duplicate providers/models or drops invalid model entries.
        let process_default = [
            startup.api.as_deref(),
            startup.base_url.as_deref(),
            env.base_url.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.trim().is_empty());
        let values = doc.values().map_err(config_error)?;
        let selected = SelectedSource::select(values, provider, process_default)?;
        if let Some(overlay) = overlay {
            let mut values = values.clone();
            selected.replace(&mut values, overlay)?;
            let text = toml::to_string(&values).map_err(|_| AuthError::InvalidConfiguration)?;
            doc = ConfigDocument::parse(Some(&text)).map_err(config_error)?;
            if provider == "default" {
                env.api_key = None;
                env.base_url = None;
                startup.api = None;
                startup.base_url = None;
            }
        }
        let catalog = load_process_catalog_document(
            &doc,
            &startup,
            &env,
            CredentialPolicy::RequireCredentials,
            Some(provider),
        )
        .map_err(config_error)?;
        let definition = catalog
            .providers
            .iter()
            .find(|p| p.route_name == provider)
            .ok_or(AuthError::AuthRequired)?;
        if let Some(expected) = &selected.explicit_models {
            let actual: BTreeSet<_> = definition
                .models
                .iter()
                .map(|model| model.id.clone())
                .collect();
            if expected != &actual {
                return Err(AuthError::InvalidConfiguration);
            }
        }
        let mut configs = Vec::new();
        let mut warnings = Vec::new();
        for model in &definition.models {
            let mut cli = startup.clone();
            cli.model = Some(format!("{provider}/{}", model.id));
            let cfg = load_app_document(
                &cli,
                &env,
                &doc,
                self.path.as_deref().and_then(std::path::Path::parent),
                CredentialPolicy::RequireCredentials,
            )
            .map_err(config_error)?;
            if cfg.route_name != provider || cfg.model != model.id {
                return Err(AuthError::InvalidConfiguration);
            }
            let provider_scope = protocol::ProviderScope::new(cfg.api, provider, cfg.model.clone());
            let mut config = sampler::SamplerConfig {
                base_url: cfg.base_url,
                api_key: cfg.api_key,
                model: cfg.model,
                api_backend: cfg.api,
                auth_scheme: cfg.auth,
                headers: cfg.headers,
                header_values: sampler::HeaderValues::Config,
                command_cwd: None,
                query_params: cfg.query_params,
                context_window: cfg.context_window,
                context_window_overridden: cfg.context_window_overridden,
                max_completion_tokens: cfg.max_completion_tokens,
                max_completion_tokens_overridden: cfg.max_completion_tokens_overridden,
                parallel_tool_calls: cfg.parallel_tool_calls,
                parallel_tool_calls_overridden: cfg.parallel_tool_calls.is_some(),
                auto_compact_threshold_percent: cfg.auto_compact_threshold_percent,
                model_discovery: cfg.model_discovery,
                models_url: cfg.models_url,
                models_inherit_request_config: cfg.models_inherit_request_config,
                prompt_cache: cfg.prompt_cache.clone(),
                prompt_cache_overrides: cfg.prompt_cache_overrides.clone(),
                include_stream_options: cfg.include_stream_options,
                accepts_images: cfg.accepts_images,
                generation: 0,
                provider_scope,
            };
            if let Some(overlay) = overlay {
                // Remove secrets even if an implicit global key was populated by the
                // existing parser despite auth_scheme=none. No hidden inherited route.
                config.api_backend = overlay
                    .api_type
                    .parse()
                    .map_err(|_| AuthError::InvalidConfiguration)?;
                config.provider_scope.backend = config.api_backend;
                config.base_url = overlay.base_url.clone();
                config.api_key = None;
                config.auth_scheme = protocol::AuthScheme::None;
                config.headers = overlay.headers.pairs().to_vec();
                config.header_values = sampler::HeaderValues::Literal;
                config.query_params.clear();
                config.models_url = None;
                config.models_inherit_request_config = false;
            }
            config.prompt_cache = acp_cache_policy(
                &|| sampler::EndpointRedactor::from_config(&config),
                &config.provider_scope,
                &config.base_url,
                cfg.catalog.prompt_cache_enabled,
                &config.prompt_cache_overrides,
                &mut warnings,
            )?;
            for warning in &cfg.catalog.warnings {
                if !warnings.contains(warning) {
                    warnings.push(warning.clone());
                }
            }
            configs.push(config);
        }
        Ok(CredentialState::new(provider, configs)?.with_warnings(warnings))
    }
}

fn acp_cache_policy(
    redactor: &dyn Fn() -> sampler::EndpointRedactor,
    scope: &protocol::ProviderScope,
    base_url: &str,
    global: bool,
    local: &protocol::PromptCacheOverrides,
    warnings: &mut Vec<String>,
) -> Result<protocol::PromptCachePolicy, AuthError> {
    let mut diagnostics = Vec::new();
    let policy = crate::config::resolve_prompt_cache(
        global,
        local,
        scope.backend,
        base_url,
        &scope.model,
        &mut diagnostics,
    )
    .map_err(config_error)?;
    if diagnostics.is_empty() {
        return Ok(policy);
    }
    let redactor = redactor();
    for diagnostic in diagnostics {
        let warning = crate::config::route_cache_diagnostic(
            &redactor,
            &scope.provider_id,
            &scope.model,
            &diagnostic,
        );
        tracing::warn!("{warning}");
        warnings.push(warning);
    }
    Ok(policy)
}

// A TOML Value represents both inline provider arrays and [[providers]] without
// imposing a syntax-shape restriction beyond the existing application parser.
fn invalid_cache_provider_ids(root: &toml::Table) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let invalid = |table: &toml::Table| {
        check_cache_fields(table).is_err()
            || table
                .get("models")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_table)
                .any(|m| check_cache_fields(m).is_err())
    };
    if invalid(root)
        && (root.get("providers").is_none()
            || crate::config::CONNECTION_KEYS
                .iter()
                .any(|k| root.contains_key(*k)))
    {
        ids.insert("default".to_owned());
    }
    if let Some(providers) = root.get("providers").and_then(toml::Value::as_array) {
        for table in providers
            .iter()
            .filter_map(toml::Value::as_table)
            .filter(|p| invalid(p))
        {
            if let Some(id) = table.get("id").and_then(toml::Value::as_str).filter(|id| {
                !id.is_empty()
                    && *id != "default"
                    && !id.contains('/')
                    && !id.chars().any(char::is_whitespace)
            }) {
                ids.insert(id.to_owned());
            }
        }
    }
    ids
}

fn check_cache_fields(table: &toml::Table) -> Result<(), AuthError> {
    use serde::Deserialize;
    let cache = table
        .iter()
        .filter(|(name, _)| name.contains("prompt_cache"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    protocol::PromptCacheOverrides::deserialize(toml::Value::Table(cache))
        .map(|_| ())
        .map_err(|_| AuthError::InvalidConfiguration)
}

struct SelectedSource {
    provider_index: Option<usize>,
    explicit_models: Option<BTreeSet<String>>,
}
impl SelectedSource {
    fn select(
        root: &toml::Table,
        provider: &str,
        process_default: bool,
    ) -> Result<Self, AuthError> {
        let provider_index = if provider == "default" {
            // Match config::has_connection_key and process endpoint synthesis.
            // Named providers may coexist with the implicit top-level default.
            if root.contains_key("providers")
                && !process_default
                && !crate::config::CONNECTION_KEYS
                    .iter()
                    .any(|key| root.contains_key(*key))
            {
                return Err(AuthError::InvalidProvider);
            }
            None
        } else {
            let entries = root
                .get("providers")
                .and_then(toml::Value::as_array)
                .ok_or(AuthError::AuthRequired)?;
            // Provider IDs are exact in the original parser (no trimming).
            let mut selected = entries.iter().enumerate().filter(|(_, entry)| {
                entry.get("id").and_then(toml::Value::as_str) == Some(provider)
            });
            let index = selected
                .next()
                .map(|(index, _)| index)
                .ok_or(AuthError::AuthRequired)?;
            if selected.next().is_some() {
                return Err(AuthError::InvalidConfiguration);
            }
            Some(index)
        };
        let table = match provider_index {
            Some(index) => root["providers"]
                .as_array()
                .and_then(|entries| entries[index].as_table())
                .ok_or(AuthError::InvalidConfiguration)?,
            None => root,
        };
        check_cache_fields(table)?;
        let explicit_models = match table.get("models") {
            None => None,
            Some(value) => {
                let models = value.as_array().ok_or(AuthError::InvalidConfiguration)?;
                let mut ids = BTreeSet::new();
                for model in models {
                    check_cache_fields(model.as_table().ok_or(AuthError::InvalidConfiguration)?)?;
                    // model_from_entry normalizes with str::trim. Preserve this
                    // exact equivalence when detecting raw duplicates and empties.
                    let id = model
                        .get("id")
                        .and_then(toml::Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .ok_or(AuthError::InvalidConfiguration)?;
                    if !ids.insert(id.to_string()) {
                        return Err(AuthError::InvalidConfiguration);
                    }
                }
                // The implicit provider legitimately synthesizes a model when
                // no model entries were supplied; it must not be mistaken for a drop.
                if ids.is_empty() && provider == "default" {
                    None
                } else {
                    Some(ids)
                }
            }
        };
        Ok(Self {
            provider_index,
            explicit_models,
        })
    }
    fn replace(
        &self,
        root: &mut toml::Table,
        overlay: &ProviderEndpointOverride,
    ) -> Result<(), AuthError> {
        let table = match self.provider_index {
            Some(index) => root
                .get_mut("providers")
                .and_then(toml::Value::as_array_mut)
                .and_then(|entries| entries.get_mut(index))
                .and_then(toml::Value::as_table_mut)
                .ok_or(AuthError::InvalidProvider)?,
            None => root,
        };
        // In-memory full replacement, before final credential validation. No
        // dummy key, user-file write, or inherited source credentials/headers.
        for field in [
            "api_key",
            "api_key_env",
            "headers",
            "extra_headers",
            "env_http_headers",
            "query_params",
            "models_url",
            "models_inherit_request_config",
        ] {
            table.remove(field);
        }
        table.insert("api".into(), toml::Value::String(overlay.api_type.clone()));
        table.insert(
            "base_url".into(),
            toml::Value::String(overlay.base_url.clone()),
        );
        table.insert("auth_scheme".into(), toml::Value::String("none".into()));
        let headers = overlay
            .headers
            .pairs()
            .iter()
            .map(|(name, value)| (name.clone(), toml::Value::String(value.clone())))
            .collect();
        table.insert("headers".into(), toml::Value::Table(headers));
        Ok(())
    }
}

fn config_error(error: ConfigError) -> AuthError {
    match error.root() {
        ConfigError::MissingApiKey => AuthError::AuthRequired,
        _ => AuthError::InvalidConfiguration,
    }
}

fn read_document(path: Option<&std::path::Path>) -> Result<ConfigDocument, AuthError> {
    let text = match path.map(std::fs::read_to_string) {
        None => None,
        Some(Ok(text)) => Some(text),
        Some(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => None,
        Some(Err(_)) => return Err(AuthError::Unavailable),
    };
    ConfigDocument::parse(text.as_deref()).map_err(config_error)
}
