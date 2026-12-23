use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use protocol::{clamp_thinking_level, PromptCacheOverrides, PromptCachePolicy, ThinkingLevel};
use sampler::{DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS};
use serde::Deserialize;

use crate::cli::Cli;

use super::env::{first_nonempty, nonempty};
use super::providers::{configured_provider_ids, provider_location_origin};
use super::schema::{merge_origins, parse_file, FileConfig};
use super::{
    headers_from_map, ConfigDocument, ConfigError, ConfigValueOrigin, EnvSnapshot, ProviderCatalog,
};

pub(crate) const DEFAULT_MODEL: &str = "gpt-5";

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

pub use protocol::ModelTokenError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub route_name: String,
    pub model: ModelCapabilities,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct ModelFileEntry {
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

/// Load `[[models]]` from `path`. Missing file or empty catalog → `current_model`.
pub fn load_model_catalog(path: &Path, current_model: &str) -> Result<ModelCatalogLoad, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(fallback_model_catalog(current_model));
        }
        Err(err) => return Err(err.to_string()),
    };
    let doc = ConfigDocument::parse_with_path(Some(&raw), Some(path))
        .map_err(|err| err.startup_diagnostic().format_single_line())?;
    let file = parse_file(&doc).map_err(|err| err.startup_diagnostic().format_single_line())?;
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
                warnings.push(format!(
                    "duplicate model id: {id}. Give each model a unique id within its provider."
                ));
            }
            *existing = entry;
        } else {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return Err("no valid model ids. Set a non-empty string id in each [[models]] entry in config.toml.".into());
    }
    Ok(ModelCatalogLoad { entries, warnings })
}

pub(super) fn model_entries(
    source: &toml::Table,
    provider_id: &str,
    source_index: Option<usize>,
    warnings: &mut Vec<String>,
    rejected: &mut Vec<super::providers::CatalogFailure>,
) -> Vec<ModelFileEntry> {
    let Some(value) = source.get("models") else {
        return Vec::new();
    };
    let section = if source_index.is_none() {
        "[[models]]"
    } else {
        "[[providers.models]]"
    };
    let mut reject = |entry: Option<&toml::Value>, index: Option<usize>| {
        let table = entry.and_then(toml::Value::as_table);
        let id = table
            .and_then(|t| t.get("id"))
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        let label = if provider_id.is_empty() {
            id.to_owned()
        } else {
            format!("{provider_id}/{id}")
        };
        let label = super::diagnostic::safe_id(source, label.trim_end_matches('/'));
        let label = table.map_or(label, |model| super::diagnostic::safe_id(model, label));
        let label = super::sanitize_config_diagnostic(label);
        let hint = match table.and_then(super::diagnostic::invalid_field::<ModelFileEntry>) {
            Some((field, expected)) => {
                format!("In config.toml under {section}, set {field} to {expected}.")
            }
            None => format!("Use a {section} table with a non-empty string id in config.toml."),
        };
        let message = format!("invalid model: {label}. {hint}");
        warnings.push(message.clone());
        rejected.push(super::providers::CatalogFailure {
            error: ConfigError::StartupFailed(message),
            route_name: if source_index.is_none() {
                "default".into()
            } else {
                provider_id.to_owned()
            },
            source_index,
            field_key: Some("models".into()),
            sub_key: index.map(|i| i.to_string()),
            priority: 6,
        });
    };
    let Some(entries) = value.as_array() else {
        reject(None, None);
        return Vec::new();
    };
    let mut models = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match ModelFileEntry::deserialize(entry.clone()) {
            Ok(model) => models.push(model),
            Err(_) => reject(Some(entry), Some(index)),
        }
    }
    models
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

