use super::ProviderCatalog;

struct SmallModelFileConfig {
    provider: String,
    model: String,
}

pub(super) fn sanitize_small_model_warning_ident(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("aiza")
        || lower.starts_with("bearer ")
        || (lower.contains("://") && lower.contains('@'))
    {
        return "[redacted]".to_string();
    }
    let mut cleaned = String::new();
    for ch in trimmed.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
        if cleaned.chars().count() >= 64 {
            cleaned.push_str("...");
            break;
        }
    }
    cleaned
}

pub(crate) fn resolve_small_model(
    raw: Option<toml::Value>,
    catalog: &mut ProviderCatalog,
) -> Option<shell::RouteSnapshot> {
    let raw = raw?;
    let Some(table) = raw.as_table() else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: expected a TOML table with string fields 'provider' and 'model'".to_string(),
        );
        return None;
    };
    let unknown_count = table
        .keys()
        .filter(|key| key.as_str() != "provider" && key.as_str() != "model")
        .count();
    if unknown_count > 0 {
        catalog.warnings.push(format!(
            "ignoring invalid [small_model] config: {unknown_count} unsupported field(s) (expected only 'provider' and 'model')"
        ));
        return None;
    }
    let Some(provider_raw) = table.get("provider") else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: missing required field 'provider'".to_string(),
        );
        return None;
    };
    let Some(provider_val) = provider_raw.as_str() else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: field 'provider' must be a string".to_string(),
        );
        return None;
    };
    let Some(model_raw) = table.get("model") else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: missing required field 'model'".to_string(),
        );
        return None;
    };
    let Some(model_val) = model_raw.as_str() else {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: field 'model' must be a string".to_string(),
        );
        return None;
    };
    let parsed = SmallModelFileConfig {
        provider: provider_val.to_string(),
        model: model_val.to_string(),
    };
    let provider_id = parsed.provider.trim();
    let model_id = parsed.model.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        catalog.warnings.push(
            "ignoring invalid [small_model] config: provider and model must be non-empty"
                .to_string(),
        );
        return None;
    }
    let Some(provider) = catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == provider_id)
    else {
        let safe_provider = sanitize_small_model_warning_ident(provider_id);
        catalog.warnings.push(format!(
            "ignoring [small_model]: provider '{safe_provider}' not found in provider catalog"
        ));
        return None;
    };
    let Some(model) = provider.models.iter().find(|model| model.id == model_id) else {
        let safe_provider = sanitize_small_model_warning_ident(provider_id);
        let safe_model = sanitize_small_model_warning_ident(model_id);
        catalog.warnings.push(format!(
            "ignoring [small_model]: model '{safe_model}' not found under provider '{safe_provider}'"
        ));
        return None;
    };
    Some(crate::route_snapshot_for_model(catalog, provider, model))
}
