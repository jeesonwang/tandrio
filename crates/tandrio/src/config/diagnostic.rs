//! User diagnostics from a single configuration snapshot. Neither provider
//! selection nor the public ConfigError depends on the display message.
use std::fmt;

use super::env::first_nonempty;
use super::providers::{origin_for_catalog_failure, CatalogFailure};
use super::{schema, Cli, ConfigDocument, ConfigError, EnvSnapshot, StartupConfigDiagnostic};

#[derive(Debug)]
pub(crate) struct LoadError {
    error: ConfigError,
    display: Option<Box<StartupConfigDiagnostic>>,
}

impl From<ConfigError> for LoadError {
    fn from(error: ConfigError) -> Self {
        Self {
            error,
            display: None,
        }
    }
}

impl LoadError {
    pub(super) fn into_error(self) -> ConfigError {
        self.error
    }

    pub(crate) fn emit(self, stderr: &mut impl std::io::Write) {
        let diagnostic = self
            .display
            .map_or_else(|| self.error.startup_diagnostic(), |d| *d);
        schema::emit_diagnostic(&self.error, false, diagnostic, stderr);
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Keep the action visible in one-line /model and settings notices.
        // The CLI emitter retains the complete source path.
        let fallback;
        let diagnostic = match &self.display {
            Some(display) => display.as_ref(),
            None => {
                fallback = self.error.startup_diagnostic();
                &fallback
            }
        };
        if let Some(super::ConfigValueOrigin::File(loc)) = &diagnostic.origin {
            return write!(
                f,
                "config.toml:{}:{}: {}",
                loc.line, loc.column, diagnostic.message
            );
        }
        f.write_str(&diagnostic.format_single_line())
    }
}

pub(super) fn catalog_error(
    doc: &ConfigDocument,
    cli: &Cli,
    env: &EnvSnapshot,
    failures: &[CatalogFailure],
    error: ConfigError,
) -> LoadError {
    let override_token = first_nonempty([cli.model.as_deref(), env.model.as_deref()]);
    let file_provider = if override_token.is_none() {
        doc.top_level_text("provider")
    } else {
        None
    };
    let token = override_token
        .as_deref()
        .or_else(|| doc.top_level_text("model"));
    let (requested, model) = match (file_provider, token) {
        (Some(id), model) => (Some(id), model),
        (None, Some(token)) => match token.split_once('/') {
            Some((id, model)) => (Some(id), Some(model)),
            None => (None, Some(token)),
        },
        _ => (None, None),
    };
    let rejected = doc
        .catalog_projection()
        .ok()
        .map_or(&[][..], |p| &p.rejected);
    let unknown_model = matches!(error.root(), ConfigError::UnknownModel(_));
    let matches_model =
        |f: &CatalogFailure| model.is_none() || f.sub_key.is_none() || model_id(doc, f) == model;
    let selected = requested.and_then(|id| {
        failures
            .iter()
            .filter(|f| f.route_name == id)
            .min_by_key(|f| f.priority)
            .or_else(|| {
                rejected
                    .iter()
                    .find(|f| f.route_name == id && matches_model(f))
            })
    });
    let fallback = || {
        failures
            .iter()
            .min_by_key(|f| f.priority)
            .or_else(|| rejected.iter().find(|f| matches_model(f)))
    };
    let failure = if unknown_model {
        selected
    } else {
        selected.or_else(fallback)
    };
    // A provider-level failure (credentials, URL, etc.) takes precedence.
    // For a model failure, use only the requested entry's diagnostic. A
    // sibling's decode error cannot explain why the selected model failed.
    let selected_model = if failure.is_none_or(|f| f.field_key.as_deref() == Some("models")) {
        requested
            .zip(model)
            .and_then(|(route, id)| rejected_model(doc, route, id))
    } else {
        None
    };
    let Some(mut failure) = selected_model.as_ref().or(failure) else {
        return error.into();
    };
    // A type error can leave a provider with no usable models. The original
    // decode failure is more informative than the aggregate catalog warning.
    if failure.field_key.as_deref() == Some("models") && failure.sub_key.is_none() {
        failure = rejected
            .iter()
            .find(|f| f.source_index == failure.source_index && matches_model(f))
            .unwrap_or(failure);
    }
    let mut display = error.startup_diagnostic();
    display.origin = origin_for_catalog_failure(doc, failure).or(display.origin);
    let route = failure
        .source_index
        .and_then(|index| doc.values().ok()?.get("providers")?.get(index)?.as_table())
        .map_or(failure.route_name.as_str(), |table| {
            safe_id(table, &failure.route_name)
        });
    display.message = match &failure.error {
        ConfigError::MissingApiKey => schema::missing_key_message(route),
        ConfigError::StartupFailed(message) => schema::sanitize_config_diagnostic(message),
        other => schema::sanitize_config_diagnostic(&format!("provider {route}: {other}")),
    };
    LoadError {
        error,
        display: Some(Box::new(display)),
    }
}

fn model_id<'a>(doc: &'a ConfigDocument, failure: &CatalogFailure) -> Option<&'a str> {
    let values = doc.values().ok()?;
    let provider = match failure.source_index {
        Some(index) => values.get("providers")?.get(index)?.as_table()?,
        None => values,
    };
    let index = failure.sub_key.as_deref()?.parse::<usize>().ok()?;
    provider
        .get("models")?
        .get(index)?
        .get("id")?
        .as_str()
        .map(str::trim)
}

