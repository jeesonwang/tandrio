//! Per-turn sampling authority. Secrets remain in immutable, non-debug snapshots.
//!
//! A connection's trusted credential loader owns `SamplingAuthority`; consumers
//! receive only its opaque owner and handle-bound permits. `begin_turn` must read
//! the current source, not cached login flags. New children/queued turns call it
//! again. Dropping a permit ends the caller's turn; already submitted requests
//! retain only the snapshot needed to finish that request and its retries.
use crate::SamplerConfig;
use protocol::ProviderScope;
use std::fmt;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio_util::sync::CancellationToken;

static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct SamplingOwner {
    identity: Arc<()>,
    id: u64,
}
impl SamplingOwner {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}
impl fmt::Debug for SamplingOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SamplingOwner(<opaque>)")
    }
}

/// Kept by the trusted credential source, never returned by `SamplingAccess`.
pub struct SamplingAuthority {
    identity: Arc<()>,
    id: u64,
}
impl Default for SamplingAuthority {
    fn default() -> Self {
        Self {
            identity: Arc::new(()),
            id: NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}
impl SamplingAuthority {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn owner(&self) -> SamplingOwner {
        SamplingOwner {
            identity: self.identity.clone(),
            id: self.id,
        }
    }
    /// Issue a new turn after the caller has validated the actual credential source.
    pub fn issue(
        &self,
        auth_generation: u64,
        config: SamplerConfig,
    ) -> Result<SamplingPermit, SamplingAccessError> {
        config
            .validate_provider_scope()
            .map_err(|_| SamplingAccessError::ScopeMismatch)?;
        let replay_scope = config.provider_scope.clone();
        Ok(self.issue_validated(auth_generation, config, replay_scope))
    }

    /// Use the configured name for authorization and the actual endpoint for
    /// replaying opaque provider state. Only the trusted source issues permits.
    pub fn issue_for_endpoint(
        &self,
        auth_generation: u64,
        config: SamplerConfig,
    ) -> Result<SamplingPermit, SamplingAccessError> {
        config
            .validate_provider_scope()
            .map_err(|_| SamplingAccessError::ScopeMismatch)?;
        let replay_scope = crate::derive_provider_scope(
            config.api_backend,
            None,
            config.model.clone(),
            &config.base_url,
        )
        .map_err(|_| SamplingAccessError::ScopeMismatch)?;
        Ok(self.issue_validated(auth_generation, config, replay_scope))
    }

    fn issue_validated(
        &self,
        auth_generation: u64,
        config: SamplerConfig,
        replay_scope: ProviderScope,
    ) -> SamplingPermit {
        SamplingPermit {
            snapshot: Arc::new(PermitSnapshot {
                owner: self.owner(),
                auth_generation,
                config,
                replay_scope,
                windows: None,
            }),
            handle: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SamplingAccessError {
    #[error("authentication required")]
    AuthRequired,
    #[error("sampling permit scope mismatch")]
    ScopeMismatch,
    #[error("sampling permit owner mismatch")]
    OwnerMismatch,
    #[error("sampling permit belongs to another turn executor")]
    ExecutorMismatch,
    #[error("sampler unavailable")]
    Unavailable,
    #[error("content budget exceeded")]
    ContentBudgetExceeded,
}

#[derive(Clone, Debug)]
pub struct DirectorySeed {
    pub auth_generation: u64,
    pub observed_at: tokio::time::Instant,
    pub cards: std::collections::BTreeMap<String, crate::WindowCard>,
    pub refresh_allowed: bool,
}

pub trait SamplingAccess: Send + Sync {
    fn owner(&self) -> SamplingOwner;
    /// Whether an automatic child route is already authorized for ordinary sampling.
    /// This check must not log in, issue a permit or promote an auxiliary grant.
    fn allows_child_model(&self, _provider: &str, _model: &str) -> bool {
        false
    }
    fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError>;
    /// Revalidate discovery publication against current login/source generation.
    /// This does not invalidate already started model turns.
    fn is_current(&self, permit: &SamplingPermit) -> bool;
    /// Authorized overlay window metadata for session-local seeding without
    /// triggering credential resolution.
    fn directory_seed(&self, _scope: &ProviderScope) -> Option<DirectorySeed> {
        None
    }
    /// Refresh authorized directory metadata for the caller's session only.
    fn refresh_directory<'a>(
        &'a self,
        _permit: &'a SamplingPermit,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<crate::DiscoveredModel>, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { Err("directory unavailable".into()) })
    }
}

pub(crate) fn card_window_fresh(
    card: Option<&crate::WindowCard>,
    observed_at: tokio::time::Instant,
    now: tokio::time::Instant,
) -> bool {
    now.saturating_duration_since(observed_at) < crate::windows::TTL
        && card.is_some_and(|card| {
            card.catalog.is_some_and(|n| n > 0)
                || (card.runtime.is_some_and(|n| n > 0) && !card.unloaded)
        })
}

fn batch_from_cards(
    cards: &std::collections::BTreeMap<String, crate::WindowCard>,
    active_model: &str,
    max_completion_tokens: Option<u32>,
) -> crate::models::DiscoveryBatch {
    let active = crate::models::ModelCapabilities {
        context_window: cards.get(active_model).and_then(|card| {
            (!card.unloaded)
                .then_some(card.runtime)
                .flatten()
                .or(card.catalog)
                .filter(|&n| n > 0)
        }),
        max_completion_tokens: max_completion_tokens.filter(|&n| n > 0),
        supports_parallel_tool_calls: None,
    };
    crate::models::DiscoveryBatch {
        cards: cards.clone(),
        active,
    }
}

fn batch_from_discovered(
    models: &[crate::DiscoveredModel],
    active_model: &str,
) -> crate::models::DiscoveryBatch {
    let cards: std::collections::BTreeMap<String, crate::WindowCard> = models
        .iter()
        .map(|model| (model.id.clone(), model.card))
        .collect();
    let max_out = models
        .iter()
        .find(|model| model.id == active_model)
        .and_then(|model| model.max_completion_tokens);
    batch_from_cards(&cards, active_model, max_out)
}

/// Deliberately not Clone: one caller owns a turn and borrows it for samples.
/// Credentials and endpoint are immutable; non-secret windows resolve once for
/// this source generation, including permits issued before discovery completes.
pub struct SamplingPermit {
    pub(crate) snapshot: Arc<PermitSnapshot>,
    pub(crate) handle: Option<Arc<()>>,
}
impl SamplingPermit {
    /// Project a display name against this attempt's immutable credentials.
    pub fn diagnostic_provider<'a>(&self, id: &'a str) -> &'a str {
        self.snapshot.config.diagnostic_provider(id)
    }

    /// Project only the public identifiers of this immutable execution endpoint.
    pub fn cache_trace_fields(
        &self,
        session_id: &str,
        raw: Option<&str>,
        wire: Option<&str>,
    ) -> crate::CacheTraceFields {
        self.snapshot
            .config
            .cache_trace_fields(session_id, raw, wire)
    }
    pub fn scope(&self) -> &ProviderScope {
        &self.snapshot.config.provider_scope
    }
    /// Scope of provider state accepted and emitted by this exact endpoint.
    pub fn replay_scope(&self) -> &ProviderScope {
        &self.snapshot.replay_scope
    }
    pub fn child_cache_pinned_seed(&self) -> Option<String> {
        self.snapshot.config.child_cache_pinned_seed()
    }
    /// Check the exact public route preferences against this request's credentials.
    pub fn can_persist_cache_overrides(&self, local: &protocol::PromptCacheOverrides) -> bool {
        crate::EndpointRedactor::can_persist_cache_overrides(
            local,
            self.snapshot.config.header_values,
            &self.snapshot.config.headers,
            || crate::EndpointRedactor::from_config(&self.snapshot.config),
        )
    }
    pub fn prompt_cache_policy(&self) -> &protocol::PromptCachePolicy {
        &self.snapshot.config.prompt_cache
    }

    pub fn auth_generation(&self) -> u64 {
        self.snapshot.auth_generation
    }

    pub(crate) fn clone_for_revalidation(&self) -> Self {
        Self {
            snapshot: Arc::clone(&self.snapshot),
            handle: self.handle.clone(),
        }
    }
}
impl fmt::Debug for SamplingPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SamplingPermit(<redacted>)")
    }
}
pub(crate) struct PermitSnapshot {
    owner: SamplingOwner,
    pub(crate) auth_generation: u64,
    pub(crate) config: SamplerConfig,
    pub(crate) replay_scope: ProviderScope,
    windows: Option<Arc<WindowResolution>>,
}
impl PermitSnapshot {
    pub(crate) fn source_fingerprint(&self, route: &str, endpoint_generation: u64) -> [u8; 32] {
        let mut input = crate::windows::SourceKeyInput::from_config(
            route,
            &self.config,
            crate::windows::AuthOrigin::Guarded {
                owner_id: self.owner.id(),
                generation: self.auth_generation,
                api_key: self.config.api_key.as_deref(),
            },
        );
        input.endpoint_generation = endpoint_generation;
        crate::windows::source_fingerprint(&input)
    }

