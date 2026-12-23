use std::collections::{BTreeMap, BTreeSet};

use protocol::{default_auth_scheme, ApiBackend, AuthScheme, PromptCacheOverrides, ThinkingLevel};
use sampler::{validate_configured_header_name, validate_http_url};
use serde::Deserialize;

use crate::cli::Cli;

use super::env::{env_nonempty, first_nonempty, nonempty};
use super::models::{model_entries, parse_default_thinking_level, synthesis_model_id};
use super::prompt_cache::merge_cache_overrides;
use super::schema::{merge_origins, FileConfig};
use super::{
    parse_provider_models, resolve_catalog_cache, ConfigDocument, ConfigError, ConfigValueOrigin,
    EnvSnapshot, ModelCapabilities, ModelFileEntry,
};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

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

#[derive(Clone, Default, Deserialize)]
pub(crate) struct ProviderFile {
    #[serde(skip)]
    source_index: usize,
    #[serde(flatten)]
    cache: PromptCacheOverrides,
    #[serde(default)]
    pub(crate) id: String,
    api: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    auth: Option<String>,
    #[serde(default)]
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) legacy_extra_headers: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) legacy_env_http_headers: BTreeMap<String, String>,
    #[serde(default)]
    query_params: BTreeMap<String, String>,
    model_discovery: Option<bool>,
    models_url: Option<String>,
    models_inherit_request_config: Option<bool>,
    include_stream_options: Option<bool>,
    #[serde(default)]
    pub(crate) models: Vec<ModelFileEntry>,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct CatalogFile {
    #[serde(flatten)]
    cache: PromptCacheOverrides,
    api: Option<String>,
    auth: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    #[serde(default)]
    pub(crate) models: Vec<ModelFileEntry>,
    #[serde(default)]
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) legacy_extra_headers: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) legacy_env_http_headers: BTreeMap<String, String>,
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
    pub(crate) providers: Vec<ProviderFile>,
}

pub(crate) struct CatalogProjection {
    // Decode errors remain warnings for catalog construction. Retain their
    // structured location separately for diagnostics when selection fails.
    pub(super) rejected: Vec<CatalogFailure>,
    pub(crate) file: CatalogFile,
    pub(super) warnings: Vec<String>,
}