// A well-typed entry may still fail model validation. Reuse the same pure
// validation on the failed selection, without rebuilding or changing the catalog.
fn rejected_model(doc: &ConfigDocument, route: &str, id: &str) -> Option<CatalogFailure> {
    use serde::Deserialize;
    let source_index = doc
        .catalog_projection()
        .ok()?
        .file
        .provider_source_index(route)?;
    let provider = doc
        .values()
        .ok()?
        .get("providers")?
        .get(source_index)?
        .as_table()?;
    let (index, entry) = provider
        .get("models")?
        .as_array()?
        .iter()
        .enumerate()
        .find(|(_, entry)| {
            entry.get("id").and_then(toml::Value::as_str).map(str::trim) == Some(id)
        })?;
    let model = super::models::ModelFileEntry::deserialize(entry.clone()).ok()?;
    let mut warnings = Vec::new();
    if super::models::model_from_entry(route, model, false, &str::to_owned, &mut warnings).is_some()
    {
        return None;
    }
    let hint = match warnings.last()?.as_str() {
        reason if reason.starts_with("missing thinking_level_map") => {
            "Set thinking_level_map to a table of supported levels and non-empty string values"
        }
        reason if reason.starts_with("invalid header") => "Check header names and string values",
        _ => return None,
    };
    let label = format!("{route}/{id}");
    let label = safe_id(entry.as_table()?, safe_id(provider, &label));
    Some(CatalogFailure {
        error: ConfigError::StartupFailed(format!(
            "invalid model: {label}. {hint} in [[providers.models]] in config.toml."
        )),
        route_name: route.to_owned(),
        source_index: Some(source_index),
        field_key: Some("models".into()),
        sub_key: Some(index.to_string()),
        priority: 6,
    })
}

/// Catalog entries have no execution binding. Only inspect configured
/// credentials and never execute a dynamic header for a diagnostic.
pub(super) fn safe_id<'a>(table: &toml::Table, id: &'a str) -> &'a str {
    let text = |key: &str| table.get(key).and_then(toml::Value::as_str);
    let env_value = |name: &str| {
        let name = name.trim();
        if name.is_empty() || name.contains(['=', '\0']) {
            return None;
        }
        super::env::env_nonempty(name)
    };
    let mut redactor = sampler::EndpointRedactor::from_endpoint_parts(
        text("api_key").filter(|s| !s.trim().is_empty()),
        &[],
        &[],
        text("base_url").unwrap_or_default(),
        protocol::ApiBackend::ChatCompletions,
        text("models_url"),
    );
    // Legacy env_http_headers contains variable names, not commands or
    // templates. A missing variable should not obscure an unrelated id.
    let env_values = text("api_key_env")
        .into_iter()
        .chain(
            table
                .get("env_http_headers")
                .and_then(toml::Value::as_table)
                .into_iter()
                .flat_map(|headers| headers.values().filter_map(toml::Value::as_str)),
        )
        .filter_map(env_value)
        .map(|value| (String::new(), value))
        .collect::<Vec<_>>();
    redactor.add_header_values(&env_values);
    for field in ["headers", "extra_headers", "query_params"] {
        if let Some(values) = table.get(field).and_then(toml::Value::as_table) {
            let pairs = values
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect::<Vec<_>>();
            if field == "headers"
                && pairs
                    .iter()
                    .any(|(_, v)| v.starts_with('!') || v.contains('$'))
            {
                return "[redacted]";
            }
            redactor.add_header_values(&pairs);
        }
    }
    redactor.safe_identifier(id)
}

/// Ask the same deserializer about individual fields only on a rejected entry.
/// Flattened cache fields don't carry a path in serde's error. Never include
/// the rejected value or any user-defined header names in the result.
pub(super) fn invalid_field<T: serde::de::DeserializeOwned>(
    table: &toml::Table,
) -> Option<(&str, &'static str)> {
    table.iter().find_map(|(key, value)| {
        let expected = match key.as_str() {
            "id"
            | "name"
            | "api"
            | "base_url"
            | "models_url"
            | "api_key"
            | "api_key_env"
            | "auth"
            | "thinking_level"
            | "prompt_cache_key"
            | "prompt_cache_session_header" => "a string",
            "model_discovery"
            | "models_inherit_request_config"
            | "include_stream_options"
            | "reasoning"
            | "parallel_tool_calls"
            | "prompt_cache"
            | "shared_prompt_cache"
            | "supports_prompt_cache_key"
            | "allow_compaction_tool_omission"
            | "supports_prompt_cache_breakpoints" => "true or false",
            "prompt_cache_mode" => "a string (implicit or explicit)",
            "prompt_cache_ttl" => "a string (30m or 12h)",
            "prompt_cache_breakpoint" => "a string (auto or none)",
            "headers" | "query_params" | "thinking_level_map" => "a table of string values",
            "context_window" | "max_completion_tokens" => "a positive integer",
            "input" => "an array of strings (text or image)",
            _ => return None,
        };
        let field = toml::Table::from_iter([(key.clone(), value.clone())]);
        T::deserialize(toml::Value::Table(field))
            .is_err()
            .then_some((key.as_str(), expected))
    })
}
