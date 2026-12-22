//! Validated connection overlay; the catalog remains the sole disabled gate.
use crate::{
    AuthError, CatalogAccess, ProviderEndpointOverride, ProviderOverlaySnapshot, SecretHeaders,
};
use std::{fmt, sync::Arc};
#[derive(Clone, serde::Serialize)]
pub struct PublicProvider {
    pub id: String,
    pub api_type: String,
}
pub struct ProviderOverlay {
    catalog: Arc<CatalogAccess>,
}
impl fmt::Debug for ProviderOverlay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProviderOverlay(<redacted>)")
    }
}
impl ProviderOverlay {
    pub fn new(catalog: Arc<CatalogAccess>) -> Self {
        Self { catalog }
    }
    pub fn replace(
        &self,
        id: &str,
        api: &str,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<(), AuthError> {
        let value = prepare_overlay(id, api, url, headers)?;
        self.replace_prepared(id, value);
        Ok(())
    }
    pub(crate) fn replace_prepared(&self, id: &str, value: ProviderEndpointOverride) {
        self.catalog.update(|state| {
            state.overrides.insert(id.into(), value);
            state.models.remove(id);
            state.windows.remove(id);
            state.observed.remove(id);
            state.disabled.remove(id);
        });
    }
    pub fn disable(&self, id: &str) -> Result<(), AuthError> {
        valid_id(id)?;
        self.catalog.set_provider_disabled(id, true);
        Ok(())
    }
    pub fn snapshot(&self) -> ProviderOverlaySnapshot {
        self.catalog.snapshot()
    }
    pub fn public_providers(&self) -> Vec<PublicProvider> {
        self.catalog
            .snapshot()
            .overrides
            .into_iter()
            .map(|(id, entry)| PublicProvider {
                id,
                api_type: entry.api_type,
            })
            .collect()
    }
}

pub const REDACTED_BASE_URL: &str = "[redacted]";

/// Wire protocol names the agent actually implements. `openai` keeps an existing
/// responses encoder; every other accepted name replaces the encoder outright.
pub fn map_wire_api(wire: &str, existing: Option<&str>) -> Result<&'static str, AuthError> {
    match wire {
        "openai" if existing == Some("responses") => Ok("responses"),
        "openai" => Ok("chat_completions"),
        "anthropic" => Ok("messages"),
        "responses" => Ok("responses"),
        _ => Err(AuthError::InvalidConfiguration),
    }
}

pub fn wire_api_label(internal: &str) -> Option<&'static str> {
    match internal {
        "chat_completions" => Some("openai"),
        "messages" => Some("anthropic"),
        "responses" => Some("responses"),
        _ => None,
    }
}

fn normalize_headers(headers: Vec<(String, String)>) -> Result<Vec<(String, String)>, AuthError> {
    let mut seen = std::collections::BTreeMap::<String, (String, String)>::new();
    for (name, value) in headers {
        sampler::validate_header(&name, &value).map_err(|_| AuthError::InvalidConfiguration)?;
        let key = name.to_ascii_lowercase();
        if seen.insert(key, (name, value)).is_some() {
            return Err(AuthError::InvalidConfiguration);
        }
    }
    Ok(seen.into_values().collect())
}

pub(crate) fn prepare_overlay(
    id: &str,
    api: &str,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<ProviderEndpointOverride, AuthError> {
    valid_id(id)?;
    api.parse::<protocol::ApiBackend>()
        .map_err(|_| AuthError::InvalidConfiguration)?;
    sampler::validate_http_url(url).map_err(|_| AuthError::InvalidConfiguration)?;
    let headers = normalize_headers(headers)?;
    Ok(ProviderEndpointOverride {
        api_type: api.into(),
        base_url: url.into(),
        headers: SecretHeaders::from_pairs(headers),
    })
}

pub(crate) fn overlay_bytes(id: &str, overlay: &ProviderEndpointOverride) -> usize {
    id.len()
        .saturating_add(overlay.base_url.len())
        .saturating_add(
            overlay
                .headers
                .pairs()
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum(),
        )
}

pub(crate) fn valid_id(id: &str) -> Result<(), AuthError> {
    if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
        Err(AuthError::InvalidProvider)
    } else {
        Ok(())
    }
}
