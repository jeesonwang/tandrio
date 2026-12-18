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
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct SamplingOwner(Arc<()>);
impl fmt::Debug for SamplingOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SamplingOwner(<opaque>)")
    }
}

/// Kept by the trusted credential source, never returned by `SamplingAccess`.
#[derive(Default)]
pub struct SamplingAuthority {
    identity: Arc<()>,
}
impl SamplingAuthority {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn owner(&self) -> SamplingOwner {
        SamplingOwner(self.identity.clone())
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
}

/// Deliberately not Clone: one caller owns a turn and borrows it for samples.
/// Credentials and endpoint are immutable; non-secret windows resolve once for
/// this source generation, including permits issued before discovery completes.
pub struct SamplingPermit {
    pub(crate) snapshot: Arc<PermitSnapshot>,
    pub(crate) handle: Option<Arc<()>>,
}
impl SamplingPermit {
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
    replay_scope: ProviderScope,
    auth_generation: u64,
    scope: ProviderScope,
    state: Arc<WindowResolution>,
}
struct WindowResolution {
    cache_limit: std::sync::Mutex<Option<(u64, crate::messages_cache::CacheLimit)>>,
    started: AtomicBool,
    ready: tokio::sync::watch::Sender<Option<ResolvedWindows>>,
}
#[derive(Clone, Copy)]
struct ResolvedWindows {
    context: u64,
    output: u32,
    discovered_context: Option<u64>,
    discovered_output: Option<u32>,
}
impl ResolvedWindows {
    fn from_config(config: &SamplerConfig, capabilities: crate::models::ModelCapabilities) -> Self {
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
        }
    }
    fn apply(self, config: &mut SamplerConfig) {
        config.context_window = self.context;
        config.max_completion_tokens = self.output;
    }
    fn discovered(self) -> (Option<u64>, Option<u32>) {
        (self.discovered_context, self.discovered_output)
    }
}
impl WindowResolution {
    fn new() -> Self {
        Self {
            cache_limit: Default::default(),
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
    pub(crate) fn validate(
        &self,
        permit: &SamplingPermit,
        scope: &ProviderScope,
    ) -> Result<(), SamplingAccessError> {
        if !Arc::ptr_eq(&self.owner.0, &permit.snapshot.owner.0) {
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
        let mut permit = self.source.begin_turn(scope)?;
        self.validate(&permit, scope)?;
        if !self.source.is_current(&permit) {
            return Err(SamplingAccessError::AuthRequired);
        }
        let mut slot = self.resolution.lock().unwrap_or_else(|p| p.into_inner());
        if !slot.as_ref().is_some_and(|slot| {
            slot.auth_generation == permit.auth_generation()
                && &slot.scope == scope
                && slot.replay_scope == *permit.replay_scope()
        }) {
            *slot = Some(ResolutionSlot {
                replay_scope: permit.replay_scope().clone(),
                auth_generation: permit.auth_generation(),
                scope: scope.clone(),
                state: Arc::new(WindowResolution::new()),
            });
        }
        let state = slot.as_ref().expect("resolution initialized").state.clone();
        permit.snapshot = Arc::new(PermitSnapshot {
            owner: permit.snapshot.owner.clone(),
            auth_generation: permit.auth_generation(),
            config: permit.snapshot.config.clone(),
            replay_scope: permit.snapshot.replay_scope.clone(),
            windows: Some(state),
        });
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
    ) -> (SamplerConfig, (Option<u64>, Option<u32>)) {
        let mut config = snapshot.config.clone();
        let Some(state) = snapshot.windows.as_ref() else {
            return (config, (None, None));
        };
        // Subscribe before inspecting/claiming so cancelled-leader wakeups
        // cannot be lost between the state check and the async wait.
        let mut ready = state.ready.subscribe();
        loop {
            if let Some(windows) = *ready.borrow_and_update() {
                windows.apply(&mut config);
                return (config, windows.discovered());
            }
            if state
                .started
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let _leader = ResolutionLeader {
                    state: state.clone(),
                };
                let mut capabilities = crate::models::ModelCapabilities::default();
                if !self.stop.is_cancelled() && self.current_snapshot(&snapshot) {
                    tokio::select! {
                        _ = self.stop.cancelled() => {},
                        res = tokio::time::timeout(std::time::Duration::from_secs(3),
                            crate::models::apply_discovered_model_capabilities_with_client(&mut config, client)) => {
                            if let Ok(caps) = res {
                                capabilities = caps;
                            }
                        },
                    }
                }
                // Only a completed attempt (including bounded network/timeout
                // fallback) becomes final. Single-request cancellation drops
                // the leader above and leaves this generation retryable.
                state.finish(ResolvedWindows::from_config(&config, capabilities));
            } else if ready.changed().await.is_err() {
                unreachable!("window state owns sender");
            }
        }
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
