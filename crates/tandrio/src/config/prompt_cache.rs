use protocol::{resolve_openai_options, ApiBackend, PromptCacheOverrides, PromptCachePolicy};
use std::collections::BTreeMap;
use url::Url;

use super::{sanitize_small_model_warning_ident, ConfigError, ProviderCatalog};

pub(super) fn merge_cache_overrides(
    provider: &PromptCacheOverrides,
    model: &PromptCacheOverrides,
) -> PromptCacheOverrides {
    PromptCacheOverrides {
        prompt_cache: model.prompt_cache.or(provider.prompt_cache),
        supports_prompt_cache_key: model
            .supports_prompt_cache_key
            .or(provider.supports_prompt_cache_key),
        allow_compaction_tool_omission: model
            .allow_compaction_tool_omission
            .or(provider.allow_compaction_tool_omission),
        shared_prompt_cache: model.shared_prompt_cache.or(provider.shared_prompt_cache),
        supports_prompt_cache_breakpoints: model
            .supports_prompt_cache_breakpoints
            .or(provider.supports_prompt_cache_breakpoints),
        prompt_cache_key: model
            .prompt_cache_key
            .clone()
            .or_else(|| provider.prompt_cache_key.clone()),
        prompt_cache_session_header: model
            .prompt_cache_session_header
            .clone()
            .or_else(|| provider.prompt_cache_session_header.clone()),
        prompt_cache_mode: model.prompt_cache_mode.or(provider.prompt_cache_mode),
        prompt_cache_ttl: model.prompt_cache_ttl.or(provider.prompt_cache_ttl),
        prompt_cache_breakpoint: model
            .prompt_cache_breakpoint
            .or(provider.prompt_cache_breakpoint),
    }
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn supports_model_breakpoints(model: &str) -> bool {
    let Some((prefix, version)) = model.split_once('-') else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("gpt") {
        return false;
    }
    let major_end = version.bytes().take_while(u8::is_ascii_digit).count();
    let (major, suffix) = version.split_at(major_end);
    let Ok(major) = major.parse::<u64>() else {
        return false;
    };
    if !suffix.is_empty() && !suffix.starts_with(['.', '-']) {
        return false;
    }
    let minor = suffix.strip_prefix('.').unwrap_or("");
    let digits = minor.bytes().take_while(u8::is_ascii_digit).count();
    let (minor, rest) = minor.split_at(digits);
    major > 5
        || (major == 5
            && (rest.is_empty() || rest.starts_with(['.', '-']))
            && minor.parse::<u64>().is_ok_and(|n| n >= 6))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptCacheFailureKind {
    InvalidEndpoint,
    BadSessionHeader,
    UnsupportedMode,
    UnsupportedTtl,
}

pub(crate) fn resolve_prompt_cache(
    global: bool,
    local: &PromptCacheOverrides,
    api: ApiBackend,
    base_url: &str,
    model: &str,
    warnings: &mut Vec<String>,
) -> Result<PromptCachePolicy, ConfigError> {
    resolve_prompt_cache_detailed(global, local, api, base_url, model, warnings)
        .map_err(|(_, err)| err)
}

pub(crate) fn resolve_prompt_cache_detailed(
    global: bool,
    local: &PromptCacheOverrides,
    api: ApiBackend,
    base_url: &str,
    model: &str,
    warnings: &mut Vec<String>,
) -> Result<PromptCachePolicy, (PromptCacheFailureKind, ConfigError)> {
    let url = Url::parse(base_url).map_err(|_| {
        (
            PromptCacheFailureKind::InvalidEndpoint,
            ConfigError::StartupFailed(
                "invalid prompt cache endpoint. Check base_url and api in config.toml.".into(),
            ),
        )
    })?;
    let host = url
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let official = host == "api.openai.com"
        || [
            "openai.azure.com",
            "cognitiveservices.azure.com",
            "services.ai.azure.com",
        ]
        .iter()
        .any(|domain| domain_matches(&host, domain));
    let openai = api != ApiBackend::Messages;
    let xai = openai && host == "api.x.ai";
    let default_key = official
        || xai
        || (api == ApiBackend::Responses && !domain_matches(&host, "openrouter.ai"));
    let session_header = match &local.prompt_cache_session_header {
        Some(header) if header.is_empty() => None,
        Some(header) => {
            sampler::validate_header(header, "probe").map_err(|_| {
                (
                    PromptCacheFailureKind::BadSessionHeader,
                    ConfigError::BadHeader("prompt_cache_session_header".into()),
                )
            })?;
            Some(header.clone())
        }
        None => xai.then(|| "x-grok-conv-id".to_string()),
    };
    if !openai {
        let ignored: Vec<_> = [
            ("prompt_cache_mode", local.prompt_cache_mode.is_some()),
            ("prompt_cache_ttl", local.prompt_cache_ttl.is_some()),
            (
                "prompt_cache_breakpoint",
                local.prompt_cache_breakpoint.is_some(),
            ),
        ]
        .into_iter()
        .filter_map(|(field, configured)| configured.then_some(field))
        .collect();
        if !ignored.is_empty() {
            warnings.push(format!("Messages ignores {}", ignored.join(", ")));
        }
    }
    let supported = local
        .supports_prompt_cache_breakpoints
        .unwrap_or_else(|| official && supports_model_breakpoints(model));
    let options = resolve_openai_options(
        api,
        supported,
        local.prompt_cache_mode,
        local.prompt_cache_ttl,
        local.prompt_cache_breakpoint,
    )
    .map_err(|_| {
        let (kind, field) = if supported {
            (PromptCacheFailureKind::UnsupportedTtl, "prompt_cache_ttl")
        } else {
            (PromptCacheFailureKind::UnsupportedMode, "prompt_cache_mode")
        };
        (
            kind,
            ConfigError::StartupFailed(format!("unsupported {field} for this endpoint. Remove {field} from this route in config.toml.")),
        )
    })?;
    Ok(PromptCachePolicy {
        enabled: global && local.prompt_cache.unwrap_or(true),
        supports_prompt_cache_key: openai && local.supports_prompt_cache_key.unwrap_or(default_key),
        allow_compaction_tool_omission: api == ApiBackend::Responses
            && local.allow_compaction_tool_omission.unwrap_or(false),
        shared_prompt_cache: local.shared_prompt_cache.unwrap_or(false),
        pinned_key: local
            .prompt_cache_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        session_header,
        openai_breakpoints: options,
    })
}

pub(crate) fn route_cache_diagnostic(
    redactor: &sampler::EndpointRedactor,
    provider: &str,
    model: &str,
    warning: &str,
) -> String {
    format!(
        "{}/{}: {warning}",
        sanitize_small_model_warning_ident(redactor.safe_identifier(provider)),
        sanitize_small_model_warning_ident(redactor.safe_identifier(model))
    )
}

pub(crate) fn resolve_catalog_cache(
    catalog: &mut ProviderCatalog,
) -> BTreeMap<(String, String), ConfigError> {
    resolve_catalog_cache_detailed(catalog)
        .into_iter()
        .map(|(k, (_, err))| (k, err))
        .collect()
}

pub(crate) fn resolve_catalog_cache_detailed(
    catalog: &mut ProviderCatalog,
) -> BTreeMap<(String, String), (PromptCacheFailureKind, ConfigError)> {
    let mut rejected = BTreeMap::new();
    catalog.providers.retain_mut(|provider| {
        let redactor = std::cell::OnceCell::new();
        provider.models.retain_mut(|model| {
            model.prompt_cache_overrides = merge_cache_overrides(
                &provider.prompt_cache_overrides,
                &model.prompt_cache_overrides,
            );
            let mut diagnostics = Vec::new();
            let result = resolve_prompt_cache_detailed(
                catalog.prompt_cache_enabled,
                &model.prompt_cache_overrides,
                provider.api,
                &provider.base_url,
                &model.id,
                &mut diagnostics,
            );
            let valid = match result {
                Ok(policy) => {
                    model.prompt_cache = policy;
                    true
                }
                Err((kind, err)) => {
                    diagnostics.push(err.to_string());
                    rejected.insert((provider.route_name.clone(), model.id.clone()), (kind, err));
                    false
                }
            };
            catalog.warnings.extend(diagnostics.iter().map(|w| {
                route_cache_diagnostic(
                    redactor.get_or_init(|| {
                        sampler::EndpointRedactor::from_endpoint_parts(
                            provider.api_key.as_deref(),
                            &provider.headers,
                            &provider.query_params,
                            &provider.base_url,
                            provider.api,
                            provider.models_url.as_deref(),
                        )
                    }),
                    &provider.route_name,
                    &model.id,
                    w,
                )
            }));
            valid
        });
        !provider.models.is_empty()
    });
    rejected
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{
        PromptCacheMode::{Explicit, Implicit},
        PromptCacheTtl::{Hours12, Minutes30},
    };

    #[test]
    fn compaction_tool_omission_is_an_explicit_responses_route_preference() {
        let local = |flag| PromptCacheOverrides {
            allow_compaction_tool_omission: flag,
            ..Default::default()
        };
        for (provider, model, allowed) in [
            (None, None, false),
            (Some(true), None, true),
            (Some(true), Some(false), false),
            (Some(false), Some(true), true),
        ] {
            let merged = merge_cache_overrides(&local(provider), &local(model));
            for api in [
                ApiBackend::ChatCompletions,
                ApiBackend::Messages,
                ApiBackend::Responses,
            ] {
                for global in [false, true] {
                    let policy = resolve_prompt_cache(
                        global,
                        &merged,
                        api,
                        "https://gateway.example/v1",
                        "model",
                        &mut vec![],
                    )
                    .unwrap();
                    assert_eq!(policy.enabled, global);
                    assert_eq!(
                        policy.allow_compaction_tool_omission,
                        allowed && api == ApiBackend::Responses
                    );
                }
            }
        }
    }

    #[test]
    fn pc_route_options_validate_supported_backend_even_with_cache_disabled() {
        use ApiBackend::{ChatCompletions, Responses};
        for (backend, supported, mode, ttl, expected) in [
            (ChatCompletions, true, None, Some(Hours12), Err(())),
            (Responses, false, Some(Explicit), None, Err(())),
            (ChatCompletions, false, None, Some(Hours12), Ok(None)),
            (Responses, true, None, None, Ok(None)),
            (
                ChatCompletions,
                true,
                None,
                Some(Minutes30),
                Ok(Some((Implicit, Minutes30))),
            ),
            (
                Responses,
                true,
                None,
                Some(Hours12),
                Ok(Some((Implicit, Hours12))),
            ),
            (
                Responses,
                true,
                Some(Explicit),
                None,
                Ok(Some((Explicit, Minutes30))),
            ),
        ] {
            let local = PromptCacheOverrides {
                supports_prompt_cache_breakpoints: Some(supported),
                prompt_cache_mode: mode,
                prompt_cache_ttl: ttl,
                ..Default::default()
            };
            let result = resolve_prompt_cache(
                false,
                &local,
                backend,
                "https://east.openai.azure.com/v1",
                "custom-deployment",
                &mut Vec::new(),
            );
            assert_eq!(
                result
                    .map(|p| {
                        assert!(!p.enabled);
                        p.openai_breakpoints.map(|o| (o.mode, o.ttl))
                    })
                    .map_err(|_| ()),
                expected
            );
        }
    }
}
