//! Connection-local authorization over a typed, reloadable credential source.
use crate::{CatalogAccess, ProviderEndpointOverride, ProviderOverlay, ProviderOverlaySnapshot};
use ::protocol::ProviderScope;
use sampler::{
    SamplerConfig, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
    SamplingPermit,
};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
};
pub const CONFIGURED_CREDENTIALS: &str = "configured_credentials";
type DiscoveryAdmission = (
    Option<Arc<dyn Fn(usize) -> bool + Send + Sync>>,
    Arc<Mutex<Vec<protocol::ContentReservation>>>,
);
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("authentication required")]
    AuthRequired,
    #[error("invalid authentication method")]
    InvalidMethod,
    #[error("invalid provider identity")]
    InvalidProvider,
    #[error("invalid credential configuration")]
    InvalidConfiguration,
    #[error("provider is disabled")]
    ProviderDisabled,
    #[error("credential source unavailable")]
    Unavailable,
    #[error("multiple pending providers")]
    AmbiguousTarget,
}
#[derive(Clone)]
pub struct CredentialState {
    pub(crate) provider_id: String,
    pub(crate) models: BTreeMap<String, SamplerConfig>,
    warnings: Vec<String>,
}
impl fmt::Debug for CredentialState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CredentialState(<redacted>)")
    }
}
impl CredentialState {
    pub fn new(provider: &str, configs: Vec<SamplerConfig>) -> Result<Self, AuthError> {
        if configs.is_empty() {
            return Err(AuthError::AuthRequired);
        }
        crate::providers::valid_id(provider)?;
        let mut models = BTreeMap::new();
        for config in configs {
            validate_config(provider, &config)?;
            if models.insert(config.model.clone(), config).is_some() {
                return Err(AuthError::InvalidConfiguration);
            }
        }
        Ok(Self {
            provider_id: provider.into(),
            warnings: Vec::new(),
            models,
        })
    }
    /// Sanitized route diagnostics retained by the credential source.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Visit only the cache preferences and endpoint identity of discovered models.
    pub fn update_discovered_cache<F>(&mut self, mut resolve: F) -> Result<(), AuthError>
    where
        F: FnMut(
            protocol::ApiBackend,
            &str,
            &str,
        ) -> Result<
            (protocol::PromptCacheOverrides, protocol::PromptCachePolicy),
            AuthError,
        >,
    {
        self.update_discovered_cache_with_diagnostics(|scope, url, _| {
            resolve(scope.backend, url, &scope.model)
        })
    }

    /// Build the endpoint redactor on demand for a route diagnostic.
    pub fn update_discovered_cache_with_diagnostics<F>(
        &mut self,
        mut resolve: F,
    ) -> Result<(), AuthError>
    where
        F: FnMut(
            &ProviderScope,
            &str,
            &dyn Fn() -> sampler::EndpointRedactor,
        ) -> Result<
            (protocol::PromptCacheOverrides, protocol::PromptCachePolicy),
            AuthError,
        >,
    {
        for config in self.models.values_mut() {
            (config.prompt_cache_overrides, config.prompt_cache) =
                resolve(&config.provider_scope, &config.base_url, &|| {
                    sampler::EndpointRedactor::from_config(config)
                })?;
        }
        Ok(())
    }

    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }

    /// Explicit trusted boundary: returned sampler configuration contains secrets.
    pub fn sampler_config(&self, scope: &ProviderScope) -> Result<SamplerConfig, AuthError> {
        self.models
            .get(&scope.model)
            .filter(|c| &c.provider_scope == scope)
            .cloned()
            .ok_or(AuthError::AuthRequired)
    }
}
pub trait CredentialSource: Send + Sync {
    fn reload(&self, provider: &str) -> Result<CredentialState, AuthError>;
    /// Apply local cache preferences to a batch of models discovered at an overlay.
    /// Sources without application configuration keep the supplied defaults.
    fn configure_discovered_cache(
        &self,
        _provider: &str,
        state: CredentialState,
    ) -> Result<CredentialState, AuthError> {
        Ok(state)
    }