pub(crate) const CONNECTION_KEYS: &[&str] = &[
    "api",
    "base_url",
    "api_key",
    "auth",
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
    let doc = ConfigDocument::parse(file_text)?;
    let mut catalog = load_provider_catalog_with_key(
        &doc,
        implicit_model_id,
        env_nonempty("TANDRIO_API_KEY").as_deref(),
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
    let doc = ConfigDocument::parse(file_text)?;
    load_process_catalog_document(&doc, cli, env, policy, selected_provider)
        .map_err(ConfigError::into_legacy_root)
}

/// Build the process catalog using an already parsed document.
pub(crate) fn load_process_catalog_document(
    doc: &ConfigDocument,
    cli: &Cli,
    env: &EnvSnapshot,
    policy: CredentialPolicy,
    selected_provider: Option<&str>,
) -> Result<ProviderCatalog, ConfigError> {
    load_catalog_for_display(doc, cli, env, policy, selected_provider)
        .map_err(super::LoadError::into_error)
}

pub(crate) fn load_catalog_for_display(
    doc: &ConfigDocument,
    cli: &Cli,
    env: &EnvSnapshot,
    policy: CredentialPolicy,
    selected_provider: Option<&str>,
) -> Result<ProviderCatalog, super::LoadError> {
    let source = doc.source();
    let has_providers = source.get("providers").is_some();
    let configured_ids = configured_provider_ids(source);
    let file_synthesizes_default = !has_providers || has_connection_key(source);
    let endpoint_override_requested = nonempty(cli.api.as_deref()).is_some()
        || nonempty(cli.base_url.as_deref()).is_some()
        || nonempty(env.base_url.as_deref()).is_some();
    let mut route_names = Vec::new();
    if !has_providers || file_synthesizes_default || endpoint_override_requested {
        route_names.push("default".to_string());
    }
    route_names.extend(configured_ids);
    let mut file = file_config_from_catalog(&doc.catalog_projection()?.file);
    file.provider = doc.top_level_text("provider").map(str::to_owned);
    file.model = doc.top_level_text("model").map(str::to_owned);
    let implicit_model_id = synthesis_model_id(cli, env, &file, &route_names);
    let mut build = load_provider_catalog_with_key_and_failures(
        doc,
        &implicit_model_id,
        env.api_key.as_deref(),
        policy,
    )?;
    apply_process_endpoint_with_doc(doc, &mut build, &file, cli, env, &implicit_model_id, policy)?;
    let rejected = resolve_catalog_cache(&mut build.catalog);
    if let Some(selected) = selected_provider {
        if let Some((_, error)) = rejected
            .into_iter()
            .find(|((provider, _), _)| provider == selected)
        {
            return Err(error.into());
        }
    }
    if build.catalog.providers.is_empty() {
        let error = catalog_empty_error_with_origin(doc, &build.catalog.warnings, &build.failures);
        return Err(super::diagnostic::catalog_error(
            doc,
            cli,
            env,
            &build.failures,
            error,
        ));
    }
    Ok(build.catalog)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn load_provider_catalog_with_key(
    doc: &ConfigDocument,
    implicit_model_id: &str,
    implicit_env_key: Option<&str>,
    policy: CredentialPolicy,
) -> Result<ProviderCatalog, ConfigError> {
    load_provider_catalog_with_key_and_failures(doc, implicit_model_id, implicit_env_key, policy)
        .map(|build| build.catalog)
}

pub(super) struct CatalogBuild {
    pub(super) catalog: ProviderCatalog,
    pub(super) failures: Vec<CatalogFailure>,
}

pub(super) fn load_provider_catalog_with_key_and_failures(
    doc: &ConfigDocument,
    implicit_model_id: &str,
    implicit_env_key: Option<&str>,
    policy: CredentialPolicy,
) -> Result<CatalogBuild, ConfigError> {
    let source = doc.source();
    let synthesize_default = source.get("providers").is_none() || has_connection_key(source);
    let projection = doc.catalog_projection()?;
    let mut failures = Vec::new();
    let mut catalog = assemble_catalog(
        projection.file.clone(),
        doc.values()?,
        synthesize_default,
        implicit_model_id,
        implicit_env_key,
        policy,
        &mut failures,
    );
    catalog.warnings.extend_from_slice(&projection.warnings);
    Ok(CatalogBuild { catalog, failures })
}

/// A bad typed field drops that provider or model.
pub(super) fn catalog_source(values: &toml::Table) -> Result<CatalogProjection, ConfigError> {
    let mut warnings = Vec::new();
    let mut table = values
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "providers" | "models"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let (legacy_extra_headers, legacy_env_http_headers) =
        collect_legacy_header_warnings(&mut table, "default", &mut warnings);
    let mut rejected = Vec::new();
    strip_bad_number(&mut table, "context_window", &mut warnings);
    strip_bad_number(&mut table, "max_completion_tokens", &mut warnings);
    strip_bad_number(&mut table, "auto_compact_threshold_percent", &mut warnings);
    let mut file = CatalogFile::deserialize(toml::Value::Table(table))
        .map_err(|_| ConfigError::InvalidToml)?;
    file.legacy_extra_headers = legacy_extra_headers;
    file.legacy_env_http_headers = legacy_env_http_headers;
    file.models = model_entries(values, "", None, &mut warnings, &mut rejected);
    file.providers = provider_entries(values.get("providers"), &mut warnings, &mut rejected);
    Ok(CatalogProjection {
        file,
        warnings,
        rejected,
    })
}

fn extract_legacy_string_map(value: toml::Value) -> BTreeMap<String, String> {
    let toml::Value::Table(table) = value else {
        return BTreeMap::new();
    };
    table
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
        .collect()
}

fn collect_legacy_header_warnings(
    table: &mut toml::map::Map<String, toml::Value>,
    route_name: &str,
    warnings: &mut Vec<String>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let extra = if let Some(val) = table.remove("extra_headers") {
        warnings.push(format!(
            "provider {route_name}: extra_headers is deprecated; use headers"
        ));
        extract_legacy_string_map(val)
    } else {
        BTreeMap::new()
    };
    let env = if let Some(val) = table.remove("env_http_headers") {
        warnings.push(format!(
            "provider {route_name}: env_http_headers is deprecated; use headers with \"$VAR\" or \"${{VAR}}\""
        ));
        extract_legacy_string_map(val)
    } else {
        BTreeMap::new()
    };
    (extra, env)
}

impl CatalogFile {
    pub(crate) fn cache_enabled(&self) -> bool {
        self.cache.prompt_cache.unwrap_or(true)
    }

    pub(crate) fn local(&self, provider_id: &str, model_id: &str) -> PromptCacheOverrides {
        let Some((provider, models, _)) = self.parsed_models_for(provider_id, model_id) else {
            return PromptCacheOverrides::default();
        };
        match models.iter().find(|model| model.id == model_id) {
            Some(model) => merge_cache_overrides(&provider, &model.prompt_cache_overrides),
            None => provider,
        }
    }

    fn named_provider(&self, provider_id: &str) -> Option<&ProviderFile> {
        self.providers
            .iter()
            .find(|provider| provider.id == provider_id)
    }

    pub(crate) fn provider_source_index(&self, provider_id: &str) -> Option<usize> {
        Some(self.named_provider(provider_id)?.source_index)
    }

    pub(crate) fn parsed_models_for(
        &self,
        provider_id: &str,
        implicit_model_id: &str,
    ) -> Option<(PromptCacheOverrides, Vec<ModelCapabilities>, usize)> {
        let (provider, raw_models, implicit) = if provider_id == "default" {
            (
                PromptCacheOverrides {
                    prompt_cache: None,
                    ..self.cache.clone()
                },
                &self.models,
                true,
            )
        } else {
            let provider = self.named_provider(provider_id)?;
            (provider.cache.clone(), &provider.models, false)
        };
        let mut warnings = Vec::new();
        let models = parse_provider_models(
            raw_models.clone(),
            provider_id,
            implicit,
            implicit,
            implicit_model_id,
            &str::to_owned,
            &mut warnings,
        );
        Some((provider, models, raw_models.len()))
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

fn provider_entries(
    value: Option<&toml::Value>,
    warnings: &mut Vec<String>,
    rejected: &mut Vec<CatalogFailure>,
) -> Vec<ProviderFile> {
    let Some(value) = value else {
        return Vec::new();
    };
    let toml::Value::Array(entries) = value else {
        warnings.push(
            "invalid provider. Use a [[providers]] table for each provider in config.toml."
                .to_string(),
        );
        return Vec::new();
    };
    let mut providers = Vec::new();
    for (source_index, entry) in entries.iter().enumerate() {
        let toml::Value::Table(source) = entry else {
            warnings.push(
                "invalid provider. Use a [[providers]] table for each provider in config.toml."
                    .to_string(),
            );
            continue;
        };
        let mut table: toml::Table = source
            .iter()
            .filter(|(key, _)| *key != "models")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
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
        let legacy_route =
            if table.contains_key("extra_headers") || table.contains_key("env_http_headers") {
                super::diagnostic::safe_id(source, route_name)
            } else {
                route_name
            };
        let (legacy_extra_headers, legacy_env_http_headers) =
            collect_legacy_header_warnings(&mut table, legacy_route, warnings);
        let mut provider = match ProviderFile::deserialize(toml::Value::Table(table)) {
            Ok(provider) => provider,
            Err(_) => {
                let (field, expected) = super::diagnostic::invalid_field::<ProviderFile>(source)
                    .unwrap_or(("id", "a non-empty string"));
                let display = super::sanitize_config_diagnostic(super::diagnostic::safe_id(
                    source, route_name,
                ));
                let message = format!("invalid provider: {display}. In config.toml under [[providers]], set {field} to {expected}.");
                warnings.push(message.clone());
                rejected.push(CatalogFailure {
                    error: ConfigError::StartupFailed(message),
                    route_name: id,
                    source_index: Some(source_index),
                    field_key: Some(field.to_owned()),
                    sub_key: None,
                    priority: 6,
                });
                continue;
            }
        };
        provider.legacy_extra_headers = legacy_extra_headers;
        provider.legacy_env_http_headers = legacy_env_http_headers;
        provider.source_index = source_index;
        provider.models =
            model_entries(source, &provider.id, Some(source_index), warnings, rejected);
        providers.push(provider);
    }
    providers
}

pub(super) fn has_connection_key(doc: &toml_edit::ImDocument<String>) -> bool {
    CONNECTION_KEYS.iter().any(|key| doc.get(key).is_some())
}

#[derive(Clone, Debug)]
pub(super) struct CatalogFailure {
    pub(super) error: ConfigError,
    pub(super) route_name: String,
    pub(super) source_index: Option<usize>,
    pub(super) field_key: Option<String>,
    pub(super) sub_key: Option<String>,
    pub(super) priority: u8,
}

fn assemble_catalog(
    file: CatalogFile,
    values: &toml::Table,
    synthesize_default: bool,
    implicit_model_id: &str,
    implicit_env_key: Option<&str>,
    policy: CredentialPolicy,
    failures: &mut Vec<CatalogFailure>,
) -> ProviderCatalog {
    let mut warnings = Vec::new();
    let default_thinking_level =
        parse_default_thinking_level(file.default_thinking_level.as_ref(), &mut warnings);
    let global_cache = file.cache.prompt_cache.unwrap_or(true);
    let mut providers = Vec::new();
    if synthesize_default {
        let parts = ProviderParts {
            route_name: "default".to_string(),
            source_index: None,
            cache: PromptCacheOverrides {
                prompt_cache: None,
                ..file.cache
            },
            implicit: true,
            api: file.api,
            base_url: file.base_url,
            api_key: file.api_key,
            api_key_env: None,
            auth: file.auth,
            headers: file.headers,
            legacy_extra_headers: file.legacy_extra_headers,
            legacy_env_http_headers: file.legacy_env_http_headers,
            query_params: file.query_params,
            model_discovery: file.model_discovery,
            models_url: file.models_url,
            models_inherit_request_config: file.models_inherit_request_config,
            include_stream_options: file.include_stream_options,
            models: file.models,
        };
        if let Some(provider) = assemble_provider(
            parts,
            "default",
            implicit_model_id,
            implicit_env_key,
            &mut warnings,
            Some(failures),
            policy,
        ) {
            providers.push(provider);
        }
    }
    let mut seen = BTreeSet::new();
    for provider in file.providers {
        let source_index = provider.source_index;
        // Only the display label is redacted. Routing, duplicate detection
        // and failure selection continue to use the configured identifier.
        let display_id = values
            .get("providers")
            .and_then(|entries| entries.get(source_index))
            .and_then(toml::Value::as_table)
            .map_or("[redacted]", |table| {
                super::diagnostic::safe_id(table, &provider.id)
            });
        let display_id = super::sanitize_config_diagnostic(display_id);
        if !accept_provider_id(
            &provider.id,
            &display_id,
            source_index,
            &mut seen,
            &mut warnings,
            failures,
        ) {
            continue;
        }
        let route_name = provider.id;
        let parts = ProviderParts {
            route_name,
            source_index: Some(source_index),
            cache: provider.cache,
            implicit: false,
            api: provider.api,
            base_url: provider.base_url,
            api_key: provider.api_key,
            api_key_env: provider.api_key_env,
            auth: provider.auth,
            headers: provider.headers,
            legacy_extra_headers: provider.legacy_extra_headers,
            legacy_env_http_headers: provider.legacy_env_http_headers,
            query_params: provider.query_params,
            model_discovery: provider.model_discovery,
            models_url: provider.models_url,
            models_inherit_request_config: provider.models_inherit_request_config,
            include_stream_options: provider.include_stream_options,
            models: provider.models,
        };
        if let Some(built) = assemble_provider(
            parts,
            &display_id,
            implicit_model_id,
            None,
            &mut warnings,
            Some(failures),
            policy,
        ) {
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

struct ProviderParts {
    cache: PromptCacheOverrides,
    route_name: String,
    source_index: Option<usize>,
    implicit: bool,
    api: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    auth: Option<String>,
    headers: BTreeMap<String, String>,
    legacy_extra_headers: BTreeMap<String, String>,
    legacy_env_http_headers: BTreeMap<String, String>,
    query_params: BTreeMap<String, String>,
    model_discovery: Option<bool>,
    models_url: Option<String>,
    models_inherit_request_config: Option<bool>,
    include_stream_options: Option<bool>,
    models: Vec<ModelFileEntry>,
}

fn accept_provider_id(
    id: &str,
    display_id: &str,
    source_index: usize,
    seen: &mut BTreeSet<String>,
    warnings: &mut Vec<String>,
    failures: &mut Vec<CatalogFailure>,
) -> bool {
    let record = |failures: &mut Vec<CatalogFailure>| {
        failures.push(CatalogFailure {
            error: ConfigError::StartupFailed(format!("no usable model for provider {display_id}. Set a unique [[providers]] id in config.toml without whitespace or slashes. The name default is reserved.")),
            route_name: id.to_string(),
            source_index: Some(source_index),
            field_key: Some("id".to_string()),
            sub_key: None,
            priority: 7,
        });
    };
    if id.is_empty() {
        warnings.push(
            "provider id is empty. Set a non-empty string id under [[providers]] in config.toml."
                .to_string(),
        );
        record(failures);
        return false;
    }
    if id.contains('/') || id.chars().any(char::is_whitespace) {
        warnings.push(format!(
            "invalid provider id: {display_id}. Use an id without whitespace or slashes."
        ));
        record(failures);
        return false;
    }
    if id == "default" {
        warnings.push(
            "provider id default is reserved. Choose another id for this [[providers]] entry."
                .to_string(),
        );
        record(failures);
        return false;
    }
    if !seen.insert(id.to_string()) {
        warnings.push(format!(
            "duplicate provider id: {display_id}. Give each [[providers]] entry a unique id."
        ));
        record(failures);
        return false;
    }
    true
}

/// Resolve the header only after the effective API (including --api) is known.
fn resolve_auth(auth: Option<&str>, api: ApiBackend) -> Result<AuthScheme, ConfigError> {
    match auth.map(str::trim) {
        None | Some("api_key") => Ok(default_auth_scheme(api)),
        Some("none") => Ok(AuthScheme::None),
        Some(_) => Err(ConfigError::BadAuth),
    }
}

fn assemble_provider(
    parts: ProviderParts,
    display_id: &str,
    implicit_model_id: &str,
    implicit_env_key: Option<&str>,
    warnings: &mut Vec<String>,
    mut failures: Option<&mut Vec<CatalogFailure>>,
    policy: CredentialPolicy,
) -> Option<ProviderDefinition> {
    let route_name = parts.route_name;
    let source_index = parts.source_index;
    let push_failure = |failures: &mut Option<&mut Vec<CatalogFailure>>,
                        error: ConfigError,
                        field_key: Option<&str>,
                        sub_key: Option<&str>,
                        priority: u8| {
        if let Some(list) = failures.as_deref_mut() {
            list.push(CatalogFailure {
                error,
                route_name: route_name.clone(),
                source_index,
                field_key: field_key.map(str::to_string),
                sub_key: sub_key.map(str::to_string),
                priority,
            });
        }
    };
    let api = match parts.api.as_deref().and_then(|raw| nonempty(Some(raw))) {
        Some(raw) => match raw.parse::<ApiBackend>() {
            Ok(api) => api,
            Err(_) => {
                let error = ConfigError::BadApi(raw);
                warnings.push(format!("provider {display_id}: {error}"));
                push_failure(&mut failures, error, Some("api"), None, 0);
                return None;
            }
        },
        None => ApiBackend::ChatCompletions,
    };
    let auth = match resolve_auth(parts.auth.as_deref(), api) {
        Ok(auth) => auth,
        Err(error) => {
            warnings.push(format!("provider {display_id}: {error}"));
            push_failure(&mut failures, error, Some("auth"), None, 1);
            return None;
        }
    };
    let base_url = match nonempty(parts.base_url.as_deref()) {
        Some(url) => {
            if validate_http_url(&url).is_err() {
                warnings.push(format!("invalid base_url: {url}"));
                push_failure(
                    &mut failures,
                    ConfigError::BadBaseUrl(url),
                    Some("base_url"),
                    None,
                    2,
                );
                return None;
            }
            url
        }
        None if parts.implicit => DEFAULT_BASE_URL.to_string(),
        None => {
            let msg = format!("missing base_url for provider {display_id}. Set base_url to an HTTP or HTTPS URL in its [[providers]] entry in config.toml.");
            warnings.push(msg.clone());
            push_failure(
                &mut failures,
                ConfigError::StartupFailed(msg),
                None,
                None,
                6,
            );
            return None;
        }
    };
    let models_url = match nonempty(parts.models_url.as_deref()) {
        Some(url) => {
            if validate_http_url(&url).is_err() {
                warnings.push(format!("invalid models_url: {url}"));
                push_failure(
                    &mut failures,
                    ConfigError::BadModelsUrl(url),
                    Some("models_url"),
                    None,
                    3,
                );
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
        warnings.push(format!(
            "missing api key for provider {display_id}. {}",
            super::schema::key_hint(&route_name)
        ));
        push_failure(
            &mut failures,
            ConfigError::MissingApiKey,
            parts.auth.as_ref().map(|_| "auth"),
            None,
            5,
        );
        return None;
    }
    let headers = match resolve_provider_headers_with_key(
        &parts.legacy_extra_headers,
        &parts.legacy_env_http_headers,
        &parts.headers,
    ) {
        Ok(headers) => headers,
        Err((field_key, bad_key, ConfigError::BadHeader(detail))) => {
            warnings.push(format!(
                "invalid header for provider {display_id}: {detail}"
            ));
            push_failure(
                &mut failures,
                ConfigError::BadHeader(detail),
                Some(field_key),
                Some(&bad_key),
                4,
            );
            return None;
        }
        Err((field_key, _, err)) => {
            warnings.push(err.to_string());
            push_failure(&mut failures, err, Some(field_key), None, 4);
            return None;
        }
    };
    collect_unsupported_command_warnings_for_platform(&headers, display_id, cfg!(unix), warnings);
    let synthesize_when_empty = parts.implicit;
    let images_when_input_omitted = parts.implicit;
    // Project only the user-supplied fragments of model warnings. Applying
    // redaction to the entire sentence can erase hints for short credentials.
    let query_params: Vec<_> = parts.query_params.into_iter().collect();
    let redactor = std::cell::OnceCell::new();
    let safe = |value: &str| {
        let redactor = redactor.get_or_init(|| {
            sampler::EndpointRedactor::from_endpoint_parts(
                api_key.as_deref(),
                &headers,
                &query_params,
                &base_url,
                api,
                models_url.as_deref(),
            )
        });
        super::sanitize_config_diagnostic(redactor.safe_identifier(value))
    };
    let warning_start = warnings.len();
    let models = parse_provider_models(
        parts.models,
        display_id,
        images_when_input_omitted,
        synthesize_when_empty,
        implicit_model_id,
        &safe,
        warnings,
    );
    if models.is_empty() {
        let route_name = display_id;
        let section = if parts.implicit {
            "[[models]]"
        } else {
            "[[providers.models]]"
        };
        let msg = match warnings.get(warning_start) {
            Some(reason) if reason.starts_with("invalid header") => format!("provider {route_name} has no valid models. Check header names and string values in {section} in config.toml."),
            Some(_) if warnings[warning_start..].iter().any(|w| w.starts_with("missing thinking_level_map")) => format!("provider {route_name} has no valid models. Set thinking_level_map in {section} in config.toml to a table of supported levels and non-empty string values."),
            _ => format!("provider {route_name} has no valid models. Add a {section} entry with a non-empty string id in config.toml."),
        };
        warnings.push(msg.clone());
        push_failure(
            &mut failures,
            ConfigError::StartupFailed(msg),
            Some("models"),
            None,
            6,
        );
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
        query_params,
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

struct LegacyEndpoint {
    api: ApiBackend,
    auth: AuthScheme,
    base_url: String,
    api_key: Option<String>,
}

pub(super) fn configured_provider_ids(doc: &toml_edit::ImDocument<String>) -> Vec<String> {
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

// Keep the original warning prefixes and payloads used by empty_catalog_error.
// Never print rejected URLs, which may contain credentials in the path or query.
pub(crate) fn catalog_warning(warning: &str) -> std::borrow::Cow<'_, str> {
    if warning.starts_with("invalid base_url: ") {
        return "invalid base_url. Set base_url to an absolute HTTP or HTTPS URL in config.toml."
            .into();
    }
    if warning.starts_with("invalid models_url: ") {
        return "invalid models_url. Set models_url to an absolute HTTP or HTTPS URL in config.toml.".into();
    }
    if warning.starts_with("invalid header for ") {
        return format!(
            "{}. Check the headers table in config.toml for valid names and string values.",
            super::sanitize_config_diagnostic(warning)
        )
        .into();
    }
    warning.into()
}

fn warning_suffix(warnings: &[String], prefix: &str) -> Option<String> {
    warnings
        .iter()
        .find_map(|warning| warning.strip_prefix(prefix).map(str::to_string))
}

pub(super) fn provider_location_origin(
    doc: &ConfigDocument,
    route_name: &str,
    source_index: Option<usize>,
    sub_path: &[&str],
) -> Option<ConfigValueOrigin> {
    if route_name == "default" {
        if sub_path.is_empty() {
            return None;
        }
        if sub_path.len() > 1 {
            return doc.first_file_origin(&[sub_path, &[sub_path[0]]]);
        }
        return doc.file_origin(sub_path);
    }
    let mut keys: Vec<String> = Vec::new();
    if let Some(idx) = source_index {
        keys.push(idx.to_string());
    }
    if !route_name.is_empty() && !keys.iter().any(|k| k == route_name) {
        keys.push(route_name.to_string());
    }
    for key in &keys {
        let mut path = vec!["providers", key.as_str()];
        path.extend_from_slice(sub_path);
        if let Some(origin) = doc.file_origin(&path) {
            return Some(origin);
        }
    }
    if sub_path.len() > 1 {
        for key in &keys {
            if let Some(origin) = doc.file_origin(&["providers", key.as_str(), sub_path[0]]) {
                return Some(origin);
            }
        }
    }
    for key in &keys {
        if let Some(origin) = doc.file_origin(&["providers", key.as_str()]) {
            return Some(origin);
        }
    }
    doc.file_origin(&["providers"])
}

pub(super) fn origin_for_catalog_failure(
    doc: &ConfigDocument,
    failure: &CatalogFailure,
) -> Option<ConfigValueOrigin> {
    if failure.route_name == "default" {
        if matches!(failure.error, ConfigError::MissingApiKey) {
            return doc.file_origin(&["auth"]).map(|file_origin| {
                ConfigValueOrigin::Merged(vec![
                    file_origin,
                    ConfigValueOrigin::Env("TANDRIO_API_KEY"),
                ])
            });
        }
        return match (failure.field_key.as_deref(), failure.sub_key.as_deref()) {
            (Some(field), Some(sub)) => doc.first_file_origin(&[&[field, sub], &[field]]),
            (Some(field), None) => doc.file_origin(&[field]),
            (None, _) => None,
        };
    }
    let sub: Vec<&str> = match (failure.field_key.as_deref(), failure.sub_key.as_deref()) {
        (Some(field), Some(sub)) => vec![field, sub],
        (Some(field), None) => vec![field],
        (None, _) => Vec::new(),
    };
    provider_location_origin(doc, &failure.route_name, failure.source_index, &sub)
}

pub(super) fn catalog_empty_error_with_origin(
    doc: &ConfigDocument,
    warnings: &[String],
    failures: &[CatalogFailure],
) -> ConfigError {
    if let Some(best) = failures.iter().min_by_key(|f| f.priority) {
        let origin = origin_for_catalog_failure(doc, best);
        return best.error.clone().with_optional_origin(origin);
    }
    empty_catalog_error(warnings).with_optional_origin(doc.file_origin(&["providers"]))
}

pub(super) fn empty_catalog_error(warnings: &[String]) -> ConfigError {
    if let Some(api) = warning_suffix(warnings, "unknown api: ") {
        return ConfigError::BadApi(api);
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
        .or_else(|| warnings.iter().find(|warning| warning.starts_with("invalid provider")).cloned())
        .unwrap_or_else(|| "no usable model. In config.toml, add a [[providers]] table and a [[providers.models]] entry with a string id.".to_string());
    ConfigError::StartupFailed(message)
}

fn file_config_from_catalog(file: &CatalogFile) -> FileConfig {
    FileConfig {
        cache: file.cache.clone(),
        api: file.api.clone(),
        auth: file.auth.clone(),
        base_url: file.base_url.clone(),
        api_key: file.api_key.clone(),
        models: file.models.clone(),
        headers: file.headers.clone(),
        legacy_extra_headers: file.legacy_extra_headers.clone(),
        legacy_env_http_headers: file.legacy_env_http_headers.clone(),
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

pub(super) fn apply_process_endpoint_with_doc(
    doc: &ConfigDocument,
    build: &mut CatalogBuild,
    file: &FileConfig,
    cli: &Cli,
    env: &EnvSnapshot,
    implicit_model_id: &str,
    policy: CredentialPolicy,
) -> Result<bool, ConfigError> {
    if doc.source().get("providers").is_some() {
        return apply_provider_endpoint_overrides(
            &mut build.catalog,
            &mut build.failures,
            file,
            cli,
            env,
            implicit_model_id,
            policy,
        );
    }
    let legacy = resolve_legacy_endpoint(doc, cli, env, file, policy)?;
    let has_default = build
        .catalog
        .providers
        .iter()
        .any(|provider| provider.route_name == "default");
    if !has_default {
        rebuild_legacy_default(
            doc,
            &mut build.catalog,
            file,
            &legacy,
            implicit_model_id,
            policy,
        )?;
    }
    align_legacy_default(doc, &mut build.catalog, &build.failures, &legacy)?;
    Ok(false)
}

fn resolve_legacy_endpoint(
    doc: &ConfigDocument,
    cli: &Cli,
    env: &EnvSnapshot,
    file: &FileConfig,
    policy: CredentialPolicy,
) -> Result<LegacyEndpoint, ConfigError> {
    let cli_api = nonempty(cli.api.as_deref());
    let api_raw = first_nonempty([cli.api.as_deref(), file.api.as_deref()]);
    let api = match api_raw {
        Some(raw) => raw.parse().map_err(|_| {
            let origin = if cli_api.is_some() {
                Some(ConfigValueOrigin::Cli("--api"))
            } else {
                doc.file_origin(&["api"])
            };
            ConfigError::BadApi(raw).with_optional_origin(origin)
        })?,
        None => ApiBackend::ChatCompletions,
    };
    let auth = resolve_auth(file.auth.as_deref(), api)
        .map_err(|err| err.with_optional_origin(doc.file_origin(&["auth"])))?;
    let cli_base = nonempty(cli.base_url.as_deref());
    let env_base = nonempty(env.base_url.as_deref());
    let base_url = first_nonempty([
        cli.base_url.as_deref(),
        env.base_url.as_deref(),
        file.base_url.as_deref(),
    ])
    .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    if validate_http_url(&base_url).is_err() {
        let origin = if cli_base.is_some() {
            Some(ConfigValueOrigin::Cli("--base-url"))
        } else if env_base.is_some() {
            Some(ConfigValueOrigin::Env("TANDRIO_BASE_URL"))
        } else {
            doc.file_origin(&["base_url"])
        };
        return Err(ConfigError::BadBaseUrl(base_url).with_optional_origin(origin));
    }
    let api_key = first_nonempty([env.api_key.as_deref(), file.api_key.as_deref()]);
    if policy.requires_credentials() && auth != AuthScheme::None && api_key.is_none() {
        let origin = doc.file_origin(&["auth"]).and_then(|file_origin| {
            merge_origins([
                Some(file_origin),
                Some(ConfigValueOrigin::Env("TANDRIO_API_KEY")),
            ])
        });
        return Err(ConfigError::MissingApiKey.with_optional_origin(origin));
    }
    let _headers = resolve_provider_headers_with_key(
        &file.legacy_extra_headers,
        &file.legacy_env_http_headers,
        &file.headers,
    )
    .map_err(|(field_key, bad_key, err)| {
        err.with_optional_origin(doc.first_file_origin(&[&[field_key, &bad_key], &[field_key]]))
    })?;
    if let Some(models_url) = file
        .models_url
        .as_deref()
        .and_then(|url| nonempty(Some(url)))
    {
        if validate_http_url(&models_url).is_err() {
            return Err(ConfigError::BadModelsUrl(models_url)
                .with_optional_origin(doc.file_origin(&["models_url"])));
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
    doc: &ConfigDocument,
    catalog: &mut ProviderCatalog,
    failures: &[CatalogFailure],
    legacy: &LegacyEndpoint,
) -> Result<(), ConfigError> {
    let Some(index) = catalog
        .providers
        .iter()
        .position(|provider| provider.route_name == "default")
    else {
        return Err(catalog_empty_error_with_origin(
            doc,
            &catalog.warnings,
            failures,
        ));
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
    doc: &ConfigDocument,
    catalog: &mut ProviderCatalog,
    file: &FileConfig,
    legacy: &LegacyEndpoint,
    implicit_model_id: &str,
    policy: CredentialPolicy,
) -> Result<(), ConfigError> {
    let parts = ProviderParts {
        route_name: "default".to_string(),
        source_index: None,
        cache: PromptCacheOverrides {
            prompt_cache: None,
            ..file.cache.clone()
        },
        implicit: true,
        api: Some(legacy.api.as_str().to_string()),
        base_url: Some(legacy.base_url.clone()),
        api_key: file.api_key.clone(),
        api_key_env: None,
        auth: file.auth.clone(),
        headers: file.headers.clone(),
        legacy_extra_headers: file.legacy_extra_headers.clone(),
        legacy_env_http_headers: file.legacy_env_http_headers.clone(),
        query_params: file.query_params.clone(),
        model_discovery: file.model_discovery,
        models_url: file.models_url.clone(),
        models_inherit_request_config: file.models_inherit_request_config,
        include_stream_options: file.include_stream_options,
        models: file.models.clone(),
    };
    let mut rebuild_warnings = Vec::new();
    let mut rebuild_failures = Vec::new();
    let built = assemble_provider(
        parts,
        "default",
        implicit_model_id,
        legacy.api_key.as_deref(),
        &mut rebuild_warnings,
        Some(&mut rebuild_failures),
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
    Err(catalog_empty_error_with_origin(
        doc,
        &rebuild_warnings,
        &rebuild_failures,
    ))
}

fn apply_provider_endpoint_overrides(
    catalog: &mut ProviderCatalog,
    failures: &mut Vec<CatalogFailure>,
    file: &FileConfig,
    cli: &Cli,
    env: &EnvSnapshot,
    implicit_model_id: &str,
    policy: CredentialPolicy,
) -> Result<bool, ConfigError> {
    let api_override = match nonempty(cli.api.as_deref()) {
        Some(raw) => {
            let api = raw.parse::<ApiBackend>().map_err(|_| {
                ConfigError::BadApi(raw).with_origin(ConfigValueOrigin::Cli("--api"))
            })?;
            Some(api)
        }
        None => None,
    };
    let cli_base = nonempty(cli.base_url.as_deref());
    let base_override = first_nonempty([cli.base_url.as_deref(), env.base_url.as_deref()]);
    if let Some(url) = base_override.as_deref() {
        if validate_http_url(url).is_err() {
            let origin = if cli_base.is_some() {
                ConfigValueOrigin::Cli("--base-url")
            } else {
                ConfigValueOrigin::Env("TANDRIO_BASE_URL")
            };
            return Err(ConfigError::BadBaseUrl(url.to_string()).with_origin(origin));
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
                provider.auth = resolve_auth(file.auth.as_deref(), api)?;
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
            catalog.warnings.push(format!(
                "missing api key for provider default. {}",
                super::schema::key_hint("default")
            ));
            failures.push(CatalogFailure {
                error: ConfigError::MissingApiKey,
                route_name: "default".to_string(),
                source_index: None,
                field_key: file.auth.as_ref().map(|_| "auth".to_string()),
                sub_key: None,
                priority: 5,
            });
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
        source_index: None,
        cache: PromptCacheOverrides {
            prompt_cache: None,
            ..file.cache.clone()
        },
        implicit: true,
        api,
        base_url: base_override.or_else(|| file.base_url.clone()),
        api_key: file.api_key.clone(),
        api_key_env: None,
        auth: file.auth.clone(),
        headers: file.headers.clone(),
        legacy_extra_headers: file.legacy_extra_headers.clone(),
        legacy_env_http_headers: file.legacy_env_http_headers.clone(),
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
        "default",
        implicit_model_id,
        env_key.as_deref(),
        &mut warnings,
        Some(failures),
        policy,
    );
    catalog.warnings = warnings;
    if let Some(provider) = built {
        catalog.providers.insert(0, provider);
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn validate_headers_with_key(
    map: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, (String, ConfigError)> {
    let mut headers: Vec<(String, String)> = Vec::with_capacity(map.len());
    for (name, value) in map {
        validate_configured_header_name(name)
            .map_err(|detail| (name.clone(), ConfigError::BadHeader(detail)))?;
        if headers
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            return Err((
                name.clone(),
                ConfigError::BadHeader(format!(
                    "duplicate header name {name:?} (case-insensitive)"
                )),
            ));
        }
        headers.push((name.clone(), value.clone()));
    }
    Ok(headers)
}

fn escape_template_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    if let Some(first) = chars.next() {
        if first == '!' {
            out.push_str("$!");
        } else if first == '$' {
            out.push_str("$$");
        } else {
            out.push(first);
        }
    }
    for ch in chars {
        if ch == '$' {
            out.push_str("$$");
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

pub(super) type HeaderPair = (String, String);
pub(super) type HeaderResolutionError = (&'static str, String, ConfigError);

pub(super) fn resolve_provider_headers_with_key(
    legacy_extra: &BTreeMap<String, String>,
    legacy_env: &BTreeMap<String, String>,
    headers: &BTreeMap<String, String>,
) -> Result<Vec<HeaderPair>, HeaderResolutionError> {
    let extra = validate_headers_with_key(legacy_extra)
        .map_err(|(k, err)| ("extra_headers", k, err))?
        .into_iter()
        .map(|(k, v)| (k, escape_template_literal(&v)))
        .collect::<Vec<_>>();
    let env = validate_headers_with_key(legacy_env)
        .map_err(|(k, err)| ("env_http_headers", k, err))?
        .into_iter()
        .filter_map(|(k, v)| {
            let trimmed = v.trim();
            is_valid_env_var_name(trimmed).then(|| (k, format!("${{{trimmed}}}")))
        })
        .collect::<Vec<_>>();
    let current = validate_headers_with_key(headers).map_err(|(k, err)| ("headers", k, err))?;
    let merged = merge_headers(&extra, &env);
    Ok(merge_headers(&merged, &current))
}

pub(super) fn collect_unsupported_command_warnings_for_platform(
    headers: &[(String, String)],
    route_name: &str,
    is_unix: bool,
    warnings: &mut Vec<String>,
) {
    if is_unix {
        return;
    }
    if headers.iter().any(|(_, value)| value.starts_with('!')) {
        let msg = format!(
            "provider {route_name}: command headers (!cmd) are not supported on this platform and will be omitted"
        );
        if !warnings.contains(&msg) {
            warnings.push(msg);
        }
    }
}

/// Validate header names by `BTreeMap` key order, rejecting protected headers
/// and case-insensitive duplicates, keeping raw string values without expanding
/// environment variables or commands.
pub(crate) fn headers_from_map(
    map: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, ConfigError> {
    validate_headers_with_key(map).map_err(|(_, err)| err)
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

#[cfg(test)]
mod tests {
    use super::super::test_support::{settings_cli, settings_env};
    use super::super::{load_config, ConfigDocument, ConfigError, EnvSnapshot};
    use super::{
        load_process_catalog, load_provider_catalog, load_provider_catalog_with_key,
        CredentialPolicy, ProviderCatalog,
    };
    use protocol::{ApiBackend, AuthScheme};

    fn expect_catalog(text: &str) -> ProviderCatalog {
        load_provider_catalog(Some(text), "gpt-5").expect("provider catalog")
    }

    #[test]
    fn auth_reload_tracks_api_override_only_on_implicit_provider() {
        let mut cli = settings_cli();
        cli.api = Some("messages".into());
        for (mode, expected) in [("api_key", AuthScheme::XApiKey), ("none", AuthScheme::None)] {
            let text = format!(
                r#"
auth = "{mode}"
[[providers]]
id = "relay"
api = "responses"
base_url = "https://relay.example/v1"
auth = "api_key"
api_key = "test"
models = [{{ id = "m" }}]
"#
            );
            let catalog = load_process_catalog(Some(&text), &cli, &settings_env()).unwrap();
            assert_eq!(catalog.providers.len(), 2);
            assert_eq!(catalog.providers[0].route_name, "default");
            assert_eq!(catalog.providers[0].auth, expected);
            assert_eq!(catalog.providers[1].auth, AuthScheme::Bearer);
        }
    }

    #[test]
    fn provider_catalog_without_models_array_synthesizes_startup_model() {
        let catalog = load_provider_catalog(Some("auth = \"none\"\n"), "gpt-5.1").unwrap();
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
            vec![
                "provider id default is reserved. Choose another id for this [[providers]] entry."
                    .to_string()
            ]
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
            .any(|warning| warning == "missing thinking_level_map. Map at least one thinking level to a non-empty string for this reasoning model."));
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
        let doc = ConfigDocument::parse(Some(
            r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1"

[[providers.models]]
id = "gpt-5"
"#,
        ))
        .unwrap();
        let catalog = load_provider_catalog_with_key(
            &doc,
            "gpt-5",
            Some("env-secret"),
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
    fn provider_catalog_tandrio_api_key_fills_implicit_default() {
        let doc = ConfigDocument::parse(None).unwrap();
        let catalog = load_provider_catalog_with_key(
            &doc,
            "gpt-5",
            Some("env-secret"),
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
            vec![
                "duplicate provider id: openai. Give each [[providers]] entry a unique id."
                    .to_string()
            ]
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
            vec!["duplicate model id: openai/gpt-5. Give each model a unique id within its provider.".to_string()]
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
        assert!(catalog.warnings.iter().any(
            |warning| warning == "unknown input: audio. Use text or image in the input array."
        ));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown thinking level: turbo. Use a supported level such as low, medium or high."));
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
        assert!(catalog.warnings.iter().any(|warning| warning
            == "empty thinking level: high. Map this level to a non-empty string."));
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
        assert!(catalog.warnings.iter().any(|warning| warning
            == "thinking_level not in map: max. Choose a key from thinking_level_map."));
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
auth = "none"
"#,
        );
        assert_eq!(
            catalog.default_thinking_level,
            protocol::ThinkingLevel::Medium
        );
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "unknown default_thinking_level: x-high. Choose a supported level such as low, medium or high."));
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
        assert!(catalog.warnings.iter().any(|warning| warning
            == "thinking_level_map ignored. Remove the map or enable reasoning for this model."));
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
api_key = "fixture-credential"

[[providers.models]]
id = "broken"
context_window = "huge"

[[providers.models]]
id = "kept"

[[providers]]
id = "ok"
base_url = "https://ok.example/v1"
api_key = "fixture-credential"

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
            .any(|warning| warning == "invalid model: bad/broken. In config.toml under [[providers.models]], set context_window to a positive integer."));
    }

    #[test]
    fn catalog_warnings_redact_environment_credentials_and_invalid_api_values() {
        with_provider_catalog_env("TANDRIO_WARNING_TEST_KEY", "private-canary", || {
            let models = expect_catalog(
                r#"
[[providers]]
id = "relay"
api_key_env = "TANDRIO_WARNING_TEST_KEY"
base_url = "https://example.invalid"
[[providers.models]]
id = "private-canary"
[[providers.models]]
id = "private-canary"
input = ["private-canary"]
[[providers.models]]
id = "other-private-canary"
headers = { "bad name" = "value" }
"#,
            );
            assert_eq!(models.providers[0].models[0].id, "private-canary");
            for kind in [
                "duplicate model id",
                "invalid header for model",
                "unknown input",
            ] {
                assert!(models
                    .warnings
                    .iter()
                    .any(|w| w.contains(kind) && w.contains("[redacted]")));
            }
            assert!(models
                .warnings
                .iter()
                .all(|w| !w.contains("private-canary")));
            let legacy = expect_catalog("[[providers]]\nid='private-canary'\nenv_http_headers={Authorization='TANDRIO_WARNING_TEST_KEY'}\nauth='bad'\n");
            assert!(legacy
                .warnings
                .iter()
                .all(|warning| !warning.contains("private-canary")));
            for setting in [
                "auth='bad'",
                "api_key='inline-key'",
                "api='private-canary'",
                "extra_headers={X='value'}",
                "headers={'bad name'='value'}",
                "[[providers.models]]\nid='broken'\ncontext_window='oops'",
            ] {
                let catalog = expect_catalog(&format!(
                    "[[providers]]\nid='private-canary'\napi_key_env='TANDRIO_WARNING_TEST_KEY'\nbase_url='https://example.invalid'\n{setting}\n[[providers]]\nid='ok'\nbase_url='https://example.invalid'\nauth='none'\n[[providers.models]]\nid='m'\n"
                ));
                assert_eq!(catalog.providers.len(), 1);
                assert_eq!(catalog.providers[0].route_name, "ok");
                assert!(catalog.warnings.iter().any(|w| w.contains("[redacted]")));
                for warning in &catalog.warnings {
                    assert!(!warning.contains("private-canary"), "{warning}");
                    assert!(!super::catalog_warning(warning).contains("private-canary"));
                }
            }
        });
    }

    #[test]
    fn invalid_model_diagnostic_hides_identifiers_matching_credentials() {
        let catalog = expect_catalog(
            r#"
[[providers]]
id = "relay"
base_url = "https://example.invalid"
api_key = "private-canary"
[[providers.models]]
id = "prefix-private-canary"
context_window = "huge"
[[providers.models]]
id = "kept"
"#,
        );
        assert!(catalog
            .warnings
            .iter()
            .all(|w| !w.contains("private-canary")));
        assert!(catalog.warnings.iter().any(
            |w| w.contains("[redacted]") && w.contains("context_window to a positive integer")
        ));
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
auth = "none"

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
            .any(|warning| warning == "provider id is empty. Set a non-empty string id under [[providers]] in config.toml."));
        assert!(catalog.warnings.iter().any(|warning| warning
            == "invalid provider id: a/b. Use an id without whitespace or slashes."));
        assert!(catalog.warnings.iter().any(|warning| warning
            == "invalid provider id: has space. Use an id without whitespace or slashes."));
        assert!(catalog
            .warnings
            .iter()
            .any(|warning| warning == "provider bad-api: unknown api. Set api to chat_completions, responses or messages."));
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
            .any(|warning| warning == "empty model id. Set a non-empty string id for the model."));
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
            .any(|warning| warning == "provider openai: unknown api. Set api to chat_completions, responses or messages."));
    }

    #[test]
    fn provider_catalog_implicit_omitted_input_accepts_images() {
        let catalog = expect_catalog(
            r#"
auth = "none"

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
auth = "none"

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
auth = "none"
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
            "provider default: extra_headers is deprecated; use headers",
            "provider default: env_http_headers is deprecated; use headers with \"$VAR\" or \"${VAR}\"",
            "provider relay: extra_headers is deprecated; use headers",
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

    #[test]
    fn non_unix_command_headers_emit_load_warning() {
        let mut warnings = Vec::new();
        super::collect_unsupported_command_warnings_for_platform(
            &[("x-dyn".to_string(), "!pass show tok".to_string())],
            "relay",
            false,
            &mut warnings,
        );
        super::collect_unsupported_command_warnings_for_platform(
            &[("x-other".to_string(), "!other cmd".to_string())],
            "relay",
            false,
            &mut warnings,
        );
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings,
            vec!["provider relay: command headers (!cmd) are not supported on this platform and will be omitted"]
        );

        let mut unix_warnings = Vec::new();
        super::collect_unsupported_command_warnings_for_platform(
            &[("x-dyn".to_string(), "!pass show tok".to_string())],
            "relay",
            true,
            &mut unix_warnings,
        );
        assert!(unix_warnings.is_empty());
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
}