pub(crate) fn parse_provider_models(
    models: Vec<ModelFileEntry>,
    provider_id: &str,
    images_when_input_omitted: bool,
    synthesize_when_empty: bool,
    implicit_model_id: &str,
    safe: &dyn Fn(&str) -> String,
    warnings: &mut Vec<String>,
) -> Vec<ModelCapabilities> {
    if models.is_empty() && synthesize_when_empty {
        return vec![synthetic_model(implicit_model_id)];
    }
    let mut entries: Vec<ModelCapabilities> = Vec::new();
    let mut warned = BTreeSet::new();
    for model in models {
        let Some(built) = model_from_entry(
            provider_id,
            model,
            images_when_input_omitted,
            safe,
            warnings,
        ) else {
            continue;
        };
        if let Some(existing) = entries.iter_mut().find(|item| item.id == built.id) {
            if warned.insert(built.id.clone()) {
                warnings.push(format!("duplicate model id: {provider_id}/{}. Give each model a unique id within its provider.", safe(&built.id)));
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

pub(super) fn model_from_entry(
    provider_id: &str,
    model: ModelFileEntry,
    images_when_input_omitted: bool,
    safe: &dyn Fn(&str) -> String,
    warnings: &mut Vec<String>,
) -> Option<ModelCapabilities> {
    let Some(id) = nonempty(Some(&model.id)) else {
        warnings.push("empty model id. Set a non-empty string id for the model.".to_string());
        return None;
    };
    let headers = match headers_from_map(&model.headers) {
        Ok(headers) => headers,
        Err(ConfigError::BadHeader(detail)) => {
            warnings.push(format!(
                "invalid header for model {provider_id}/{}: {detail}",
                safe(&id)
            ));
            return None;
        }
        Err(err) => {
            warnings.push(err.to_string());
            return None;
        }
    };
    let warning_route = if provider_id.is_empty() {
        "default"
    } else {
        provider_id
    };
    super::providers::collect_unsupported_command_warnings_for_platform(
        &headers,
        warning_route,
        cfg!(unix),
        warnings,
    );
    let name = model
        .name
        .as_deref()
        .and_then(|name| nonempty(Some(name)))
        .unwrap_or_else(|| id.clone());
    let accepts_images = accepts_images(
        model.input.as_deref(),
        images_when_input_omitted,
        safe,
        warnings,
    );
    let map_was_present = model.thinking_level_map.is_some();
    let mut thinking_map = parse_thinking_map(model.thinking_level_map.as_ref(), safe, warnings);
    if !model.reasoning {
        if map_was_present {
            warnings.push(
                "thinking_level_map ignored. Remove the map or enable reasoning for this model."
                    .to_string(),
            );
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
        warnings.push("missing thinking_level_map. Map at least one thinking level to a non-empty string for this reasoning model.".to_string());
        return None;
    }
    let startup_thinking = startup_thinking(
        model.thinking_level.as_deref(),
        &thinking_map,
        safe,
        warnings,
    );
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
    safe: &dyn Fn(&str) -> String,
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
        warnings.push(format!(
            "unknown input: {}. Use text or image in the input array.",
            safe(token)
        ));
    }
    images
}

fn parse_thinking_map(
    raw: Option<&BTreeMap<String, String>>,
    safe: &dyn Fn(&str) -> String,
    warnings: &mut Vec<String>,
) -> BTreeMap<ThinkingLevel, String> {
    let mut map = BTreeMap::new();
    let Some(raw) = raw else {
        return map;
    };
    for (key, value) in raw {
        let Some(level) = ThinkingLevel::parse(key) else {
            warnings.push(format!(
                "unknown thinking level: {}. Use a supported level such as low, medium or high.",
                safe(key)
            ));
            continue;
        };
        if value.is_empty() {
            warnings.push(format!(
                "empty thinking level: {}. Map this level to a non-empty string.",
                safe(key)
            ));
            continue;
        }
        map.insert(level, value.clone());
    }
    map
}

fn startup_thinking(
    raw: Option<&str>,
    map: &BTreeMap<ThinkingLevel, String>,
    safe: &dyn Fn(&str) -> String,
    warnings: &mut Vec<String>,
) -> Option<ThinkingLevel> {
    let raw = raw.and_then(|value| nonempty(Some(value)))?;
    match ThinkingLevel::parse(&raw) {
        Some(level) if map.contains_key(&level) => Some(level),
        _ => {
            warnings.push(format!(
                "thinking_level not in map: {}. Choose a key from thinking_level_map.",
                safe(&raw)
            ));
            None
        }
    }
}

pub(super) fn parse_default_thinking_level(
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
    warnings.push(format!("unknown default_thinking_level: {shown}. Choose a supported level such as low, medium or high."));
    ThinkingLevel::Medium
}

/// Resolve `token` against `catalog`. A provider prefix wins and does not fall through.
pub fn resolve_model_token(
    catalog: &ProviderCatalog,
    token: &str,
) -> Result<ResolvedModel, ModelTokenError> {
    let (provider, model) = protocol::resolve_model_identity(
        token,
        catalog.providers.iter().map(|p| p.route_name.as_str()),
        catalog.providers.iter().flat_map(|p| {
            p.models
                .iter()
                .map(move |model| (p.route_name.as_str(), model.id.as_str(), (p, model)))
        }),
    )?;
    Ok(ResolvedModel {
        route_name: provider.route_name.clone(),
        model: model.clone(),
    })
}

/// Resolve `token` against `catalog`, breaking bare-ID ambiguity in favor of `parent_provider`.
pub fn resolve_model_token_preferring_provider(
    catalog: &ProviderCatalog,
    parent_provider: Option<&str>,
    token: &str,
) -> Result<ResolvedModel, ModelTokenError> {
    match resolve_model_token(catalog, token) {
        Err(ModelTokenError::Ambiguous {
            token: tok,
            choices,
        }) => {
            if let Some(provider_id) = parent_provider.map(str::trim).filter(|p| !p.is_empty()) {
                let mut matching = catalog
                    .providers
                    .iter()
                    .filter(|p| p.route_name == provider_id)
                    .flat_map(|p| p.models.iter().filter(|m| m.id == tok).map(move |m| (p, m)));
                if let (Some((provider, model)), None) = (matching.next(), matching.next()) {
                    return Ok(ResolvedModel {
                        route_name: provider.route_name.clone(),
                        model: model.clone(),
                    });
                }
            }
            Err(ModelTokenError::Ambiguous {
                token: tok,
                choices,
            })
        }
        other => other,
    }
}

pub(super) struct StartupWindows {
    pub(super) context_window: u64,
    pub(super) context_window_overridden: bool,
    pub(super) max_completion_tokens: u32,
    pub(super) max_completion_tokens_overridden: bool,
}

fn bare_model_id(token: &str, route_names: &[String]) -> String {
    if let Some((prefix, rest)) = token.split_once('/') {
        if route_names.iter().any(|name| name == prefix) {
            return rest.to_string();
        }
    }
    token.to_string()
}

pub(super) fn synthesis_model_id(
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

pub(super) fn startup_thinking_level(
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

pub(super) fn startup_windows(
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

pub(super) fn resolve_startup(
    doc: &ConfigDocument,
    catalog: &ProviderCatalog,
    cli: &Cli,
    env: &EnvSnapshot,
    file: &FileConfig,
    configured_ids: &[String],
    implicit_model_id: &str,
) -> Result<ResolvedModel, ConfigError> {
    if let Some(token) = first_nonempty([cli.model.as_deref(), env.model.as_deref()]) {
        let primary = if nonempty(cli.model.as_deref()).is_some() {
            ConfigValueOrigin::Cli("--model")
        } else {
            ConfigValueOrigin::Env("TANDRIO_MODEL")
        };
        return resolve_startup_token(catalog, &token, configured_ids).map_err(|err| {
            let origin = merge_origins([Some(primary), doc.file_origin(&["providers"])]);
            err.with_optional_origin(origin)
        });
    }
    resolve_file_startup(
        doc,
        catalog,
        nonempty(file.provider.as_deref()),
        nonempty(file.model.as_deref()),
        configured_ids,
        implicit_model_id,
    )
}

impl ConfigDocument {
    /// Resolve the persisted choice without a session's temporary model override.
    pub(crate) fn startup_model(
        &self,
        catalog: &ProviderCatalog,
    ) -> Result<ResolvedModel, ConfigError> {
        resolve_file_startup(
            self,
            catalog,
            self.top_level_text("provider").map(str::to_owned),
            self.top_level_text("model").map(str::to_owned),
            &configured_provider_ids(self.source()),
            DEFAULT_MODEL,
        )
    }
}

fn resolve_file_startup(
    doc: &ConfigDocument,
    catalog: &ProviderCatalog,
    provider_key: Option<String>,
    model_key: Option<String>,
    configured_ids: &[String],
    implicit_model_id: &str,
) -> Result<ResolvedModel, ConfigError> {
    match (provider_key, model_key) {
        (Some(provider), Some(model)) => {
            select_model_in_provider(catalog, &provider, &model, provider == "default").map_err(
                |err| {
                    let origin = if catalog.providers.iter().any(|p| p.route_name == provider) {
                        let source_index = doc
                            .catalog_projection()
                            .ok()
                            .and_then(|proj| proj.file.provider_source_index(&provider));
                        let list_origin =
                            provider_location_origin(doc, &provider, source_index, &["models"])
                                .or_else(|| doc.file_origin(&["providers"]));
                        merge_origins([doc.file_origin(&["model"]), list_origin])
                    } else {
                        merge_origins([
                            doc.file_origin(&["provider"]),
                            doc.file_origin(&["providers"]),
                        ])
                        .or_else(|| doc.file_origin(&["model"]))
                    };
                    err.with_optional_origin(origin)
                },
            )
        }
        (Some(provider), None) => select_first_model(catalog, &provider).map_err(|err| {
            err.with_optional_origin(merge_origins([
                doc.file_origin(&["provider"]),
                doc.file_origin(&["providers"]),
            ]))
        }),
        (None, Some(model)) => {
            resolve_startup_token(catalog, &model, configured_ids).map_err(|err| {
                err.with_optional_origin(merge_origins([
                    doc.file_origin(&["model"]),
                    doc.file_origin(&["providers"]),
                ]))
            })
        }
        (None, None) => select_unspecified(catalog, implicit_model_id)
            .map_err(|err| err.with_optional_origin(doc.file_origin(&["providers"]))),
    }
}

#[cfg(test)]
mod tests {
    use super::super::schema::FileConfig;
    use super::super::test_support::settings_cli;
    use super::super::{
        load_config, load_process_catalog, ConfigError, EnvSnapshot, ProviderCatalog,
        ProviderDefinition,
    };
    use super::{
        model_catalog_from_file, model_from_entry, resolve_model_token,
        resolve_model_token_preferring_provider, synthetic_model, ModelTokenError,
    };
    use protocol::{ApiBackend, AuthScheme, ThinkingLevel};
    use sampler::{DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS};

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
        let caps = model_from_entry(
            "default",
            file.models[0].clone(),
            true,
            &str::to_owned,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(caps.parallel_tool_calls, Some(false));
        let caps_default = model_from_entry(
            "default",
            file.models[2].clone(),
            true,
            &str::to_owned,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(caps_default.parallel_tool_calls, None);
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
auth = "api_key"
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
        assert_eq!(cfg.auth, AuthScheme::XApiKey);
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
        assert_eq!(err.to_string(), "unknown model: gone/m. Check the provider and model IDs in config.toml or pass --model provider/model.");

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
        assert_eq!(err.to_string(), "unknown model: gone. Check the provider and model IDs in config.toml or pass --model provider/model.");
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
auth = "none"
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
auth = "none"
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
            "ambiguous model: shared (a/shared, b/shared). Pass --model with one of these provider/model pairs."
        );
    }

    #[test]
    fn resolve_model_token_prefix_split_synthesizes_bare_id() {
        let cfg = load_config(
            &settings_cli(),
            &EnvSnapshot::default(),
            Some(
                r#"
auth = "none"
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
auth = "none"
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
            .any(|warning| warning.contains("provider default: unknown api. Set api to")));
    }

    #[test]
    fn resolve_model_token_preferring_provider_prefers_parent_and_lists_candidates() {
        let catalog = token_catalog(vec![
            token_provider("a", &["shared", "only-a"]),
            token_provider("b", &["shared", "only-b"]),
        ]);
        let preferred =
            resolve_model_token_preferring_provider(&catalog, Some("b"), "shared").unwrap();
        assert_eq!(preferred.route_name, "b");
        assert_eq!(preferred.model.id, "shared");

        let explicit =
            resolve_model_token_preferring_provider(&catalog, Some("b"), "a/shared").unwrap();
        assert_eq!(explicit.route_name, "a");
        assert_eq!(explicit.model.id, "shared");

        let ambiguous =
            resolve_model_token_preferring_provider(&catalog, Some("c"), "shared").unwrap_err();
        assert_eq!(
            ambiguous,
            ModelTokenError::Ambiguous {
                token: "shared".to_string(),
                choices: vec!["a/shared".to_string(), "b/shared".to_string()],
            }
        );

        let no_parent =
            resolve_model_token_preferring_provider(&catalog, None, "shared").unwrap_err();
        assert!(matches!(no_parent, ModelTokenError::Ambiguous { .. }));
    }
}
