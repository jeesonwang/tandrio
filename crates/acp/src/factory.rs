//! Session factory. Provider headers stay out of Debug and out of route snapshots.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chat::{ProjectionJournal, SessionDescriptor, SessionStorageLayout};
use protocol::{
    ApiBackend, AuthScheme, ContentBudget, ExecutionOwner, ThinkingLevel, WorkspaceIdentity,
};
use sampler::{
    EndpointUpdate, SamplerConfig, SamplerHandle, SamplingAccess,
    DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS,
};
use serde_json::Value;
use shell::{
    AgentHost, ChildConfigResolver, ChildSessionConfig, EventDeliveryPolicy, PersistedChildConfig,
    ReloadConfigError, RouteSnapshot, SessionHandle, SessionWiring, ToolBackends,
};
use tokio_util::sync::CancellationToken;
use tools::PermissionHandle;

use crate::client_fs::{select_file_backend_with_policy, FsCaps};
use crate::error::{AcpResult, ProtocolError};
use crate::session::{RuntimeSession, SessionPermit};
use crate::transport::ConnectionId;
use mcp::{McpServerConfig, McpWorkspaceBinding};

/// Header pairs whose Debug output is only a count.
#[derive(Clone)]
pub struct SecretHeaders {
    pairs: Vec<(String, String)>,
}

impl SecretHeaders {
    pub fn from_pairs<I>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        Self {
            pairs: pairs.into_iter().collect(),
        }
    }

    pub fn pairs(&self) -> &[(String, String)] {
        &self.pairs
    }
}

impl fmt::Debug for SecretHeaders {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretHeaders")
            .field("redacted", &self.pairs.len())
            .finish()
    }
}

#[derive(Clone)]
pub struct ProviderEndpointOverride {
    pub api_type: String,
    pub base_url: String,
    pub headers: SecretHeaders,
}