    /// Public provider ids only. Default is empty; loaders override with real ids.
    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        Ok(Vec::new())
    }
    /// Sources which validate credentials while parsing must override this to apply
    /// the complete endpoint replacement before final credential validation.
    fn reload_with_overlay(
        &self,
        provider: &str,
        overlay: Option<&ProviderEndpointOverride>,
    ) -> Result<CredentialState, AuthError> {
        let mut state = self.reload(provider)?;
        if let Some(overlay) = overlay {
            for config in state.models.values_mut() {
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
                validate_config(provider, config)?;
            }
        }
        Ok(state)
    }
}
#[derive(Default)]
struct ConnectionState {
    generation: u64,
    logged: std::collections::BTreeSet<String>,
    aux_scopes: std::collections::BTreeSet<(String, String)>,
    credentials: BTreeMap<String, CredentialState>,
    discovered: BTreeMap<String, CredentialState>,
    pending: std::collections::BTreeSet<String>,
    captured: Option<String>,
    catalog: ProviderOverlaySnapshot,
    holds: BTreeMap<String, Vec<protocol::ContentReservation>>,
    dynamic_providers: std::collections::BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedProvider {
    pub id: String,
    pub api_type: String,
    pub enabled: bool,
}
pub struct ConnectionAuth {
    source: Arc<dyn CredentialSource>,
    target: String,
    catalog: Arc<CatalogAccess>,
    authority: SamplingAuthority,
    state: Mutex<ConnectionState>,
    budget: Mutex<Option<Arc<protocol::ContentBudget>>>,
    interactions: Mutex<Option<std::sync::Weak<crate::gateway::InteractionAuthority>>>,
}
impl fmt::Debug for ConnectionAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConnectionAuth(<redacted>)")
    }
}
impl ConnectionAuth {
    pub fn new(
        source: Arc<dyn CredentialSource>,
        target: &str,
        catalog: Arc<CatalogAccess>,
    ) -> Result<Self, AuthError> {
        crate::providers::valid_id(target)?;
        Ok(Self {
            source,
            target: target.into(),
            catalog,
            authority: SamplingAuthority::new(),
            state: Mutex::new(ConnectionState::default()),
            budget: Mutex::new(None),
            interactions: Mutex::new(None),
        })
    }
    pub fn bind_content_budget(&self, budget: Arc<protocol::ContentBudget>) {
        *self.budget.lock().expect("content budget") = Some(budget);
    }
    pub(crate) fn bind_interaction_authority(
        &self,
        authority: std::sync::Weak<crate::gateway::InteractionAuthority>,
    ) {
        *self.interactions.lock().expect("interaction authority") = Some(authority);
    }
    pub fn target(&self) -> &str {
        &self.target
    }
    pub fn has_grant(&self, provider: &str) -> bool {
        self.state
            .lock()
            .map(|state| state.logged.contains(provider))
            .unwrap_or(false)
    }
    pub fn is_disabled(&self, provider: &str) -> bool {
        self.catalog.snapshot().disabled.contains(provider)
    }
    pub fn has_any_grant(&self) -> bool {
        self.state
            .lock()
            .map(|state| !state.logged.is_empty())
            .unwrap_or(false)
    }
    pub fn login(&self, method: &str) -> Result<(), AuthError> {
        let provider = self.select_login_target(method)?;
        self.commit_login(&provider)
    }
    /// Explicit login prepare. Discovery may run; this does not grant.
    pub async fn prepare_login(&self, method: &str) -> Result<String, AuthError> {
        let provider = self.select_login_target(method)?;
        match self.peek_load(&provider) {
            Ok(()) => return Ok(provider),
            Err(AuthError::AuthRequired) => {}
            Err(error) => return Err(error),
        }
        self.discover_provider(&provider).await?;
        self.peek_load(&provider)?;
        Ok(provider)
    }
    pub fn commit_login(&self, provider: &str) -> Result<(), AuthError> {
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        if state.captured.as_deref() != Some(provider)
            && provider != self.target
            && !state.pending.contains(provider)
            && !state.logged.contains(provider)
        {
            return Err(AuthError::InvalidProvider);
        }
        self.grant_provider(&mut state, provider)
    }
    pub fn abandon_prepared(&self, provider: &str) {
        if let Ok(mut state) = self.state.lock() {
            if !state.logged.contains(provider) {
                state.discovered.remove(provider);
            }
        }
    }
    /// Explicit auth/login only: validate this stable provider identity. Model
    /// switches must call `authorize_provider` instead, which cannot undo logout.
    pub fn login_provider(&self, method: &str, provider: &str) -> Result<(), AuthError> {
        if method != CONFIGURED_CREDENTIALS {
            return Err(AuthError::InvalidMethod);
        }
        crate::providers::valid_id(provider)?;
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        self.grant_provider(&mut state, provider)
    }
    /// Commit a terminal handoff only if the connection has not been revoked
    /// or otherwise changed since that handoff began to be claimed.
    pub(crate) fn login_handoff_if_current(
        &self,
        provider: &str,
        generation: u64,
    ) -> Result<(), AuthError> {
        crate::providers::valid_id(provider)?;
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        if state.generation != generation || !state.logged.is_empty() || provider != self.target {
            return Err(AuthError::AuthRequired);
        }
        self.grant_provider(&mut state, provider)
    }
    /// Model switches may extend an existing connection login grant. They must
    /// never invoke the explicit login APIs to resurrect a logged-out connection.
    pub fn authorize_provider(&self, provider: &str) -> Result<(), AuthError> {
        crate::providers::valid_id(provider)?;
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        if state.logged.is_empty() {
            return Err(AuthError::AuthRequired);
        }
        self.grant_provider(&mut state, provider)
    }
    fn grant_provider(&self, state: &mut ConnectionState, provider: &str) -> Result<(), AuthError> {
        let snapshot = self.catalog.snapshot();
        observe_catalog(state, &snapshot);
        if snapshot.disabled.contains(provider) {
            return Err(AuthError::ProviderDisabled);
        }
        let before_grant_gen = state.generation;
        match self.load_credentials(state, provider, &snapshot) {
            Ok(credentials) => {
                remember(state, provider, credentials);
                if state.logged.insert(provider.into()) {
                    advance(state);
                    if state.generation == before_grant_gen.saturating_add(1) {
                        self.catalog.update(|catalog| {
                            if let Some((obs_gen, observed_at)) =
                                catalog.observed.get(provider).copied()
                            {
                                if obs_gen == before_grant_gen {
                                    catalog.observed.insert(
                                        provider.to_owned(),
                                        (state.generation, observed_at),
                                    );
                                }
                            }
                        });
                        if let Some((obs_gen, _)) = state.catalog.observed.get_mut(provider) {
                            if *obs_gen == before_grant_gen {
                                *obs_gen = state.generation;
                            }
                        }
                    }
                }
                Ok(())
            }
            Err(error) => {
                self.revoke_provider(state, provider);
                Err(error)
            }
        }
    }
    fn select_login_target(&self, method: &str) -> Result<String, AuthError> {
        if method != CONFIGURED_CREDENTIALS {
            return Err(AuthError::InvalidMethod);
        }
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        if let Some(captured) = state.captured.clone() {
            return Ok(captured);
        }
        let snapshot = self.catalog.snapshot();
        let target_ready = self
            .load_credentials(&state, &self.target, &snapshot)
            .is_ok();
        if target_ready || !state.logged.is_empty() {
            return Ok(self.target.clone());
        }
        match pending_candidate(&state, &snapshot)? {
            Some(id) => {
                state.captured = Some(id.clone());
                Ok(id)
            }
            None => Ok(self.target.clone()),
        }
    }
    fn peek_load(&self, provider: &str) -> Result<(), AuthError> {
        let state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        let snapshot = self.catalog.snapshot();
        self.load_credentials(&state, provider, &snapshot)
            .map(|_| ())
    }
    async fn discover_provider(&self, provider: &str) -> Result<(), AuthError> {
        let (overlay, generation) = {
            let state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
            let snapshot = self.catalog.snapshot();
            if snapshot.disabled.contains(provider) {
                return Err(AuthError::ProviderDisabled);
            }
            let overlay = snapshot
                .overrides
                .get(provider)
                .cloned()
                .ok_or(AuthError::AuthRequired)?;
            (overlay, state.generation)
        };
        let (admit, body_holds) = self.discovery_admit();
        let models = sampler::discover_standard_models(&sampler::DiscoveryRequest {
            base_url: overlay.base_url.clone(),
            headers: overlay.headers.pairs().to_vec(),
            admit,
        })
        .await
        .map_err(|_| AuthError::AuthRequired)?;
        let observed_at = tokio::time::Instant::now();
        let cards: BTreeMap<String, sampler::WindowCard> = models
            .iter()
            .map(|model| (model.id.clone(), model.card))
            .collect();
        let is_dynamic = self.absent_from_source(provider).unwrap_or(false);
        let credentials = discovered_credentials(self.source.as_ref(), provider, &overlay, models)?;
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        if state.generation != generation {
            return Err(AuthError::AuthRequired);
        }
        let snapshot = self.catalog.snapshot();
        let current = snapshot.overrides.get(provider);
        if snapshot.disabled.contains(provider) || !overlay_matches(current, &overlay) {
            return Err(AuthError::AuthRequired);
        }
        let Some(filtered) = commit_discovered_windows(
            &self.catalog,
            provider,
            &overlay,
            cards,
            &credentials,
            generation,
            observed_at,
        ) else {
            return Err(AuthError::AuthRequired);
        };
        state.catalog.windows.insert(provider.to_string(), filtered);
        state
            .catalog
            .observed
            .insert(provider.to_string(), (generation, observed_at));
        if is_dynamic {
            state.dynamic_providers.insert(provider.to_string());
        } else {
            state.dynamic_providers.remove(provider);
        }
        state.discovered.insert(provider.to_string(), credentials);
        state
            .holds
            .entry(provider.to_string())
            .or_default()
            .extend(std::mem::take(
                &mut *body_holds.lock().expect("discovery holds"),
            ));
        Ok(())
    }
    fn load_credentials(
        &self,
        state: &ConnectionState,
        provider: &str,
        snapshot: &ProviderOverlaySnapshot,
    ) -> Result<CredentialState, AuthError> {
        if snapshot.disabled.contains(provider) {
            return Err(AuthError::ProviderDisabled);
        }
        match self
            .source
            .reload_with_overlay(provider, snapshot.overrides.get(provider))
        {
            Ok(credentials) if credentials.provider_id == provider => Ok(credentials),
            Ok(_) => Err(AuthError::InvalidConfiguration),
            Err(AuthError::InvalidProvider) => {
                self.refresh_discovered_cache(state, provider, snapshot, AuthError::InvalidProvider)
            }
            // A file provider that is missing its key stays AuthRequired.
            Err(AuthError::AuthRequired) if self.absent_from_source(provider)? => {
                self.refresh_discovered_cache(state, provider, snapshot, AuthError::AuthRequired)
            }
            Err(error) => Err(error),
        }
    }
    fn refresh_discovered_cache(
        &self,
        state: &ConnectionState,
        provider: &str,
        snapshot: &ProviderOverlaySnapshot,
        absent: AuthError,
    ) -> Result<CredentialState, AuthError> {
        let discovered = state.discovered.get(provider).ok_or(absent)?;
        let overlay = snapshot
            .overrides
            .get(provider)
            .ok_or(AuthError::AuthRequired)?;
        apply_discovered_cache(self.source.as_ref(), provider, overlay, discovered)
    }
    fn absent_from_source(&self, provider: &str) -> Result<bool, AuthError> {
        Ok(!self
            .source
            .known_providers()?
            .iter()
            .any(|id| id == provider))
    }
    pub fn current_encoder(&self, id: &str) -> Option<String> {
        let snapshot = self.catalog.snapshot();
        if let Some(overlay) = snapshot.overrides.get(id) {
            return Some(overlay.api_type.clone());
        }
        self.source.reload(id).ok().and_then(|state| {
            state
                .models
                .values()
                .next()
                .map(|config| config.api_backend.as_str().to_string())
        })
    }
    pub fn listed_providers(&self) -> Vec<ListedProvider> {
        let snapshot = self.catalog.snapshot();
        let mut ids = self.source.known_providers().unwrap_or_default();
        for id in snapshot.overrides.keys().chain(snapshot.disabled.iter()) {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.clone());
            }
        }
        if let Ok(state) = self.state.lock() {
            for id in &state.pending {
                if !ids.iter().any(|existing| existing == id) {
                    ids.push(id.clone());
                }
            }
        }
        ids.sort();
        ids.dedup();
        ids.into_iter()
            .filter_map(|id| {
                let enabled = !snapshot.disabled.contains(&id);
                let api_type = snapshot
                    .overrides
                    .get(&id)
                    .map(|item| item.api_type.clone())
                    .or_else(|| self.current_encoder(&id))
                    .unwrap_or_default();
                if enabled && api_type.is_empty() {
                    return None;
                }
                Some(ListedProvider {
                    id,
                    api_type,
                    enabled,
                })
            })
            .collect()
    }
    /// Revokes only this connection. Existing permits retain their immutable snapshot.
    pub fn logout(&self) -> Result<(), AuthError> {
        let authority = self
            .interactions
            .lock()
            .map_err(|_| AuthError::Unavailable)?
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        match authority {
            Some(authority) => authority.revoke(|| self.logout_inner()),
            None => self.logout_inner(),
        }
    }
    fn logout_inner(&self) -> Result<(), AuthError> {
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        state.logged.clear();
        state.credentials.clear();
        state.discovered.clear();
        state.pending.clear();
        state.captured = None;
        state.holds.clear();
        state.dynamic_providers.clear();
        advance(&mut state);
        self.catalog.update(|catalog| {
            catalog.overrides.clear();
            catalog.models.clear();
            catalog.windows.clear();
            catalog.observed.clear();
        });
        state.catalog = self.catalog.snapshot();
        Ok(())
    }
    pub fn generation(&self) -> u64 {
        self.state.lock().map(|s| s.generation).unwrap_or(0)
    }
    pub fn replace_provider(
        &self,
        id: &str,
        api: &str,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<(), AuthError> {
        let prepared = crate::providers::prepare_overlay(id, api, url, headers)?;
        let bytes = crate::providers::overlay_bytes(id, &prepared);
        let hold = self.reserve(1, bytes)?;
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        ProviderOverlay::new(self.catalog.clone()).replace_prepared(id, prepared);
        if let Some(hold) = hold {
            state.holds.insert(id.to_string(), vec![hold]);
        }
        state.pending.insert(id.to_string());
        state.aux_scopes.retain(|(provider, _)| provider != id);
        state.discovered.remove(id);
        state.dynamic_providers.remove(id);
        observe_catalog(&mut state, &self.catalog.snapshot());
        Ok(())
    }
    pub fn publish_discovery(
        &self,
        provider: &str,
        credentials: CredentialState,
    ) -> Result<(), AuthError> {
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        let snapshot = self.catalog.snapshot();
        let overlay = snapshot
            .overrides
            .get(provider)
            .ok_or(AuthError::AuthRequired)?;
        validate_discovery_binding(provider, overlay, &credentials)?;
        state.discovered.insert(provider.to_string(), credentials);
        Ok(())
    }
    /// Discover models, then retain the overlay. A content-budget failure
    /// writes nothing. A network or catalog failure still stores the overlay
    /// and returns no model ids, so an unreachable endpoint is not a fake model.
    pub async fn install_endpoint(
        &self,
        id: &str,
        api: &str,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<Vec<String>, AuthError> {
        Ok(self
            .install_endpoint_routes(id, api, url, headers)
            .await?
            .into_iter()
            .map(|r| r.model_id)
            .collect())
    }

    pub(crate) async fn install_endpoint_routes(
        &self,
        id: &str,
        api: &str,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<Vec<shell::RouteSnapshot>, AuthError> {
        let overlay = crate::providers::prepare_overlay(id, api, url, headers)?;
        let overlay_hold = self.reserve(1, crate::providers::overlay_bytes(id, &overlay))?;
        let (before, extend_grant) = {
            let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
            observe_catalog(&mut state, &self.catalog.snapshot());
            (state.generation, !state.logged.is_empty())
        };
        let body_holds = Arc::new(Mutex::new(Vec::new()));
        let budget = self.budget.lock().expect("content budget").clone();
        let captured = body_holds.clone();
        let admit = budget.map(|budget| {
            Arc::new(move |bytes: usize| match budget.try_reserve(0, bytes) {
                Ok(hold) => {
                    captured.lock().expect("discovery holds").push(hold);
                    true
                }
                Err(_) => false,
            }) as Arc<dyn Fn(usize) -> bool + Send + Sync>
        });
        let discovered = sampler::discover_standard_models(&sampler::DiscoveryRequest {
            base_url: url.to_string(),
            headers: overlay.headers.pairs().to_vec(),
            admit,
        })
        .await;
        let models = match discovered {
            Err(error) if error == "content budget exceeded" => return Err(AuthError::Unavailable),
            Err(_) => None,
            Ok(models) => Some(models),
        };
        let observed_at = models.as_ref().map(|_| tokio::time::Instant::now());
        let mut routes = Vec::new();
        // A gateway may serve inference without implementing model discovery.
        // Validate the configured models before publishing any part of the overlay.
        let configured = match self.source.reload_with_overlay(id, Some(&overlay)) {
            Ok(found) if found.provider_id == id => Some(found),
            Ok(_) => return Err(AuthError::InvalidConfiguration),
            Err(AuthError::InvalidProvider) => None,
            Err(AuthError::AuthRequired) if !extend_grant || self.absent_from_source(id)? => None,
            Err(err) => return Err(err),
        };
        let is_dynamic = configured.is_none();
        let mut ids = Vec::new();
        let mut cards = BTreeMap::new();
        let discovered = if let Some(models) = models {
            ids = models.iter().map(|model| model.id.clone()).collect();
            for model in &models {
                cards.insert(model.id.clone(), model.card);
            }
            let credentials = discovered_credentials(self.source.as_ref(), id, &overlay, models)?;
            for model in &ids {
                let user_cfg = configured
                    .as_ref()
                    .and_then(|state| state.models.get(model));
                let dir_cfg = credentials.models.get(model);
                let config = user_cfg
                    .or(dir_cfg)
                    .ok_or(AuthError::InvalidConfiguration)?;
                let mut route = crate::factory::route_snapshot_for(id, &overlay, model)
                    .map_err(|_| AuthError::InvalidConfiguration)?;
                if let Some(user_cfg) = user_cfg.filter(|c| c.context_window_overridden) {
                    route.endpoint.context_window = user_cfg.context_window;
                    route.endpoint.context_window_overridden = true;
                } else if let Some(dir_window) = cards.get(model).and_then(card_active_window) {
                    route.endpoint.context_window = dir_window;
                    route.endpoint.context_window_overridden = false;
                }
                if let Some(user_cfg) = user_cfg.filter(|c| c.max_completion_tokens_overridden) {
                    route.endpoint.max_completion_tokens = user_cfg.max_completion_tokens;
                    route.endpoint.max_completion_tokens_overridden = true;
                } else if let Some(dir_cfg) = dir_cfg.filter(|c| c.max_completion_tokens > 0) {
                    route.endpoint.max_completion_tokens = dir_cfg.max_completion_tokens;
                    route.endpoint.max_completion_tokens_overridden = false;
                }
                route.endpoint.prompt_cache = config.prompt_cache.clone();
                route.endpoint.prompt_cache_overrides = config.prompt_cache_overrides.clone();
                routes.push(route);
            }
            Some(credentials)
        } else {
            None
        };
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        observe_catalog(&mut state, &self.catalog.snapshot());
        if state.generation != before {
            return Err(AuthError::AuthRequired);
        }
        let staged_grant = if extend_grant && discovered.is_some() {
            configured.or_else(|| discovered.clone())
        } else {
            None
        };
        let mut next_gen = state
            .generation
            .checked_add(1)
            .expect("authorization generation exhausted");
        if let Some(grant) = staged_grant.as_ref() {
            if credentials_changed(state.credentials.get(id), grant) {
                next_gen = next_gen
                    .checked_add(1)
                    .expect("authorization generation exhausted");
            }
        }
        self.catalog.update(|catalog| {
            catalog.overrides.insert(id.to_owned(), overlay);
            catalog.disabled.remove(id);
            if let Some(observed_at) = observed_at {
                let filtered: BTreeMap<String, sampler::WindowCard> = cards
                    .into_iter()
                    .filter(|(model_id, _)| ids.iter().any(|allowed| allowed == model_id))
                    .collect();
                catalog.models.insert(id.to_owned(), ids);
                catalog.windows.insert(id.to_owned(), filtered);
                catalog
                    .observed
                    .insert(id.to_owned(), (next_gen, observed_at));
            } else {
                catalog.models.remove(id);
                catalog.windows.remove(id);
                catalog.observed.remove(id);
            }
        });
        let mut holds = std::mem::take(&mut *body_holds.lock().expect("discovery holds"));
        holds.extend(overlay_hold);
        state.holds.insert(id.to_owned(), holds);
        state.pending.insert(id.to_owned());
        state.aux_scopes.retain(|(provider, _)| provider != id);
        if discovered.is_some() && is_dynamic {
            state.dynamic_providers.insert(id.to_owned());
        } else {
            state.dynamic_providers.remove(id);
        }
        if let Some(credentials) = discovered {
            state.discovered.insert(id.to_owned(), credentials);
        } else {
            state.discovered.remove(id);
        }
        state.catalog = self.catalog.snapshot();
        advance(&mut state);
        if let Some(grant) = staged_grant {
            remember(&mut state, id, grant);
            state.logged.insert(id.to_owned());
        }
        debug_assert_eq!(state.generation, next_gen);
        Ok(routes)
    }
    fn reserve(
        &self,
        items: usize,
        bytes: usize,
    ) -> Result<Option<protocol::ContentReservation>, AuthError> {
        let budget = self.budget.lock().expect("content budget").clone();
        let Some(budget) = budget else {
            return Ok(None);
        };
        budget
            .try_reserve(items, bytes)
            .map(Some)
            .map_err(|_| AuthError::Unavailable)
    }
    fn discovery_admit(&self) -> DiscoveryAdmission {
        let holds = Arc::new(Mutex::new(Vec::new()));
        let Some(budget) = self.budget.lock().expect("content budget").clone() else {
            return (None, holds);
        };
        let captured = holds.clone();
        (
            Some(Arc::new(move |bytes| match budget.try_reserve(0, bytes) {
                Ok(hold) => {
                    captured.lock().expect("discovery holds").push(hold);
                    true
                }
                Err(_) => false,
            })),
            holds,
        )
    }
    pub fn disable_provider(&self, id: &str) -> Result<(), AuthError> {
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        ProviderOverlay::new(self.catalog.clone()).disable(id)?;
        observe_catalog(&mut state, &self.catalog.snapshot());
        Ok(())
    }
    pub fn register_aux_scope(&self, provider: &str, model: &str) -> Result<(), AuthError> {
        crate::providers::valid_id(provider)?;
        let mut state = self.state.lock().map_err(|_| AuthError::Unavailable)?;
        let snapshot = self.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        if snapshot.disabled.contains(provider) {
            return Err(AuthError::ProviderDisabled);
        }
        if !override_allows_model(&snapshot, provider, model) {
            return Err(AuthError::AuthRequired);
        }
        if !state.logged.is_empty() {
            match self.load_credentials(&state, provider, &snapshot) {
                Ok(credentials) => {
                    remember(&mut state, provider, credentials);
                }
                Err(error) => {
                    if state.logged.contains(provider) || state.credentials.contains_key(provider) {
                        self.revoke_provider(&mut state, provider);
                    } else {
                        state.aux_scopes.retain(|(p, _)| p != provider);
                    }
                    return Err(error);
                }
            }
        }
        state
            .aux_scopes
            .insert((provider.to_string(), model.to_string()));
        Ok(())
    }

    pub fn aux_sampling_access(self: &Arc<Self>) -> Arc<dyn SamplingAccess> {
        Arc::new(AuxSamplingAccess(Arc::clone(self)))
    }

    fn revoke_provider(&self, state: &mut ConnectionState, provider: &str) {
        revoke(state, provider);
        self.catalog.update(|catalog| {
            catalog.windows.remove(provider);
            catalog.observed.remove(provider);
        });
        state.catalog.windows.remove(provider);
        state.catalog.observed.remove(provider);
    }
}

fn card_active_window(card: &sampler::WindowCard) -> Option<u64> {
    (!card.unloaded)
        .then_some(card.runtime)
        .flatten()
        .or(card.catalog)
        .filter(|&n| n > 0)
}

fn overlay_matches(
    current: Option<&ProviderEndpointOverride>,
    expected: &ProviderEndpointOverride,
) -> bool {
    current.is_some_and(|item| {
        item.base_url == expected.base_url
            && item.api_type == expected.api_type
            && item.headers.pairs() == expected.headers.pairs()
    })
}

fn allowed_model(
    state: &ConnectionState,
    snapshot: &ProviderOverlaySnapshot,
    provider: &str,
    model: &str,
) -> bool {
    if let Some(models) = snapshot.models.get(provider) {
        models.iter().any(|id| id == model)
    } else {
        state
            .credentials
            .get(provider)
            .is_some_and(|creds| creds.models.contains_key(model))
    }
}

fn commit_discovered_windows(
    catalog: &CatalogAccess,
    provider: &str,
    overlay: &ProviderEndpointOverride,
    cards: BTreeMap<String, sampler::WindowCard>,
    credentials: &CredentialState,
    generation: u64,
    observed_at: tokio::time::Instant,
) -> Option<BTreeMap<String, sampler::WindowCard>> {
    let mut committed = None;
    catalog.update(|snapshot| {
        if snapshot.disabled.contains(provider)
            || !overlay_matches(snapshot.overrides.get(provider), overlay)
        {
            return;
        }
        let filtered: BTreeMap<String, sampler::WindowCard> = match snapshot.models.get(provider) {
            Some(allowed) => cards
                .into_iter()
                .filter(|(id, _)| allowed.iter().any(|allowed_id| allowed_id == id))
                .collect(),
            None => cards
                .into_iter()
                .filter(|(id, _)| credentials.models.contains_key(id))
                .collect(),
        };
        snapshot
            .windows
            .insert(provider.to_string(), filtered.clone());
        snapshot
            .observed
            .insert(provider.to_string(), (generation, observed_at));
        committed = Some(filtered);
    });
    committed
}

fn refresh_allowed_locked(state: &ConnectionState, provider: &str, model: &str) -> bool {
    if state.dynamic_providers.contains(provider) {
        return true;
    }
    let Some(creds) = state.credentials.get(provider) else {
        return false;
    };
    if let Some(config) = creds.models.get(model) {
        config.model_discovery
    } else {
        !creds.models.is_empty() && creds.models.values().all(|config| config.model_discovery)
    }
}

fn provider_authorized(
    state: &ConnectionState,
    snapshot: &ProviderOverlaySnapshot,
    provider: &str,
) -> bool {
    !snapshot.disabled.contains(provider) && state.logged.contains(provider)
}

fn override_allows_model(snapshot: &ProviderOverlaySnapshot, provider: &str, model: &str) -> bool {
    if !snapshot.overrides.contains_key(provider) {
        return true;
    }
    snapshot
        .models
        .get(provider)
        .is_some_and(|models| models.iter().any(|id| id == model))
}

fn scope_authorized(
    state: &ConnectionState,
    snapshot: &ProviderOverlaySnapshot,
    provider: &str,
    model: &str,
) -> bool {
    if snapshot.disabled.contains(provider) || !override_allows_model(snapshot, provider, model) {
        return false;
    }
    state.logged.contains(provider)
        || (!state.logged.is_empty()
            && state
                .aux_scopes
                .contains(&(provider.to_string(), model.to_string())))
}

impl SamplingAccess for ConnectionAuth {
    fn allows_child_model(&self, provider: &str, model: &str) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let snapshot = self.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        provider_authorized(&state, &snapshot, provider)
            && override_allows_model(&snapshot, provider, model)
    }

    fn owner(&self) -> SamplingOwner {
        self.authority.owner()
    }
    fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| SamplingAccessError::Unavailable)?;
        let snapshot = self.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        if !provider_authorized(&state, &snapshot, &scope.provider_id) {
            return Err(SamplingAccessError::AuthRequired);
        }
        let credentials = match self.load_credentials(&state, &scope.provider_id, &snapshot) {
            Ok(value) => value,
            Err(_) => {
                self.revoke_provider(&mut state, &scope.provider_id);
                return Err(SamplingAccessError::AuthRequired);
            }
        };
        let config = credentials
            .sampler_config(scope)
            .map_err(|_| SamplingAccessError::ScopeMismatch)?;
        remember(&mut state, &scope.provider_id, credentials);
        self.authority.issue_for_endpoint(state.generation, config)
    }
    fn is_current(&self, permit: &SamplingPermit) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let scope = permit.scope();
        let snapshot = self.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        if state.generation != permit.auth_generation()
            || !provider_authorized(&state, &snapshot, &scope.provider_id)
        {
            return false;
        }
        // File/env changes are not pushed into this connection. Re-read the real
        // source before discovery publication, even if no next turn has begun.
        let credentials = match self.load_credentials(&state, &scope.provider_id, &snapshot) {
            Ok(value) => value,
            Err(_) => {
                self.revoke_provider(&mut state, &scope.provider_id);
                return false;
            }
        };
        let valid_scope = credentials.sampler_config(scope).is_ok();
        remember(&mut state, &scope.provider_id, credentials);
        valid_scope
            && state.generation == permit.auth_generation()
            && same_catalog(&snapshot, &self.catalog.snapshot())
    }
    fn directory_seed(&self, scope: &ProviderScope) -> Option<sampler::DirectorySeed> {
        let mut state = self.state.lock().ok()?;
        let snapshot = self.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        if !provider_authorized(&state, &snapshot, &scope.provider_id)
            || !snapshot.overrides.contains_key(&scope.provider_id)
        {
            return None;
        }
        let &(observed_gen, observed_at) = snapshot.observed.get(&scope.provider_id)?;
        if observed_gen != state.generation {
            return None;
        }
        let raw_cards = snapshot.windows.get(&scope.provider_id)?;
        let cards = raw_cards
            .iter()
            .filter(|(model_id, _)| allowed_model(&state, &snapshot, &scope.provider_id, model_id))
            .map(|(model_id, card)| (model_id.clone(), *card))
            .collect();
        let refresh_allowed = refresh_allowed_locked(&state, &scope.provider_id, &scope.model);
        Some(sampler::DirectorySeed {
            auth_generation: state.generation,
            observed_at,
            cards,
            refresh_allowed,
        })
    }
    fn refresh_directory<'a>(
        &'a self,
        permit: &'a SamplingPermit,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<sampler::DiscoveredModel>, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let provider = permit.scope().provider_id.clone();
            if !self.is_current(permit) {
                return Err("authentication required".into());
            }
            let (overlay, generation) = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "credential source unavailable".to_string())?;
                let snapshot = self.catalog.snapshot();
                observe_catalog(&mut state, &snapshot);
                if state.generation != permit.auth_generation()
                    || !provider_authorized(&state, &snapshot, &provider)
                {
                    return Err("authentication required".into());
                }
                if !refresh_allowed_locked(&state, &provider, &permit.scope().model) {
                    return Err("directory unavailable".into());
                }
                let overlay = snapshot
                    .overrides
                    .get(&provider)
                    .cloned()
                    .ok_or_else(|| "directory unavailable".to_string())?;
                (overlay, state.generation)
            };
            let (admit, _body_holds) = self.discovery_admit();
            let models = sampler::discover_standard_models(&sampler::DiscoveryRequest {
                base_url: overlay.base_url.clone(),
                headers: overlay.headers.pairs().to_vec(),
                admit,
            })
            .await?;
            if !self.is_current(permit) {
                return Err("authentication required".into());
            }
            let mut state = self
                .state
                .lock()
                .map_err(|_| "credential source unavailable".to_string())?;
            let snapshot = self.catalog.snapshot();
            observe_catalog(&mut state, &snapshot);
            if state.generation != generation
                || state.generation != permit.auth_generation()
                || !provider_authorized(&state, &snapshot, &provider)
                || !overlay_matches(snapshot.overrides.get(&provider), &overlay)
            {
                return Err("authentication required".into());
            }
            Ok(models
                .into_iter()
                .filter(|model| allowed_model(&state, &snapshot, &provider, &model.id))
                .collect())
        })
    }
}