    /// Called in actor submission order, before asynchronous resolution starts.
    pub(crate) fn cache_limit(
        &self,
        endpoint_generation: u64,
    ) -> crate::messages_cache::CacheLimit {
        let state = self
            .windows
            .as_ref()
            .expect("a handle-bound permit carries resolution state");
        let mut slot = state.cache_limit.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((epoch, limit)) = slot.as_ref() {
            if *epoch == endpoint_generation {
                return limit.clone();
            }
        }
        let limit = crate::messages_cache::CacheLimit::default();
        *slot = Some((endpoint_generation, limit.clone()));
        limit
    }
}

pub(crate) struct GuardedAccess {
    pub(crate) source: Arc<dyn SamplingAccess>,
    pub(crate) identity: Arc<()>,
    pub(crate) scope: std::sync::Mutex<ProviderScope>,
    owner: SamplingOwner,
    resolution: std::sync::Mutex<Option<ResolutionSlot>>,
    pub(crate) stop: CancellationToken,
}
struct ResolutionSlot {
    source_fingerprint: [u8; 32],
    replay_scope: ProviderScope,
    auth_generation: u64,
    scope: ProviderScope,
    state: Arc<WindowResolution>,
}
type CacheLimitSlot = Arc<std::sync::Mutex<Option<(u64, crate::messages_cache::CacheLimit)>>>;
struct WindowResolution {
    cache_limit: CacheLimitSlot,
    started: AtomicBool,
    ready: tokio::sync::watch::Sender<Option<ResolvedWindows>>,
}
#[derive(Clone)]
struct ResolvedWindows {
    context: u64,
    output: u32,
    discovered_context: Option<u64>,
    discovered_output: Option<u32>,
    batch: Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
}
impl ResolvedWindows {
    fn from_config(
        config: &SamplerConfig,
        batch: Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
    ) -> Self {
        let capabilities = batch
            .as_ref()
            .map(|(batch, _)| batch.active)
            .unwrap_or_default();
        Self {
            context: config.context_window,
            output: config.max_completion_tokens,
            discovered_context: (!config.context_window_overridden)
                .then_some(capabilities.context_window)
                .flatten()
                .filter(|&w| w > 0),
            discovered_output: (!config.max_completion_tokens_overridden)
                .then_some(capabilities.max_completion_tokens)
                .flatten()
                .filter(|&m| m > 0),
            batch,
        }
    }
    fn apply(&self, config: &mut SamplerConfig) {
        config.context_window = self.context;
        config.max_completion_tokens = self.output;
    }
    fn discovered(&self) -> (Option<u64>, Option<u32>) {
        (self.discovered_context, self.discovered_output)
    }
}
impl WindowResolution {
    fn new(cache_limit: CacheLimitSlot) -> Self {
        Self {
            cache_limit,
            started: AtomicBool::new(false),
            ready: tokio::sync::watch::channel(None).0,
        }
    }
    fn finish(&self, value: ResolvedWindows) {
        self.ready.send_if_modified(|ready| {
            if ready.is_some() {
                false
            } else {
                *ready = Some(value);
                true
            }
        });
    }
    fn relinquish(&self) {
        // Read and release the watch borrow before taking its write lock.
        let incomplete = self.ready.borrow().is_none();
        if incomplete {
            self.started.store(false, Ordering::Release);
            // Notify even though the value remains None: waiters must retry
            // claiming leadership after a cancelled owner's future is dropped.
            self.ready.send_modify(|_| {});
        }
    }
}
struct ResolutionLeader {
    state: Arc<WindowResolution>,
}
impl Drop for ResolutionLeader {
    fn drop(&mut self) {
        self.state.relinquish();
    }
}
impl GuardedAccess {
    pub(crate) fn new(source: Arc<dyn SamplingAccess>, scope: ProviderScope) -> Self {
        Self {
            owner: source.owner(),
            source,
            identity: Arc::new(()),
            scope: std::sync::Mutex::new(scope),
            resolution: std::sync::Mutex::new(None),
            stop: CancellationToken::new(),
        }
    }
    pub(crate) fn owner_id(&self) -> u64 {
        self.owner.id()
    }
    pub(crate) fn reset_resolution(&self) {
        let mut slot = self.resolution.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = slot.as_mut() {
            // Preserve the shared cache_limit slot for the same (auth_generation, scope, replay_scope).
            let cache_limit = Arc::clone(&existing.state.cache_limit);
            existing.state = Arc::new(WindowResolution::new(cache_limit));
        }
    }
    pub(crate) fn validate(
        &self,
        permit: &SamplingPermit,
        scope: &ProviderScope,
    ) -> Result<(), SamplingAccessError> {
        if !Arc::ptr_eq(&self.owner.identity, &permit.snapshot.owner.identity) {
            return Err(SamplingAccessError::OwnerMismatch);
        }
        if permit.scope() != scope {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        Ok(())
    }
    pub(crate) fn begin(
        &self,
        scope: &ProviderScope,
    ) -> Result<SamplingPermit, SamplingAccessError> {
        // One-shot executors have no endpoint transitions.
        self.begin_at(scope, 0, None)
    }

    pub(crate) fn begin_at(
        &self,
        scope: &ProviderScope,
        endpoint_generation: u64,
        bound: Option<Arc<PermitSnapshot>>,
    ) -> Result<SamplingPermit, SamplingAccessError> {
        let mut permit = match bound {
            Some(snapshot) => SamplingPermit {
                snapshot,
                handle: Some(self.identity.clone()),
            },
            None => self.source.begin_turn(scope)?,
        };
        self.validate(&permit, scope)?;
        if !self.source.is_current(&permit) {
            return Err(SamplingAccessError::AuthRequired);
        }
        // The authority's config generation can stay fixed across route updates.
        // Dynamic headers must use the actor's generation even for an existing turn.
        let source_fingerprint = permit
            .snapshot
            .source_fingerprint(&scope.provider_id, endpoint_generation);
        let mut slot = self.resolution.lock().unwrap_or_else(|p| p.into_inner());
        if !slot.as_ref().is_some_and(|slot| {
            slot.source_fingerprint == source_fingerprint
                && slot.auth_generation == permit.auth_generation()
                && &slot.scope == scope
                && slot.replay_scope == *permit.replay_scope()
        }) {
            *slot = Some(ResolutionSlot {
                source_fingerprint,
                replay_scope: permit.replay_scope().clone(),
                auth_generation: permit.auth_generation(),
                scope: scope.clone(),
                state: Arc::new(WindowResolution::new(CacheLimitSlot::default())),
            });
        }
        let state = slot.as_ref().expect("resolution initialized").state.clone();
        drop(slot);
        if !permit
            .snapshot
            .windows
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &state))
        {
            permit.snapshot = Arc::new(PermitSnapshot {
                owner: permit.snapshot.owner.clone(),
                auth_generation: permit.auth_generation(),
                config: permit.snapshot.config.clone(),
                replay_scope: permit.snapshot.replay_scope.clone(),
                windows: Some(state),
            });
        }
        // Binding is performed here, never by the caller or credential source.
        permit.handle = Some(self.identity.clone());
        Ok(permit)
    }
    pub(crate) fn current_snapshot(&self, snapshot: &Arc<PermitSnapshot>) -> bool {
        self.source.is_current(&SamplingPermit {
            snapshot: snapshot.clone(),
            handle: Some(self.identity.clone()),
        })
    }
    /// Resolve only non-secret windows. Endpoint/key/headers stay exactly as
    /// issued, even if logout or another generation arrives while waiting.
    pub(crate) async fn resolve_config(
        &self,
        snapshot: Arc<PermitSnapshot>,
        client: &crate::client::SamplingHttpClient,
    ) -> (
        SamplerConfig,
        Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
        (Option<u64>, Option<u32>),
    ) {
        let mut config = snapshot.config.clone();
        let Some(state) = snapshot.windows.as_ref() else {
            return (config, None, (None, None));
        };
        // Subscribe before inspecting/claiming so cancelled-leader wakeups
        // cannot be lost between the state check and the async wait.
        let mut ready = state.ready.subscribe();
        loop {
            if let Some(windows) = ready.borrow_and_update().clone() {
                windows.apply(&mut config);
                return (config, windows.batch.clone(), windows.discovered());
            }
            if state
                .started
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let _leader = ResolutionLeader {
                    state: state.clone(),
                };
                let mut batch = None;
                if !self.stop.is_cancelled() && self.current_snapshot(&snapshot) {
                    let seed = self.source.directory_seed(&config.provider_scope);
                    if let Some(seed) = seed {
                        if seed.auth_generation == snapshot.auth_generation {
                            let now = tokio::time::Instant::now();
                            let active_fresh = card_window_fresh(
                                seed.cards.get(&config.model),
                                seed.observed_at,
                                now,
                            );
                            if active_fresh
                                || !seed.refresh_allowed
                                || config.context_window_overridden
                            {
                                let seeded = batch_from_cards(&seed.cards, &config.model, None);
                                if active_fresh {
                                    crate::models::apply_model_capabilities(
                                        &mut config,
                                        seeded.active,
                                    );
                                }
                                batch = Some((Arc::new(seeded), seed.observed_at));
                            } else {
                                let permit = SamplingPermit {
                                    snapshot: snapshot.clone(),
                                    handle: Some(self.identity.clone()),
                                };
                                tokio::select! {
                                    _ = self.stop.cancelled() => {},
                                    res = tokio::time::timeout(
                                        std::time::Duration::from_secs(3),
                                        self.source.refresh_directory(&permit),
                                    ) => {
                                        if let Ok(Ok(models)) = res {
                                            let fetched_at = tokio::time::Instant::now();
                                            let fetched = batch_from_discovered(&models, &config.model);
                                            crate::models::apply_model_capabilities(
                                                &mut config,
                                                fetched.active,
                                            );
                                            batch = Some((Arc::new(fetched), fetched_at));
                                        }
                                    },
                                }
                            }
                        }
                    } else {
                        tokio::select! {
                            _ = self.stop.cancelled() => {},
                            res = tokio::time::timeout(
                                std::time::Duration::from_secs(3),
                                crate::models::discover_catalog_batch_with_client(&config, client),
                            ) => {
                                if let Ok(Some(fetched)) = res {
                                    let fetched_at = tokio::time::Instant::now();
                                    crate::models::apply_model_capabilities(&mut config, fetched.active);
                                    batch = Some((Arc::new(fetched), fetched_at));
                                }
                            },
                        }
                    }
                }
                // Only a completed attempt (including bounded network/timeout
                // fallback) becomes final. Single-request cancellation drops
                // the leader above and leaves this generation retryable.
                state.finish(ResolvedWindows::from_config(&config, batch));
            } else if ready.changed().await.is_err() {
                unreachable!("window state owns sender");
            }
        }
    }
    /// Fetch fresh directory/catalog window metadata bypassing `WindowResolution.ready`.
    /// Only window cards are returned; callers must not overwrite output caps or
    /// parallel tool-call settings during recheck writeback.
    pub(crate) async fn recheck_config(
        &self,
        snapshot: Arc<PermitSnapshot>,
        client: &crate::client::SamplingHttpClient,
    ) -> (
        SamplerConfig,
        Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
        Option<u64>,
    ) {
        let config = snapshot.config.clone();
        if self.stop.is_cancelled() || !self.current_snapshot(&snapshot) {
            return (config, None, None);
        }
        let batch = if let Some(seed) = self.source.directory_seed(&config.provider_scope) {
            if seed.auth_generation != snapshot.auth_generation
                || !seed.refresh_allowed
                || config.context_window_overridden
            {
                None
            } else {
                let permit = SamplingPermit {
                    snapshot: snapshot.clone(),
                    handle: Some(self.identity.clone()),
                };
                tokio::select! {
                    _ = self.stop.cancelled() => None,
                    res = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        self.source.refresh_directory(&permit),
                    ) => {
                        if let Ok(Ok(models)) = res {
                            let fetched_at = tokio::time::Instant::now();
                            let fetched = batch_from_discovered(&models, &config.model);
                            Some((Arc::new(fetched), fetched_at))
                        } else {
                            None
                        }
                    }
                }
            }
        } else if !crate::models::can_discover(&config) || config.context_window_overridden {
            None
        } else {
            tokio::select! {
                _ = self.stop.cancelled() => None,
                res = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    crate::models::discover_catalog_batch_with_client(&config, client),
                ) => {
                    if let Ok(Some(fetched)) = res {
                        let fetched_at = tokio::time::Instant::now();
                        Some((Arc::new(fetched), fetched_at))
                    } else {
                        None
                    }
                }
            }
        };
        let discovered_context = (!config.context_window_overridden)
            .then(|| {
                batch
                    .as_ref()
                    .and_then(|(b, _)| b.active.context_window)
                    .filter(|&w| w > 0)
            })
            .flatten();
        (config, batch, discovered_context)
    }
    pub(crate) fn validate_submission(
        &self,
        permit: &SamplingPermit,
        scope: &ProviderScope,
    ) -> Result<(), SamplingAccessError> {
        self.validate(permit, permit.scope())?;
        if permit.replay_scope() != scope {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        if !permit
            .handle
            .as_ref()
            .is_some_and(|id| Arc::ptr_eq(id, &self.identity))
        {
            return Err(SamplingAccessError::ExecutorMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    struct RotatingSource {
        authority: SamplingAuthority,
        state: Mutex<(u64, SamplerConfig)>,
    }

    impl SamplingAccess for RotatingSource {
        fn owner(&self) -> SamplingOwner {
            self.authority.owner()
        }
        fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
            let (gen, cfg) = self.state.lock().unwrap().clone();
            if &cfg.provider_scope != scope {
                return Err(SamplingAccessError::ScopeMismatch);
            }
            self.authority.issue(gen, cfg)
        }
        fn is_current(&self, permit: &SamplingPermit) -> bool {
            let (gen, cfg) = self.state.lock().unwrap().clone();
            gen == permit.auth_generation() && &cfg.provider_scope == permit.scope()
        }
    }

    async fn twice_gated_models() -> (
        String,
        tokio::sync::mpsc::Receiver<usize>,
        Arc<tokio::sync::Semaphore>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/models", listener.local_addr().unwrap());
        let (entered_tx, entered) = tokio::sync::mpsc::channel(2);
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let signal = release.clone();
        let task = tokio::spawn(async move {
            let mut handlers = Vec::new();
            for ordinal in 1..=2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let entered = entered_tx.clone();
                let signal = signal.clone();
                handlers.push(tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut chunk = [0; 1024];
                    while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = stream.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&chunk[..n]);
                    }
                    entered.send(ordinal).await.unwrap();
                    signal.acquire().await.unwrap().forget();
                    let body = r#"{"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                }));
            }
            for handler in handlers {
                handler.await.unwrap();
            }
        });
        (url, entered, release, task)
    }

    #[tokio::test]
    async fn cancelled_resolution_leader_wakes_existing_waiter_without_fallback() {
        let (url, mut entered, release, gate) = twice_gated_models().await;
        let cfg = SamplerConfig {
            base_url: "http://127.0.0.1:9".into(),
            api_key: None,
            model: "m".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: crate::DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: 8192,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: true,
            models_url: Some(url),
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            generation: 0,
            provider_scope: ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "configured-provider",
                "m",
            ),
        };
        let source = Arc::new(RotatingSource {
            authority: SamplingAuthority::new(),
            state: Mutex::new((1, cfg.clone())),
        });
        let access = Arc::new(GuardedAccess::new(source, cfg.provider_scope.clone()));
        let leader_permit = access.begin(&cfg.provider_scope).unwrap();
        let waiter_permit = access.begin(&cfg.provider_scope).unwrap();
        let client = crate::client::sampling_client();

        let leader_cancel = CancellationToken::new();
        let leader = tokio::spawn({
            let access = access.clone();
            let snapshot = leader_permit.snapshot.clone();
            let client = client.clone();
            let cancel = leader_cancel.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    res = access.resolve_config(snapshot, &client) => Some(res),
                }
            }
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), entered.recv())
                .await
                .unwrap(),
            Some(1)
        );
        let waiter = tokio::spawn({
            let access = access.clone();
            let snapshot = waiter_permit.snapshot.clone();
            async move { access.resolve_config(snapshot, &client).await }
        });
        tokio::task::yield_now().await;
        leader_cancel.cancel();
        assert!(leader.await.unwrap().is_none());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), entered.recv())
                .await
                .unwrap(),
            Some(2)
        );
        release.add_permits(2);
        gate.await.unwrap();
        let (resolved, _batch, discovered) = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.context_window, 64000);
        assert_eq!(resolved.max_completion_tokens, 2048);
        assert_eq!(discovered, (Some(64000), Some(2048)));
    }

    async fn sequential_models(bodies: Vec<&'static str>) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/models", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            for body in bodies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, task)
    }

    #[tokio::test]
    async fn reset_resolution_preserves_and_shares_cache_limit_while_clearing_discovery() {
        use crate::messages_cache::MessagesCacheFormat;
        let (url, server) = sequential_models(vec![
            r#"{"data":[{"id":"m","context_window":64000,"max_completion_tokens":2048}]}"#,
            r#"{"data":[{"id":"m","context_window":32000,"max_completion_tokens":1024}]}"#,
        ])
        .await;
        let cfg = SamplerConfig {
            base_url: "http://127.0.0.1:9".into(),
            api_key: None,
            model: "m".into(),
            api_backend: protocol::ApiBackend::Messages,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: crate::DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: 8192,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: true,
            models_url: Some(url),
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            generation: 0,
            provider_scope: ProviderScope::new(
                protocol::ApiBackend::Messages,
                "configured-provider",
                "m",
            ),
        };
        let source = Arc::new(RotatingSource {
            authority: SamplingAuthority::new(),
            state: Mutex::new((1, cfg.clone())),
        });
        let access = Arc::new(GuardedAccess::new(
            source.clone(),
            cfg.provider_scope.clone(),
        ));
        let client = crate::client::sampling_client();

        let old = access.begin(&cfg.provider_scope).unwrap();
        let old_limit = old.snapshot.cache_limit(0);
        old_limit.confirm(MessagesCacheFormat::Basic);

        let (first, _, first_discovered) =
            access.resolve_config(old.snapshot.clone(), &client).await;
        assert_eq!(first.context_window, 64000);
        assert_eq!(first_discovered, (Some(64000), Some(2048)));

        access.reset_resolution();

        let next = access.begin(&cfg.provider_scope).unwrap();
        let next_limit = next.snapshot.cache_limit(0);
        assert_eq!(next_limit.format(), MessagesCacheFormat::Basic);
        next_limit.confirm(MessagesCacheFormat::Disabled);
        assert_eq!(old_limit.format(), MessagesCacheFormat::Disabled);
        assert_eq!(
            old.snapshot.cache_limit(0).format(),
            MessagesCacheFormat::Disabled
        );

        let (second, _, second_discovered) =
            access.resolve_config(next.snapshot.clone(), &client).await;
        assert_eq!(second.context_window, 32000);
        assert_eq!(second.max_completion_tokens, 1024);
        assert_eq!(second_discovered, (Some(32000), Some(1024)));

        // A new auth generation still isolates into a fresh CacheLimit.
        *source.state.lock().unwrap() = (2, cfg.clone());
        let rotated = access.begin(&cfg.provider_scope).unwrap();
        assert_eq!(
            rotated.snapshot.cache_limit(0).format(),
            MessagesCacheFormat::Full
        );

        server.await.unwrap();
    }
}