impl fmt::Debug for ProviderEndpointOverride {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderEndpointOverride")
            .field("api_type", &self.api_type)
            .field("base_url", &"[redacted]")
            .field("headers", &self.headers)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProviderOverlaySnapshot {
    pub overrides: BTreeMap<String, ProviderEndpointOverride>,
    pub disabled: BTreeSet<String>,
    /// Real model ids discovered for an overlay. Empty means the placeholder
    /// catalog row is still used.
    pub models: BTreeMap<String, Vec<String>>,
    /// Per-model window metadata captured from an overlay's standard `/models` discovery.
    pub windows: BTreeMap<String, BTreeMap<String, sampler::WindowCard>>,
    /// `(auth_generation, observed_at)` for each provider's `windows` entry.
    pub observed: BTreeMap<String, (u64, tokio::time::Instant)>,
}

impl ProviderOverlaySnapshot {
    /// Return a non-expired, same-generation window for an authorized overlay model.
    pub fn catalog_window(&self, provider: &str, model: &str, auth_generation: u64) -> Option<u64> {
        if self.disabled.contains(provider) || !self.overrides.contains_key(provider) {
            return None;
        }
        let &(observed_gen, observed_at) = self.observed.get(provider)?;
        if observed_gen != auth_generation
            || tokio::time::Instant::now().saturating_duration_since(observed_at)
                >= std::time::Duration::from_secs(300)
        {
            return None;
        }
        if !self
            .models
            .get(provider)
            .is_some_and(|models| models.iter().any(|id| id == model))
        {
            return None;
        }
        let card = self.windows.get(provider)?.get(model)?;
        (!card.unloaded)
            .then_some(card.runtime)
            .flatten()
            .or(card.catalog)
            .filter(|&n| n > 0)
    }
}

/// Mutable directory policy belonging to one ACP connection. Credential authority
/// remains with SamplingAccess; this object only admits provider/model routes.
#[derive(Default)]
pub struct CatalogAccess {
    providers: std::sync::RwLock<ProviderOverlaySnapshot>,
}
impl CatalogAccess {
    /// Borrow only the disabled set while admission counts and reserves its
    /// exact snapshot. Private model/endpoint overrides are not cloned.
    pub fn inspect_disabled(&self, visit: &mut dyn FnMut(&std::collections::BTreeSet<String>)) {
        visit(&self.providers.read().expect("connection catalog").disabled);
    }
    pub fn snapshot(&self) -> ProviderOverlaySnapshot {
        self.providers.read().expect("connection catalog").clone()
    }
    pub fn update(&self, update: impl FnOnce(&mut ProviderOverlaySnapshot)) {
        update(&mut self.providers.write().expect("connection catalog"));
    }
    pub fn replace(&self, providers: ProviderOverlaySnapshot) {
        *self.providers.write().expect("connection catalog") = providers;
    }
    pub fn set_provider_disabled(&self, provider: &str, disabled: bool) {
        let mut state = self.providers.write().expect("connection catalog");
        if disabled {
            state.disabled.insert(provider.into());
            state.windows.remove(provider);
            state.observed.remove(provider);
        } else {
            state.disabled.remove(provider);
        }
    }
    pub fn check_turn(&self, scope: &protocol::ProviderScope) -> Result<(), String> {
        if self
            .providers
            .read()
            .expect("connection catalog")
            .disabled
            .contains(&scope.provider_id)
        {
            Err("child provider is disabled".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug)]
pub struct FactoryContext {
    pub connection: ConnectionId,
    pub providers: ProviderOverlaySnapshot,
    pub auth_generation: u64,
}

#[derive(Clone)]
pub struct SessionStart {
    pub context: FactoryContext,
    pub workspace: WorkspaceIdentity,
    pub resume_path: Option<PathBuf>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub max_turns: Option<u32>,
}

pub struct SessionBindings {
    pub catalog: Arc<CatalogAccess>,
    pub resident_budget: Option<Arc<ContentBudget>>,
    pub flavor: crate::ProtocolFlavor,
    pub workspace: WorkspaceIdentity,
    pub backends: ToolBackends,
    pub permission: Arc<dyn PermissionHandle>,
    pub(crate) permission_slot: Option<Arc<SessionPermit>>,
    pub mcp_interaction: Arc<dyn mcp::McpInteractionHandler>,
    pub tools_interaction: Option<Arc<dyn tools::interaction::InteractionHandle>>,
    pub mcp_bindings: Vec<mcp::McpRuntimeBinding>,
    pub mcp_tunnel_leases: Vec<crate::TunnelLease>,
    pub delivery: EventDeliveryPolicy,
    pub content_budget: Arc<ContentBudget>,
    pub cancel: CancellationToken,
    pub fs_caps: FsCaps,
    pub workspace_mcp: Option<McpWorkspaceBinding>,
    pub policy: tools::SessionPolicy,
}

impl SessionBindings {
    /// Apply shared ACP bindings and transfer the MCP runtime bindings into the wiring.
    pub fn apply_to_wiring(
        &mut self,
        wiring: SessionWiring,
        storage: &SessionStorageLayout,
    ) -> SessionWiring {
        let mut wiring = wiring
            .with_storage(storage.clone())
            .with_delivery_policy(self.delivery.clone())
            .with_mcp_bindings(std::mem::take(&mut self.mcp_bindings))
            .with_mcp_interaction(Arc::clone(&self.mcp_interaction));
        if let Some(interaction) = &self.tools_interaction {
            wiring = wiring.with_interaction(Arc::clone(interaction));
        }
        if let Some(budget) = &self.resident_budget {
            wiring = wiring.with_resident_budget(Arc::clone(budget));
        }
        wiring
    }
}

#[derive(Clone)]
pub struct SessionSetup {
    pub session: Arc<RuntimeSession>,
    pub new_response: Value,
    pub(crate) lifecycle_guard: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
    pub(crate) receipt: Option<crate::RpcToken>,
}

#[async_trait]
pub trait SessionFactory: Send + Sync {
    /// Validate new bindings without acquiring the source history lease or
    /// changing the resident actor. Restore calls this before its commit point.
    async fn prepare(&self, _start: &SessionStart, _bindings: &SessionBindings) -> AcpResult<()> {
        Ok(())
    }
    fn storage(&self) -> Option<SessionStorageLayout> {
        None
    }

    fn input_capabilities(&self) -> crate::InputCapabilities {
        crate::InputCapabilities::for_route(None)
    }

    async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<RuntimeSession>;
    async fn catalog(&self, context: &FactoryContext) -> AcpResult<Vec<RouteSnapshot>>;
}

type ChildSamplerFactory = Arc<dyn Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync>;

pub struct ShellSessionFactory {
    storage: SessionStorageLayout,
    sampler_factory: Option<Arc<dyn Fn() -> SamplerHandle + Send + Sync>>,
    child_sampler_factory: Option<ChildSamplerFactory>,
    max_turns: Option<u32>,
    route: Option<RouteSnapshot>,
    extra_routes: Vec<RouteSnapshot>,
    permission_mode: shell::PermissionMode,
    subagents: bool,
    small_model: shell::SmallModelRoute,
    #[cfg(any(test, feature = "test-support"))]
    files_backend: Option<Arc<dyn tools::FileBackend>>,
    access_slot: Arc<Mutex<Option<Arc<dyn SamplingAccess>>>>,
    aux_access_slot: Arc<Mutex<Option<Arc<dyn SamplingAccess>>>>,
}

impl ShellSessionFactory {
    pub fn new(storage: SessionStorageLayout) -> Self {
        Self {
            storage,
            sampler_factory: None,
            child_sampler_factory: None,
            max_turns: None,
            route: None,
            extra_routes: Vec::new(),
            permission_mode: shell::PermissionMode::Default,
            subagents: false,
            small_model: shell::SmallModelRoute::Unconfigured,
            #[cfg(any(test, feature = "test-support"))]
            files_backend: None,
            access_slot: Arc::new(Mutex::new(None)),
            aux_access_slot: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_access_slot(mut self, slot: Arc<Mutex<Option<Arc<dyn SamplingAccess>>>>) -> Self {
        self.access_slot = slot;
        self
    }

    pub fn install_sampling_access(&self, access: Arc<dyn SamplingAccess>) {
        *self
            .access_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(access);
    }

    pub fn install_aux_sampling_access(&self, access: Arc<dyn SamplingAccess>) {
        *self
            .aux_access_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(access);
    }

    pub fn with_max_turns(mut self, max_turns: u32) -> Self {
        self.max_turns = Some(max_turns);
        self
    }

    pub fn with_sampler_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn() -> SamplerHandle + Send + Sync + 'static,
    {
        self.sampler_factory = Some(Arc::new(factory));
        self
    }

    /// Build a sampler from each child's immutable route/mode snapshot.
    pub fn with_child_sampler_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync + 'static,
    {
        self.child_sampler_factory = Some(Arc::new(factory));
        self
    }

    /// Publish this route as the live model so window changes emit `ModelWindows`.
    pub fn with_route(mut self, route: RouteSnapshot) -> Self {
        self.route = Some(route);
        self
    }

    /// Selectable routes besides the active one. A later disable can reject them.
    pub fn with_extra_routes(mut self, routes: Vec<RouteSnapshot>) -> Self {
        self.extra_routes = routes;
        self
    }

    /// Session mode applied to the root session wiring at creation.
    pub fn with_permission_mode(mut self, mode: shell::PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    /// Register subagent tools. Child samplers use the same scripted factory.
    pub fn with_subagents(mut self) -> Self {
        self.subagents = true;
        self
    }

    /// Wire `[small_model]` route for session-level auxiliary routing tests.
    pub fn with_small_model(mut self, small_model: shell::SmallModelRoute) -> Self {
        self.small_model = small_model;
        self
    }

    /// Override session file backend (for remote workspace integration tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_files_backend(mut self, files: Arc<dyn tools::FileBackend>) -> Self {
        self.files_backend = Some(files);
        self
    }

    fn session_files(&self, bindings: &SessionBindings) -> AcpResult<Arc<dyn tools::FileBackend>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(files) = &self.files_backend {
            return Ok(Arc::clone(files));
        }
        select_file_backend_with_policy(
            bindings.fs_caps.clone(),
            &bindings.workspace,
            bindings.workspace_mcp.clone(),
            Some(&bindings.policy),
        )
    }
}

struct EphemeralChildResolver;

#[async_trait]
impl ChildConfigResolver for EphemeralChildResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::EphemeralConfig)
    }
}

#[async_trait]
impl SessionFactory for ShellSessionFactory {
    async fn prepare(&self, start: &SessionStart, bindings: &SessionBindings) -> AcpResult<()> {
        if start.workspace != bindings.workspace {
            return Err(ProtocolError::invalid_params(
                "session workspace bindings do not match",
            ));
        }
        self.catalog(&start.context).await?;
        let files = self.session_files(bindings)?;
        if files.authority() == "native" {
            for root in bindings.workspace.roots() {
                if !root.is_dir() {
                    return Err(ProtocolError::invalid_params(
                        "workspace root is unavailable",
                    ));
                }
            }
        }
        Ok(())
    }