struct AuxSamplingAccess(Arc<ConnectionAuth>);

impl SamplingAccess for AuxSamplingAccess {
    fn owner(&self) -> SamplingOwner {
        self.0.authority.owner()
    }

    fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| SamplingAccessError::Unavailable)?;
        let snapshot = self.0.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        if !scope_authorized(&state, &snapshot, &scope.provider_id, &scope.model) {
            return Err(SamplingAccessError::AuthRequired);
        }
        let credentials = match self
            .0
            .load_credentials(&state, &scope.provider_id, &snapshot)
        {
            Ok(value) => value,
            Err(_) => {
                if state.logged.contains(&scope.provider_id)
                    || state.credentials.contains_key(&scope.provider_id)
                {
                    self.0.revoke_provider(&mut state, &scope.provider_id);
                } else {
                    state.aux_scopes.retain(|(p, _)| p != &scope.provider_id);
                }
                return Err(SamplingAccessError::AuthRequired);
            }
        };
        let config = credentials
            .sampler_config(scope)
            .map_err(|_| SamplingAccessError::ScopeMismatch)?;
        remember(&mut state, &scope.provider_id, credentials);
        self.0
            .authority
            .issue_for_endpoint(state.generation, config)
    }

    fn is_current(&self, permit: &SamplingPermit) -> bool {
        let Ok(mut state) = self.0.state.lock() else {
            return false;
        };
        let scope = permit.scope();
        let snapshot = self.0.catalog.snapshot();
        observe_catalog(&mut state, &snapshot);
        if state.generation != permit.auth_generation()
            || !scope_authorized(&state, &snapshot, &scope.provider_id, &scope.model)
        {
            return false;
        }
        let credentials = match self
            .0
            .load_credentials(&state, &scope.provider_id, &snapshot)
        {
            Ok(value) => value,
            Err(_) => {
                if state.logged.contains(&scope.provider_id)
                    || state.credentials.contains_key(&scope.provider_id)
                {
                    self.0.revoke_provider(&mut state, &scope.provider_id);
                } else {
                    state.aux_scopes.retain(|(p, _)| p != &scope.provider_id);
                }
                return false;
            }
        };
        let valid_scope = credentials.sampler_config(scope).is_ok();
        remember(&mut state, &scope.provider_id, credentials);
        valid_scope
            && state.generation == permit.auth_generation()
            && same_catalog(&snapshot, &self.0.catalog.snapshot())
    }
}
fn validate_discovery_binding(
    provider: &str,
    overlay: &ProviderEndpointOverride,
    credentials: &CredentialState,
) -> Result<(), AuthError> {
    if credentials.provider_id != provider
        || credentials.models.values().any(|config| {
            config.base_url != overlay.base_url
                || config.headers.as_slice() != overlay.headers.pairs()
                || config.header_values != sampler::HeaderValues::Literal
                || config.api_backend.as_str() != overlay.api_type
        })
    {
        return Err(AuthError::AuthRequired);
    }
    Ok(())
}

/// The public hook returns a full credential state. Only cache policy, local
/// preferences and warnings may change for this already-bound model batch.
fn apply_discovered_cache(
    source: &dyn CredentialSource,
    provider: &str,
    overlay: &ProviderEndpointOverride,
    discovered: &CredentialState,
) -> Result<CredentialState, AuthError> {
    validate_discovery_binding(provider, overlay, discovered)?;
    let configured = source.configure_discovered_cache(provider, discovered.clone())?;
    if configured.provider_id != provider
        || configured.models.len() != discovered.models.len()
        || discovered.models.iter().any(|(model, bound)| {
            configured.models.get(model).is_none_or(|updated| {
                // Parallel-tool hints are outside the historical grant-epoch comparison.
                !same_authorization_fields(bound, updated)
                    || bound.parallel_tool_calls != updated.parallel_tool_calls
                    || bound.parallel_tool_calls_overridden
                        != updated.parallel_tool_calls_overridden
            })
        })
    {
        return Err(AuthError::AuthRequired);
    }
    Ok(configured)
}
fn pending_candidate(
    state: &ConnectionState,
    snapshot: &ProviderOverlaySnapshot,
) -> Result<Option<String>, AuthError> {
    let mut ids: Vec<String> = state
        .pending
        .iter()
        .filter(|id| {
            snapshot.overrides.contains_key(id.as_str()) && !snapshot.disabled.contains(id.as_str())
        })
        .cloned()
        .collect();
    ids.sort();
    match ids.len() {
        0 => Ok(None),
        1 => Ok(ids.pop()),
        _ => Err(AuthError::AmbiguousTarget),
    }
}
fn discovered_credentials(
    source: &dyn CredentialSource,
    provider: &str,
    overlay: &ProviderEndpointOverride,
    models: Vec<sampler::DiscoveredModel>,
) -> Result<CredentialState, AuthError> {
    let api_backend = overlay
        .api_type
        .parse()
        .map_err(|_| AuthError::InvalidConfiguration)?;
    let mut configs = Vec::new();
    for model in models {
        let window = model
            .context_window
            .filter(|&n| n > 0)
            .unwrap_or(sampler::DEFAULT_CONTEXT_WINDOW);
        let max_out = model
            .max_completion_tokens
            .filter(|&n| n > 0)
            .unwrap_or(sampler::DEFAULT_MAX_COMPLETION_TOKENS);
        configs.push(SamplerConfig {
            base_url: overlay.base_url.clone(),
            api_key: None,
            model: model.id.clone(),
            api_backend,
            auth_scheme: protocol::AuthScheme::None,
            headers: overlay.headers.pairs().to_vec(),
            header_values: sampler::HeaderValues::Literal,
            command_cwd: None,
            query_params: Vec::new(),
            context_window: window,
            context_window_overridden: false,
            max_completion_tokens: max_out,
            max_completion_tokens_overridden: false,
            auto_compact_threshold_percent: sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: protocol::ProviderScope::new(api_backend, provider, model.id),
        });
    }
    apply_discovered_cache(
        source,
        provider,
        overlay,
        &CredentialState::new(provider, configs)?,
    )
}
fn advance(state: &mut ConnectionState) {
    // Never recycle a generation even after a source failure or logout.
    state.generation = state
        .generation
        .checked_add(1)
        .expect("authorization generation exhausted");
}
fn revoke(state: &mut ConnectionState, provider: &str) {
    state.aux_scopes.retain(|(p, _)| p != provider);
    state.dynamic_providers.remove(provider);
    let removed = state.logged.remove(provider) | state.credentials.remove(provider).is_some();
    if removed {
        advance(state);
    }
}
fn observe_catalog(state: &mut ConnectionState, catalog: &ProviderOverlaySnapshot) {
    if !same_catalog(&state.catalog, catalog) {
        state.catalog = catalog.clone();
        advance(state);
    }
}
fn same_catalog(a: &ProviderOverlaySnapshot, b: &ProviderOverlaySnapshot) -> bool {
    a.disabled == b.disabled
        && a.overrides.len() == b.overrides.len()
        && a.overrides.iter().all(|(id, x)| {
            b.overrides.get(id).is_some_and(|y| {
                x.api_type == y.api_type
                    && x.base_url == y.base_url
                    && x.headers.pairs() == y.headers.pairs()
            })
        })
}
fn credentials_changed(old: Option<&CredentialState>, credentials: &CredentialState) -> bool {
    matches!(old, Some(old) if
        old.models.len() != credentials.models.len()
            || old.models.iter().any(|(model, a)| {
                credentials
                    .models
                    .get(model)
                    .is_none_or(|b| !same_config(a, b))
            })
    )
}
fn remember(state: &mut ConnectionState, id: &str, credentials: CredentialState) {
    let existing_changed = credentials_changed(state.credentials.get(id), &credentials);
    if existing_changed {
        advance(state);
    }
    if existing_changed || !state.credentials.contains_key(id) {
        state.credentials.insert(id.into(), credentials);
    }
}
fn same_config(a: &SamplerConfig, b: &SamplerConfig) -> bool {
    a.prompt_cache == b.prompt_cache
        && a.prompt_cache_overrides == b.prompt_cache_overrides
        && same_authorization_fields(a, b)
}
fn same_authorization_fields(a: &SamplerConfig, b: &SamplerConfig) -> bool {
    (
        &a.base_url,
        &a.api_key,
        &a.model,
        a.api_backend,
        a.auth_scheme,
        &a.headers,
        a.header_values,
        &a.query_params,
        a.context_window,
        a.context_window_overridden,
        a.max_completion_tokens,
        a.max_completion_tokens_overridden,
    ) == (
        &b.base_url,
        &b.api_key,
        &b.model,
        b.api_backend,
        b.auth_scheme,
        &b.headers,
        b.header_values,
        &b.query_params,
        b.context_window,
        b.context_window_overridden,
        b.max_completion_tokens,
        b.max_completion_tokens_overridden,
    ) && (
        a.auto_compact_threshold_percent,
        a.model_discovery,
        &a.models_url,
        a.models_inherit_request_config,
        a.include_stream_options,
        a.accepts_images,
        a.generation,
        &a.provider_scope,
    ) == (
        b.auto_compact_threshold_percent,
        b.model_discovery,
        &b.models_url,
        b.models_inherit_request_config,
        b.include_stream_options,
        b.accepts_images,
        b.generation,
        &b.provider_scope,
    )
}
fn validate_config(provider: &str, config: &SamplerConfig) -> Result<(), AuthError> {
    if config.provider_scope.provider_id != provider
        || config.model.is_empty()
        || config.validate_provider_scope().is_err()
    {
        return Err(AuthError::InvalidConfiguration);
    }
    sampler::validate_http_url(&config.base_url).map_err(|_| AuthError::InvalidConfiguration)?;
    if let Some(url) = &config.models_url {
        sampler::validate_http_url(url).map_err(|_| AuthError::InvalidConfiguration)?;
    }
    for (name, value) in &config.headers {
        if sampler::is_protected_header_name(name) {
            return Err(AuthError::InvalidConfiguration);
        }
        let checked_value = match config.header_values {
            sampler::HeaderValues::Literal => value.as_str(),
            sampler::HeaderValues::Config => "",
        };
        sampler::validate_header(name, checked_value)
            .map_err(|_| AuthError::InvalidConfiguration)?;
    }
    if config.auth_scheme != protocol::AuthScheme::None
        && config
            .api_key
            .as_deref()
            .is_none_or(|key| key.trim().is_empty())
    {
        return Err(AuthError::AuthRequired);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_sampler_config(
        provider: &str,
        headers: Vec<(String, String)>,
        header_values: sampler::HeaderValues,
    ) -> SamplerConfig {
        SamplerConfig {
            base_url: "https://configured.example/v1".into(),
            api_key: None,
            model: "m".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers,
            header_values,
            command_cwd: None,
            query_params: Vec::new(),
            context_window: 64_000,
            context_window_overridden: true,
            max_completion_tokens: 2_048,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            generation: 0,
            provider_scope: ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                provider,
                "m",
            ),
        }
    }

    #[test]
    fn headers_auth_comparison_binding_and_validation() {
        let headers = vec![("X-Tok".to_string(), "ENV_NAME".to_string())];
        let literal = test_sampler_config("named", headers.clone(), sampler::HeaderValues::Literal);
        let config = test_sampler_config("named", headers.clone(), sampler::HeaderValues::Config);

        assert!(!same_authorization_fields(&literal, &config));
        assert!(!same_config(&literal, &config));
        assert!(same_authorization_fields(&literal, &literal));
        assert!(same_authorization_fields(&config, &config));

        let overlay = ProviderEndpointOverride {
            api_type: "chat_completions".into(),
            base_url: "https://configured.example/v1".into(),
            headers: crate::SecretHeaders::from_pairs(headers),
        };
        let literal_creds = CredentialState::new("named", vec![literal.clone()]).unwrap();
        let config_creds = CredentialState::new("named", vec![config.clone()]).unwrap();
        assert!(validate_discovery_binding("named", &overlay, &literal_creds).is_ok());
        assert_eq!(
            validate_discovery_binding("named", &overlay, &config_creds),
            Err(AuthError::AuthRequired)
        );

        struct FlipToConfigSource;
        impl CredentialSource for FlipToConfigSource {
            fn reload(&self, _: &str) -> Result<CredentialState, AuthError> {
                Err(AuthError::InvalidProvider)
            }
            fn configure_discovered_cache(
                &self,
                _: &str,
                mut state: CredentialState,
            ) -> Result<CredentialState, AuthError> {
                for cfg in state.models.values_mut() {
                    cfg.header_values = sampler::HeaderValues::Config;
                }
                Ok(state)
            }
        }
        assert_eq!(
            apply_discovered_cache(&FlipToConfigSource, "named", &overlay, &literal_creds)
                .unwrap_err(),
            AuthError::AuthRequired
        );

        // validate_config checks header names only in Config mode, and checks both name & value in Literal mode.
        let config_lazy = test_sampler_config(
            "named",
            vec![
                ("X-Dyn".into(), "!echo \"line1\nline2\"".into()),
                ("X-Utf8".into(), "café".into()),
            ],
            sampler::HeaderValues::Config,
        );
        assert!(validate_config("named", &config_lazy).is_ok());

        let config_bad_name = test_sampler_config(
            "named",
            vec![("bad name".into(), "ok".into())],
            sampler::HeaderValues::Config,
        );
        assert_eq!(
            validate_config("named", &config_bad_name),
            Err(AuthError::InvalidConfiguration)
        );

        let literal_bad_val = test_sampler_config(
            "named",
            vec![("X-Bad".into(), "bad\nval".into())],
            sampler::HeaderValues::Literal,
        );
        assert_eq!(
            validate_config("named", &literal_bad_val),
            Err(AuthError::InvalidConfiguration)
        );
    }

    #[test]
    fn refresh_allowed_is_deterministic_for_mixed_model_policies() {
        let mk = |model: &str, discovery: bool| {
            let mut cfg = test_sampler_config("named", vec![], sampler::HeaderValues::Literal);
            cfg.model = model.into();
            cfg.provider_scope.model = model.into();
            cfg.model_discovery = discovery;
            cfg
        };

        let mut state = ConnectionState::default();
        assert!(!refresh_allowed_locked(&state, "named", "unknown"));

        state.dynamic_providers.insert("named".into());
        assert!(refresh_allowed_locked(&state, "named", "unknown"));
        state.dynamic_providers.clear();

        // Mixed policy: order must not matter (a=true, z=false vs a=false, z=true).
        for (a_disc, z_disc) in [(true, false), (false, true)] {
            state.credentials.insert(
                "named".into(),
                CredentialState::new("named", vec![mk("a", a_disc), mk("z", z_disc)]).unwrap(),
            );
            assert_eq!(refresh_allowed_locked(&state, "named", "a"), a_disc);
            assert_eq!(refresh_allowed_locked(&state, "named", "z"), z_disc);
            assert!(!refresh_allowed_locked(&state, "named", "unknown"));
        }

        state.credentials.insert(
            "named".into(),
            CredentialState::new("named", vec![mk("a", true), mk("z", true)]).unwrap(),
        );
        assert!(refresh_allowed_locked(&state, "named", "unknown"));

        state.credentials.insert(
            "named".into(),
            CredentialState::new("named", vec![mk("a", false), mk("z", false)]).unwrap(),
        );
        assert!(!refresh_allowed_locked(&state, "named", "unknown"));
    }

    #[tokio::test]
    async fn commit_discovered_windows_skips_disabled_or_replaced_overlay() {
        let overlay = ProviderEndpointOverride {
            api_type: "chat_completions".into(),
            base_url: "https://old.example/v1".into(),
            headers: crate::SecretHeaders::from_pairs(vec![]),
        };
        let mut cfg_a = test_sampler_config("named", vec![], sampler::HeaderValues::Literal);
        cfg_a.model = "a".into();
        cfg_a.provider_scope.model = "a".into();
        let mut cfg_b = test_sampler_config("named", vec![], sampler::HeaderValues::Literal);
        cfg_b.model = "b".into();
        cfg_b.provider_scope.model = "b".into();
        let creds = CredentialState::new("named", vec![cfg_a, cfg_b]).unwrap();
        let cards = BTreeMap::from([
            (
                "a".into(),
                sampler::WindowCard {
                    catalog: Some(32_000),
                    ..Default::default()
                },
            ),
            (
                "b".into(),
                sampler::WindowCard {
                    catalog: Some(64_000),
                    ..Default::default()
                },
            ),
        ]);
        let now = tokio::time::Instant::now();

        // Disabled between snapshot and catalog.update: writes nothing.
        let catalog = Arc::new(CatalogAccess::default());
        ProviderOverlay::new(catalog.clone()).replace_prepared("named", overlay.clone());
        catalog.set_provider_disabled("named", true);
        assert!(commit_discovered_windows(
            &catalog,
            "named",
            &overlay,
            cards.clone(),
            &creds,
            3,
            now
        )
        .is_none());
        let snap = catalog.snapshot();
        assert!(!snap.windows.contains_key("named"));
        assert!(!snap.observed.contains_key("named"));

        // Replaced between snapshot and catalog.update: writes nothing.
        let catalog = Arc::new(CatalogAccess::default());
        let po = ProviderOverlay::new(catalog.clone());
        po.replace_prepared("named", overlay.clone());
        po.replace(
            "named",
            "chat_completions",
            "https://new.example/v1",
            vec![],
        )
        .unwrap();
        assert!(commit_discovered_windows(
            &catalog,
            "named",
            &overlay,
            cards.clone(),
            &creds,
            3,
            now
        )
        .is_none());
        let snap = catalog.snapshot();
        assert!(!snap.windows.contains_key("named"));
        assert!(!snap.observed.contains_key("named"));

        // Matching overlay with restricted models: commits filtered cards and observed atomically.
        let catalog = Arc::new(CatalogAccess::default());
        ProviderOverlay::new(catalog.clone()).replace_prepared("named", overlay.clone());
        catalog.update(|s| {
            s.models.insert("named".into(), vec!["a".into()]);
        });
        let committed =
            commit_discovered_windows(&catalog, "named", &overlay, cards, &creds, 3, now)
                .expect("matching overlay commits");
        assert_eq!(committed.keys().cloned().collect::<Vec<_>>(), vec!["a"]);
        let snap = catalog.snapshot();
        assert_eq!(snap.windows["named"], committed);
        assert_eq!(snap.observed["named"], (3, now));
    }
}