    fn storage(&self) -> Option<SessionStorageLayout> {
        Some(self.storage.clone())
    }

    fn input_capabilities(&self) -> crate::InputCapabilities {
        crate::InputCapabilities::for_route(self.route.as_ref())
    }

    async fn create(
        &self,
        start: SessionStart,
        mut bindings: SessionBindings,
    ) -> AcpResult<RuntimeSession> {
        // ChatStateHandle acquires the history lease. This factory must not.
        let mut scope = sampler_scope(&start);
        if let Some(route) = &self.route {
            let endpoint = &route.endpoint;
            scope.base_url = endpoint.base_url.clone();
            scope.api_key = endpoint.api_key.clone();
            scope.model = endpoint.model.clone();
            scope.api_backend = endpoint.api_backend;
            scope.auth_scheme = endpoint.auth_scheme;
            scope.headers = endpoint.headers.clone();
            scope.header_values = endpoint.header_values;
            scope.command_cwd = endpoint.command_cwd.clone();
            scope.query_params = endpoint.query_params.clone();
            if endpoint.context_window_overridden {
                scope.context_window = endpoint.context_window;
                scope.context_window_overridden = true;
            } else {
                scope.context_window = start
                    .context
                    .providers
                    .catalog_window(
                        &route.route_name,
                        &route.model_id,
                        start.context.auth_generation,
                    )
                    .unwrap_or(endpoint.context_window);
                scope.context_window_overridden = false;
            }
            scope.max_completion_tokens = endpoint.max_completion_tokens;
            scope.max_completion_tokens_overridden = endpoint.max_completion_tokens_overridden;
            scope.model_discovery = endpoint.model_discovery;
            scope.models_url = endpoint.models_url.clone();
            scope.models_inherit_request_config = endpoint.models_inherit_request_config;
            scope.prompt_cache = endpoint.prompt_cache.clone();
            scope.prompt_cache_overrides = endpoint.prompt_cache_overrides.clone();
            scope.include_stream_options = endpoint.include_stream_options;
            scope.accepts_images = endpoint.accepts_images;
            scope.provider_scope = protocol::ProviderScope::new(
                endpoint.api_backend,
                route.route_name.clone(),
                route.model_id.clone(),
            );
        }
        if scope.command_cwd.is_none() {
            scope.command_cwd = bindings.workspace.roots().first().cloned();
        }
        #[cfg(any(test, feature = "test-support"))]
        let injected = self.files_backend.is_some();
        #[cfg(not(any(test, feature = "test-support")))]
        let injected = false;
        let files = self.session_files(&bindings)?;
        let mut tool_backends = bindings.backends.clone();
        tool_backends.files = Arc::clone(&files);
        if injected {
            tool_backends.discovery_files = files;
        } else if !crate::gateway::shares_local_filesystem(bindings.workspace.namespace())
            && matches!(
                tool_backends.discovery_files.authority().as_str(),
                "native" | "local" | "workspace-unavailable"
            )
        {
            tool_backends.discovery_files = select_file_backend_with_policy(
                bindings.fs_caps.clone().v2(),
                &bindings.workspace,
                bindings.workspace_mcp.clone(),
                Some(&bindings.policy),
            )?;
        }
        let wiring = SessionWiring::new(scope.provider_scope.clone())
            .with_subagents(false)
            .with_policy(bindings.policy.clone())
            .with_mcp_servers(start.mcp_servers.clone())
            .with_backends(bindings.workspace.clone(), tool_backends);
        let mut wiring = bindings.apply_to_wiring(wiring, &self.storage);
        let access = self
            .access_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(access) = access.clone() {
            wiring = wiring.with_sampling_access(access.clone());
            if self.sampler_factory.is_none() {
                wiring = wiring.with_sampler_override(SamplerHandle::spawn_with_access(
                    scope.clone(),
                    access.clone(),
                ));
                let child_access = access.clone();
                wiring = wiring.with_child_sampler_factory(move |config| {
                    guarded_child_sampler(config, child_access.clone())
                });
            }
        }
        let aux_access = self
            .aux_access_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(aux_access) = aux_access {
            wiring = wiring.with_aux_sampling_access(aux_access);
        }
        if let Some(factory) = &self.sampler_factory {
            wiring = wiring.with_sampler_override(factory());
        }
        if self.subagents {
            wiring = wiring
                .with_subagents(true)
                .with_child_config_resolver(Arc::new(EphemeralChildResolver));
            if let Some(factory) = &self.child_sampler_factory {
                let factory = factory.clone();
                wiring = wiring.with_child_sampler_factory(move |config| factory(config));
            } else if let Some(factory) = &self.sampler_factory {
                let factory = factory.clone();
                wiring = wiring.with_child_sampler_factory(move |_config| factory());
            }
            let catalog = bindings.catalog.clone();
            wiring = wiring.with_child_turn_admission(move |scope| catalog.check_turn(scope));
        }
        let small_model = match &self.small_model {
            shell::SmallModelRoute::Available(route)
                if start.context.providers.disabled.contains(&route.route_name) =>
            {
                shell::SmallModelRoute::UnavailableInConnection {
                    provider: route.route_name.clone(),
                    model: route.model_id.clone(),
                }
            }
            other => other.clone(),
        };
        let disabled = bindings.catalog.clone();
        wiring = wiring
            .with_small_model(small_model)
            .with_disabled_providers(move |visit| disabled.inspect_disabled(visit));
        let routes = self.catalog(&start.context).await?;
        {
            let routing = wiring.routing_mut();
            routing.routes = routes;
            if let Some(route) = self.route.clone() {
                if !routing.routes.iter().any(|item| {
                    item.route_name == route.route_name && item.model_id == route.model_id
                }) {
                    routing.routes.push(route.clone());
                }
                routing.startup_route = Some(route.clone());
                routing.active_route = Some(route.clone());
                routing.live_route = Some(Arc::new(Mutex::new(route)));
                routing.persist_new_route = true;
            }
            for route in &self.extra_routes {
                if !routing.routes.iter().any(|item| {
                    item.route_name == route.route_name && item.model_id == route.model_id
                }) {
                    routing.routes.push(route.clone());
                }
            }
        }
        wiring = wiring
            .with_interaction_mode(agent::InteractionMode::Acp)
            .with_permission_mode(self.permission_mode);
        let handle = AgentHost::new_session_in_workspace(
            bindings.workspace.clone(),
            scope,
            bindings.permission,
            start.resume_path,
            self.max_turns.or(start.max_turns),
            wiring,
        )
        .await
        .map_err(|error| ProtocolError::internal(error.to_string()))?;
        if let Err(error) = persist_session_manifest(&handle, &bindings.workspace).await {
            let _ = handle.shutdown().await;
            let _ = handle.shutdown_history().await;
            return Err(error);
        }
        project_runtime_session(handle, bindings.workspace).map_err(|(_, error)| error)
    }

    async fn catalog(&self, context: &FactoryContext) -> AcpResult<Vec<RouteSnapshot>> {
        let mut routes = Vec::new();
        for (name, overlay) in &context.providers.overrides {
            if context.providers.disabled.contains(name) {
                continue;
            }
            if let Some(models) = context.providers.models.get(name) {
                for model in models {
                    let mut route = route_snapshot_for(name, overlay, model)?;
                    if let Some(window) =
                        context
                            .providers
                            .catalog_window(name, model, context.auth_generation)
                    {
                        route.endpoint.context_window = window;
                        route.endpoint.context_window_overridden = false;
                    }
                    routes.push(route);
                }
            } else {
                routes.push(route_snapshot(name, overlay)?);
            }
        }
        Ok(routes)
    }
}

/// Persist the workspace manifest for an ACP session.
pub async fn persist_session_manifest(
    handle: &SessionHandle,
    workspace: &WorkspaceIdentity,
) -> AcpResult<()> {
    chat::write_session_manifest(&handle.session_path(), workspace, false)
        .map_err(|_| ProtocolError::internal("session workspace manifest could not be persisted"))
}

/// Construct an ACP runtime session, returning ownership of the handle if journal opening fails.
pub fn project_runtime_session(
    handle: SessionHandle,
    workspace: WorkspaceIdentity,
) -> Result<RuntimeSession, (Box<SessionHandle>, ProtocolError)> {
    project_runtime_session_with(handle, workspace, |path| {
        ProjectionJournal::open(path).map_err(|error| ProtocolError::internal(error.to_string()))
    })
}

fn project_runtime_session_with(
    handle: SessionHandle,
    workspace: WorkspaceIdentity,
    open_journal: impl FnOnce(&Path) -> AcpResult<ProjectionJournal>,
) -> Result<RuntimeSession, (Box<SessionHandle>, ProtocolError)> {
    let journal = match open_journal(&handle.session_path()) {
        Ok(journal) => journal,
        Err(error) => return Err((Box::new(handle), error)),
    };
    let session_id = handle.session_id();
    let updated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".into());
    Ok(RuntimeSession {
        handle: Arc::new(handle),
        descriptor: SessionDescriptor {
            session_id,
            workspace,
            title: None,
            updated_at,
        },
        journal,
    })
}

fn sampler_scope(start: &SessionStart) -> SamplerConfig {
    let overlay = start
        .context
        .providers
        .overrides
        .iter()
        .find(|(name, _)| !start.context.providers.disabled.contains(*name));
    let (api_type, base_url, headers) = match overlay {
        Some((_, overlay)) => (
            overlay.api_type.as_str(),
            overlay.base_url.clone(),
            overlay.headers.pairs().to_vec(),
        ),
        None => (
            "chat_completions",
            "http://127.0.0.1:9/v1".to_string(),
            Vec::new(),
        ),
    };
    let api_backend = api_type.parse().unwrap_or(ApiBackend::ChatCompletions);
    SamplerConfig {
        base_url,
        api_key: None,
        model: "tandrio".into(),
        api_backend,
        auth_scheme: AuthScheme::None,
        headers,
        header_values: sampler::HeaderValues::Literal,
        command_cwd: None,
        query_params: Vec::new(),
        context_window: DEFAULT_CONTEXT_WINDOW,
        context_window_overridden: false,
        max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
        max_completion_tokens_overridden: false,
        auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: start.context.auth_generation,
        provider_scope: protocol::ProviderScope::new(api_backend, "local", "tandrio"),
    }
}

fn guarded_child_sampler(
    config: &ChildSessionConfig,
    access: Arc<dyn SamplingAccess>,
) -> SamplerHandle {
    let mut built = sampler_config_from_route(config)
        .unwrap_or_else(|_| sampler_config_from_route_fallback(config));
    if !config.route.route_name.is_empty() {
        built.provider_scope = protocol::ProviderScope::new(
            built.api_backend,
            config.route.route_name.clone(),
            config.route.model_id.clone(),
        );
    }
    SamplerHandle::spawn_with_access(built, access)
}

fn sampler_config_from_route(config: &ChildSessionConfig) -> Result<SamplerConfig, String> {
    shell::sampler_config_from_route(&config.route, config.auto_compact_threshold_percent)
}

fn sampler_config_from_route_fallback(config: &ChildSessionConfig) -> SamplerConfig {
    let backend = config.route.endpoint.api_backend;
    let model = config.route.model_id.clone();
    let provider = if config.route.route_name.is_empty() {
        "local".to_string()
    } else {
        config.route.route_name.clone()
    };
    SamplerConfig {
        base_url: config.route.endpoint.base_url.clone(),
        api_key: None,
        model: model.clone(),
        api_backend: backend,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: DEFAULT_CONTEXT_WINDOW,
        context_window_overridden: false,
        max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
        max_completion_tokens_overridden: false,
        auto_compact_threshold_percent: config.auto_compact_threshold_percent,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: config.route.endpoint.prompt_cache.clone(),
        prompt_cache_overrides: config.route.endpoint.prompt_cache_overrides.clone(),
        include_stream_options: false,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: protocol::ProviderScope::new(backend, provider, model),
    }
}

pub(crate) fn route_snapshot_for(
    name: &str,
    overlay: &ProviderEndpointOverride,
    model: &str,
) -> AcpResult<RouteSnapshot> {
    let mut route = route_snapshot(name, overlay)?;
    route.model_id = model.to_string();
    route.endpoint.model = model.to_string();
    route.endpoint.headers = overlay.headers.pairs().to_vec();
    route.endpoint.header_values = sampler::HeaderValues::Literal;
    Ok(route)
}

fn route_snapshot(name: &str, overlay: &ProviderEndpointOverride) -> AcpResult<RouteSnapshot> {
    let api_backend = overlay
        .api_type
        .parse::<ApiBackend>()
        .map_err(|error| ProtocolError::invalid_params(error.to_string()))?;
    Ok(RouteSnapshot {
        route_name: name.to_string(),
        model_id: "tandrio".into(),
        endpoint: EndpointUpdate {
            base_url: overlay.base_url.clone(),
            api_key: None,
            api_backend,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: sampler::HeaderValues::Literal,
            command_cwd: None,
            query_params: Vec::new(),
            model: "tandrio".into(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            context_window_overridden: false,
            max_completion_tokens_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: BTreeMap::<ThinkingLevel, String>::new(),
    })
}

pub(crate) fn execution_owner(session_id: impl Into<String>) -> ExecutionOwner {
    ExecutionOwner {
        session_id: session_id.into(),
        executor_id: None,
        turn_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AcpServerOptions, Gateway, WorkspaceProfile};

    #[tokio::test]
    async fn factory_projection_failure_returns_owned_handle() {
        let dir = tempfile::tempdir().unwrap();
        let workspace =
            WorkspaceIdentity::new("native".into(), dir.path().to_path_buf(), vec![]).unwrap();
        let start = SessionStart {
            context: FactoryContext {
                connection: ConnectionId::fresh(),
                providers: ProviderOverlaySnapshot::default(),
                auth_generation: 0,
            },
            workspace: workspace.clone(),
            resume_path: None,
            mcp_servers: BTreeMap::new(),
            max_turns: None,
        };
        let scope = sampler_scope(&start);
        let wiring = SessionWiring::new(scope.provider_scope.clone())
            .with_subagents(false)
            .with_storage(SessionStorageLayout {
                root: dir.path().to_path_buf(),
            });
        let handle = AgentHost::new_session_in_workspace(
            workspace.clone(),
            scope,
            Arc::new(tools::AtomicPermission::allow_all()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();
        let id = handle.session_id();
        persist_session_manifest(&handle, &workspace).await.unwrap();
        let path = handle.session_path();
        assert!(chat::session_manifest_path(&path).is_file());
        let probe = handle.actor_exit_probe();
        let expected = ProtocolError::internal("journal open failed");

        let Err((handle, error)) = project_runtime_session_with(handle, workspace, |opened| {
            assert_eq!(opened, path.as_path());
            Err(expected.clone())
        }) else {
            panic!("journal failure unexpectedly yielded a runtime session");
        };

        assert_eq!(error, expected);
        assert_eq!(handle.session_id(), id);
        assert_eq!(handle.session_path(), path);
        assert!(!probe.exited());
        assert!(matches!(
            chat::SessionWriteLease::acquire(&path),
            Err(chat::ChatError::WriterActive)
        ));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        assert!(probe.exited());
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }

    #[tokio::test]
    async fn factory_max_turns_precedence() {
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let storage = SessionStorageLayout {
            root: state.path().to_path_buf(),
        };
        let factory = Arc::new(
            ShellSessionFactory::new(storage.clone())
                .with_max_turns(7)
                .with_sampler_factory(|| {
                    let scripts = (0..7)
                        .map(|i| {
                            sampler::ScriptedResponse::Events(vec![
                                sampler::SamplingEvent::Completed {
                                    request_id: String::new(),
                                    response: protocol::ConversationResponse::assistant(
                                        "",
                                        vec![protocol::ToolCall {
                                            id: format!("list-{i}"),
                                            name: "list_dir".into(),
                                            arguments: r#"{"file_path":"."}"#.into(),
                                        }],
                                    ),
                                },
                            ])
                        })
                        .collect();
                    sampler::scripted_handle(scripts).0
                }),
        );
        let shutdown = CancellationToken::new();
        let _shutdown = shutdown.clone().drop_guard();
        let gateway = Gateway::new(
            factory.clone(),
            AcpServerOptions {
                limits: Default::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown,
            },
        );
        let (mut start, mut bindings) =
            gateway.open_inputs(workspace.path().to_path_buf()).unwrap();
        start.max_turns = Some(3);
        bindings.delivery = EventDeliveryPolicy::Native;
        bindings.permission = Arc::new(tools::AtomicPermission::allow_all());

        let runtime = factory.create(start, bindings).await.unwrap();
        let (respond_to, result) = tokio::sync::oneshot::channel();
        runtime.handle.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "precedence".into(),
            text: "List the workspace".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to,
        });
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), result)
            .await
            .expect("turn timed out")
            .expect("session dropped the prompt");
        runtime.handle.shutdown().await.unwrap();
        runtime.handle.shutdown_history().await.unwrap();
        assert_eq!(outcome, shell::TurnOutcome::MaxTurnsReached { limit: 7 });
    }
}
