//! Production ACP session factory. Each session gets its own wiring, live route
//! slot, and permission owner. Sampling uses the connection credential source.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use acp::{
    persist_session_manifest, project_runtime_session, select_file_backend, AcpServerOptions,
    ConnectionAuth, FactoryContext, Gateway, InputCapabilities, ProtocolError, RuntimeSession,
    SessionBindings, SessionFactory, SessionStart, SessionStorageLayout, TerminalHelper,
    WorkspaceProfile,
};
use async_trait::async_trait;
use mcp::{
    HelperClient, McpClient, McpRuntime, McpServerConfig, McpServerRole, McpSource,
    McpWorkspaceBackend, McpWorkspaceBinding,
};
use protocol::ProviderScope;
use sampler::{SamplerConfig, SamplerHandle, SamplingAccess};
use shell::{
    sampler_config_from_route, AgentHost, ChildSessionConfig, PermissionMode, RouteSnapshot,
    SessionHandle, SmallModelRoute,
};
use tokio_util::sync::CancellationToken;
use tools::{
    BackendOperationContext, CommandSpec, ExecutionOwner, FileBackend, FileIntent, HelperJobId,
    HelperOutput, NativeFileBackend, OutputCursor, PreparedShellJob, ReadGuardPhase,
    ShellStateSnapshot,
};
use tracing::field::{Field, Visit};
use tracing::metadata::LevelFilter;
use tracing::span::{Attributes, Record};
use tracing::{Id, Metadata, Subscriber};

use crate::acp_auth::AppCredentialSource;
use crate::cli::{
    acp_conflict, config_flag_conflict, permission_conflict, permission_mode_from_cli,
    provider_flag_conflict, Cli,
};
use crate::config::{
    emit_startup_config_diagnostic, load_startup_config_with_acp, session_policy_for_workspace,
    AppConfig, EnvSnapshot, HelperBinding, WorkspaceProfileConfig,
};
#[cfg(test)]
use crate::load_startup_config;

pub struct TandrioSessionFactory {
    cfg: AppConfig,
    storage: SessionStorageLayout,
    profile: WorkspaceProfileConfig,
    permission_mode: PermissionMode,
    max_turns: Option<u32>,
    skill_user_dir: Option<PathBuf>,
    skill_home: Option<PathBuf>,
    skill_config_dir: Option<PathBuf>,
    access: Arc<Mutex<Option<Arc<dyn SamplingAccess>>>>,
    connection_auth: Arc<Mutex<Option<Arc<ConnectionAuth>>>>,
}

struct SkillPaths {
    user_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    config_dir: Option<PathBuf>,
}

impl TandrioSessionFactory {
    fn new(
        cfg: AppConfig,
        storage: SessionStorageLayout,
        profile: WorkspaceProfileConfig,
        permission_mode: PermissionMode,
        max_turns: Option<u32>,
        skill_paths: SkillPaths,
    ) -> Self {
        Self {
            cfg,
            storage,
            profile,
            permission_mode,
            max_turns,
            skill_user_dir: skill_paths.user_dir,
            skill_home: skill_paths.home,
            skill_config_dir: skill_paths.config_dir,
            access: Arc::new(Mutex::new(None)),
            connection_auth: Arc::new(Mutex::new(None)),
        }
    }

    pub fn install_auth(&self, auth: Arc<ConnectionAuth>) {
        *self
            .connection_auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(auth);
    }

    fn connection_auth(&self) -> Option<Arc<ConnectionAuth>> {
        self.connection_auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn install_sampling_access(&self, access: Arc<dyn SamplingAccess>) {
        *self
            .access
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(access);
    }

    fn sampling_access(&self) -> Result<Arc<dyn SamplingAccess>, ProtocolError> {
        self.access
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| ProtocolError::internal("sampling access is not installed"))
    }

    fn projected_routes(&self, context: &FactoryContext) -> Vec<RouteSnapshot> {
        let (_startup, routes) = crate::route_snapshots(&self.cfg);
        restrict_models(routes, context, &self.cfg.catalog)
            .into_iter()
            .filter_map(|route| self.project_route(route, context).ok())
            .collect()
    }

    fn project_route(
        &self,
        mut route: RouteSnapshot,
        context: &FactoryContext,
    ) -> acp::AcpResult<RouteSnapshot> {
        // A client overlay replaces credentials as well as the endpoint. Strip
        // collisions with either credential set from the public route snapshot.
        let was_sensitive = route
            .endpoint
            .persistable_prompt_cache_overrides()
            .is_none();
        apply_overlay(&mut route, context);
        let endpoint = &mut route.endpoint;
        endpoint.prompt_cache = crate::config::resolve_prompt_cache(
            self.cfg.catalog.prompt_cache_enabled,
            &endpoint.prompt_cache_overrides,
            endpoint.api_backend,
            &endpoint.base_url,
            &route.model_id,
            &mut Vec::new(),
        )
        .map_err(|_| ProtocolError::invalid_params("invalid prompt cache configuration"))?;
        if was_sensitive {
            redact_cache_strings(&mut route.endpoint);
        }
        Ok(redact_route(route))
    }

    fn startup_route(
        &self,
        context: &FactoryContext,
        routes: &[RouteSnapshot],
    ) -> acp::AcpResult<RouteSnapshot> {
        if let Some(route) = routes.iter().find(|route| {
            route.route_name == self.cfg.route_name && route.model_id == self.cfg.model
        }) {
            return Ok(route.clone());
        }
        let (startup, _) = crate::route_snapshots(&self.cfg);
        self.project_route(startup, context)
    }

    fn projected_small_model(
        &self,
        context: &FactoryContext,
        projected_routes: &[RouteSnapshot],
        startup: &RouteSnapshot,
    ) -> SmallModelRoute {
        let Some(configured) = self.cfg.small_model.as_ref() else {
            return SmallModelRoute::Unconfigured;
        };
        let Some(projected) = projected_routes
            .iter()
            .find(|route| {
                route.route_name == configured.route_name && route.model_id == configured.model_id
            })
            .cloned()
        else {
            return SmallModelRoute::UnavailableInConnection {
                provider: configured.route_name.clone(),
                model: configured.model_id.clone(),
            };
        };
        if context
            .providers
            .overrides
            .contains_key(&projected.route_name)
            && context
                .providers
                .models
                .get(&projected.route_name)
                .is_none_or(|models| models.is_empty())
        {
            return SmallModelRoute::UnavailableInConnection {
                provider: projected.route_name,
                model: projected.model_id,
            };
        }
        if let Some(auth) = self.connection_auth() {
            if auth
                .register_aux_scope(&projected.route_name, &projected.model_id)
                .is_err()
            {
                return SmallModelRoute::UnavailableInConnection {
                    provider: projected.route_name,
                    model: projected.model_id,
                };
            }
        } else if projected.route_name != startup.route_name {
            return SmallModelRoute::UnavailableInConnection {
                provider: projected.route_name,
                model: projected.model_id,
            };
        }
        SmallModelRoute::Available(projected)
    }
}

#[async_trait]
impl SessionFactory for TandrioSessionFactory {
    async fn prepare(
        &self,
        start: &SessionStart,
        bindings: &SessionBindings,
    ) -> acp::AcpResult<()> {
        if start.workspace.namespace() != self.profile.namespace {
            return Err(ProtocolError::invalid_params(
                "workspace namespace does not match the configured profile",
            ));
        }
        if start.workspace != bindings.workspace {
            return Err(ProtocolError::invalid_params(
                "session workspace bindings do not match",
            ));
        }
        if !matches!(self.profile.namespace.as_str(), "native" | "local") {
            if !start.workspace.roots().iter().all(|root| {
                self.profile
                    .trusted_roots
                    .iter()
                    .any(|trusted| root.starts_with(trusted))
            }) {
                return Err(ProtocolError::invalid_params(
                    "workspace root is outside the trusted profile",
                ));
            }
            let binding = bindings.workspace_mcp.clone().ok_or_else(|| {
                ProtocolError::internal("remote workspace service is unavailable")
            })?;
            if binding.namespace != self.profile.namespace {
                return Err(ProtocolError::invalid_params(
                    "workspace service namespace does not match",
                ));
            }
            let transport = binding.transport().ok_or_else(|| {
                ProtocolError::internal("remote workspace service is unavailable")
            })?;
            let backend = McpWorkspaceBackend::new(
                binding,
                transport,
                McpSource {
                    server: "configured-workspace".into(),
                    session_id: "workspace-validation".into(),
                },
            );
            let operation = BackendOperationContext {
                owner: ExecutionOwner {
                    session_id: "workspace-validation".into(),
                    executor_id: None,
                    turn_id: None,
                },
                cancel: bindings.cancel.clone(),
                phase: ReadGuardPhase::Preview,
            };
            for root in start.workspace.roots() {
                backend
                    .resolve(root, FileIntent::Read, &operation)
                    .await
                    .map_err(|_| {
                        ProtocolError::invalid_params("remote workspace root could not be verified")
                    })?;
            }
        }
        self.catalog(&start.context).await?;
        let files = select_file_backend(
            bindings.fs_caps.clone(),
            &bindings.workspace,
            bindings.workspace_mcp.clone(),
        )?;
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

    fn input_capabilities(&self) -> InputCapabilities {
        let (startup, _) = crate::route_snapshots(&self.cfg);
        InputCapabilities::for_route(Some(&redact_route(startup)))
    }

    async fn create(
        &self,
        start: SessionStart,
        mut bindings: SessionBindings,
    ) -> acp::AcpResult<RuntimeSession> {
        let access = self.sampling_access()?;
        let mut routes = self.projected_routes(&start.context);
        let startup = self.startup_route(&start.context, &routes)?;
        let small_model = self.projected_small_model(&start.context, &routes, &startup);
        if !routes.iter().any(|route| {
            route.route_name == startup.route_name && route.model_id == startup.model_id
        }) {
            routes.push(startup.clone());
        }
        let cwd = start
            .workspace
            .roots()
            .first()
            .cloned()
            .ok_or_else(|| ProtocolError::invalid_params("workspace root is unavailable"))?;
        let mut cfg = self.cfg.clone();
        for root in &self.profile.writable_roots {
            if !cfg.writable_roots.contains(root) {
                cfg.writable_roots.push(root.clone());
            }
        }
        let remote = !matches!(bindings.workspace.namespace(), "native" | "local");
        let policy = session_policy_for_workspace(&cfg, &cwd, remote)
            .map_err(|_| ProtocolError::internal("session configuration is invalid"))?;
        if remote
            && !policy.writable_roots.iter().all(|root| {
                self.profile
                    .trusted_roots
                    .iter()
                    .any(|trusted| root.starts_with(trusted))
            })
        {
            return Err(ProtocolError::invalid_params(
                "writable root is outside the trusted profile",
            ));
        }
        let scope = scope_for_route(&startup, cfg.auto_compact_threshold_percent)?;
        let mut wiring =
            crate::session_wiring_with_policy(&cfg, scope.provider_scope.clone(), policy.clone());
        let live = Arc::new(Mutex::new(startup.clone()));
        let servers = merge_mcp(&cfg.mcp_servers, start.mcp_servers.clone())?;
        let selected = select_file_backend(
            bindings.fs_caps.clone(),
            &bindings.workspace,
            bindings.workspace_mcp.clone(),
        )?;
        let authority = selected.authority();
        let standalone_reader = selected.standalone_source_reader();
        let image_source = selected.standalone_image_source();
        let (files, native_shell_files): (Arc<dyn FileBackend>, _) = if authority == "native" {
            let mut native = NativeFileBackend::new(
                bindings.workspace.clone(),
                policy.clone(),
                tools::workspace_mutations().lock_for(&authority),
            );
            if selected.disk_edit() {
                native = native.with_disk_edit();
            }
            // Capture the newly allocated execution backend before erasing its type.
            let native = Arc::new(native);
            (native.clone(), (!remote).then_some(native))
        } else {
            (selected, None)
        };
        let (files, native_shell_files) = match (standalone_reader, image_source) {
            (Some(reader), Some(image)) => {
                let image = if image.authority() == "native" {
                    Arc::new(NativeFileBackend::new(
                        bindings.workspace.clone(),
                        policy.clone(),
                        tools::workspace_mutations().lock_for(&"native".to_string()),
                    )) as Arc<dyn tools::FileBackend>
                } else {
                    image
                };
                // The split reader is a distinct execution backend allocation.
                (
                    acp::with_standalone_reader_and_images(files, reader, image),
                    None,
                )
            }
            _ => (files, native_shell_files),
        };
        let discovery: Arc<dyn tools::FileBackend> =
            if matches!(bindings.workspace.namespace(), "native" | "local") {
                Arc::new(NativeFileBackend::new(
                    bindings.workspace.clone(),
                    policy.clone(),
                    tools::workspace_mutations().lock_for(&authority),
                ))
            } else {
                // Discovery needs directory and binary operations from the private
                // workspace authority even when the editor exposes text callbacks.
                select_file_backend(
                    bindings.fs_caps.clone().v2(),
                    &bindings.workspace,
                    bindings.workspace_mcp.clone(),
                )?
            };
        let mut backends = bindings.backends.clone();
        backends.files = files;
        backends.discovery_files = discovery;
        let (skill_user_dir, skill_home, skill_config_dir) =
            if matches!(bindings.workspace.namespace(), "native" | "local") {
                (
                    self.skill_user_dir.clone(),
                    self.skill_home.clone(),
                    self.skill_config_dir.clone(),
                )
            } else {
                (None, None, None)
            };
        wiring = wiring
            .with_policy(policy)
            .with_mcp_servers(servers)
            .with_backends(bindings.workspace.clone(), backends)
            .with_native_shell_files(native_shell_files)
            .with_route_catalog(routes, cfg.catalog.default_thinking_level)
            .with_route_slots(startup.clone(), live)
            .with_active_route(startup.clone())
            .with_persisted_routes(true)
            .with_small_model(small_model)
            .with_skill_roots(skill_user_dir, skill_home, skill_config_dir)
            .with_sampling_access(access.clone())
            .with_sampler_override(SamplerHandle::spawn_with_access(
                scope.clone(),
                access.clone(),
            ))
            .with_subagents(true);
        if let Some(auth) = self.connection_auth() {
            wiring = wiring.with_aux_sampling_access(auth.aux_sampling_access());
        }
        wiring = bindings.apply_to_wiring(wiring, &self.storage);
        let child_access = access.clone();
        wiring = wiring
            .with_child_sampler_factory(move |config| child_sampler(config, child_access.clone()));
        let catalog = bindings.catalog.clone();
        wiring = wiring.with_child_turn_admission(move |scope| catalog.check_turn(scope));
        let disabled = bindings.catalog.clone();
        wiring = wiring.with_disabled_providers(move |visit| disabled.inspect_disabled(visit));
        wiring = wiring
            .with_interaction_mode(agent::InteractionMode::Acp)
            .with_permission_mode(self.permission_mode);
        let max_turns = start.max_turns.or(self.max_turns);
        let handle = AgentHost::new_session_in_workspace(
            bindings.workspace.clone(),
            scope,
            bindings.permission,
            start.resume_path,
            max_turns,
            wiring,
        )
        .await
        .map_err(|error| ProtocolError::internal(error.to_string()))?;
        if let Err(error) = persist_session_manifest(&handle, &bindings.workspace).await {
            let _ = handle.shutdown().await;
            let _ = handle.shutdown_history().await;
            return Err(error);
        }
        project_with_cleanup(handle, bindings.workspace, project_runtime_session).await
    }

    async fn catalog(&self, context: &FactoryContext) -> acp::AcpResult<Vec<RouteSnapshot>> {
        Ok(self.projected_routes(context))
    }
}

fn merge_mcp(
    trusted: &BTreeMap<String, McpServerConfig>,
    client: BTreeMap<String, McpServerConfig>,
) -> acp::AcpResult<BTreeMap<String, McpServerConfig>> {
    let mut servers = trusted.clone();
    for (name, config) in client {
        if servers.contains_key(&name) {
            return Err(ProtocolError::invalid_params(
                "client MCP server cannot replace a configured server",
            ));
        }
        if config.role != McpServerRole::ModelTools {
            return Err(ProtocolError::invalid_params(
                "client MCP server cannot change deployment role",
            ));
        }
        servers.insert(name, config);
    }
    Ok(servers)
}

fn apply_overlay(route: &mut RouteSnapshot, context: &FactoryContext) {
    let Some(overlay) = context.providers.overrides.get(&route.route_name) else {
        return;
    };
    if let Ok(backend) = overlay.api_type.parse() {
        route.endpoint.api_backend = backend;
    }
    route.endpoint.base_url = overlay.base_url.clone();
    route.endpoint.headers = overlay.headers.pairs().to_vec();
    route.endpoint.header_values = sampler::HeaderValues::Literal;
    route.endpoint.model_discovery = false;
    route.endpoint.models_url = None;
    route.endpoint.models_inherit_request_config = false;
}

fn redact_cache_strings(endpoint: &mut sampler::EndpointUpdate) {
    endpoint.prompt_cache_overrides.prompt_cache_key = None;
    endpoint.prompt_cache_overrides.prompt_cache_session_header = None;
    endpoint.prompt_cache.pinned_key = None;
    endpoint.prompt_cache.session_header = None;
}

fn redact_route(mut route: RouteSnapshot) -> RouteSnapshot {
    if route
        .endpoint
        .persistable_prompt_cache_overrides()
        .is_none()
    {
        route.endpoint.prompt_cache_overrides.prompt_cache_key = None;
        route
            .endpoint
            .prompt_cache_overrides
            .prompt_cache_session_header = None;
        route.endpoint.prompt_cache.pinned_key = None;
        route.endpoint.prompt_cache.session_header = None;
    }
    route.endpoint.api_key = None;
    route.endpoint.headers.clear();
    route.endpoint.query_params.clear();
    route
}

fn dynamic_window(discovered: Option<u64>) -> (u64, bool) {
    (
        discovered
            .filter(|&n| n > 0)
            .unwrap_or(sampler::DEFAULT_CONTEXT_WINDOW),
        false,
    )
}

fn restrict_models(
    routes: Vec<RouteSnapshot>,
    context: &FactoryContext,
    catalog: &crate::ProviderCatalog,
) -> Vec<RouteSnapshot> {
    let mut grouped: BTreeMap<String, Vec<RouteSnapshot>> = BTreeMap::new();
    for route in routes {
        grouped
            .entry(route.route_name.clone())
            .or_default()
            .push(route);
    }
    let mut out = Vec::new();
    for (name, mut group) in grouped {
        if context.providers.disabled.contains(&name) {
            continue;
        }
        if let Some(models) = context
            .providers
            .models
            .get(&name)
            .filter(|models| !models.is_empty())
        {
            let template = group[0].clone();
            let mut selected = Vec::new();
            for model in models {
                if let Some(found) = group.iter().find(|route| &route.model_id == model) {
                    selected.push(found.clone());
                } else {
                    let mut route = template.clone();
                    route.endpoint.prompt_cache_overrides = catalog
                        .providers
                        .iter()
                        .find(|p| p.route_name == name)
                        .map(|p| p.prompt_cache_overrides.clone())
                        .unwrap_or_default();
                    let (context_window, context_window_overridden) = dynamic_window(
                        context
                            .providers
                            .catalog_window(&name, model, context.auth_generation),
                    );
                    route.endpoint.context_window = context_window;
                    route.endpoint.context_window_overridden = context_window_overridden;
                    route.endpoint.max_completion_tokens = sampler::DEFAULT_MAX_COMPLETION_TOKENS;
                    route.endpoint.max_completion_tokens_overridden = false;
                    route.model_id = model.clone();
                    route.endpoint.model = model.clone();
                    selected.push(route);
                }
            }
            group = selected;
        }
        out.extend(group);
    }
    out
}

fn scope_for_route(route: &RouteSnapshot, auto_compact: u8) -> acp::AcpResult<SamplerConfig> {
    let mut config = sampler_config_from_route(route, auto_compact)
        .map_err(|_| ProtocolError::internal("session route is invalid"))?;
    config.provider_scope = ProviderScope::new(
        config.api_backend,
        route.route_name.clone(),
        route.model_id.clone(),
    );
    config.model = route.model_id.clone();
    config.api_key = None;
    config
        .validate_provider_scope()
        .map_err(|_| ProtocolError::internal("session route is invalid"))?;
    Ok(config)
}

fn sampler_placeholder(route: &RouteSnapshot, auto_compact: u8) -> SamplerConfig {
    scope_for_route(route, auto_compact).unwrap_or_else(|_| SamplerConfig {
        base_url: route.endpoint.base_url.clone(),
        api_key: None,
        model: route.model_id.clone(),
        api_backend: route.endpoint.api_backend,
        auth_scheme: route.endpoint.auth_scheme,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: route.endpoint.context_window,
        context_window_overridden: route.endpoint.context_window_overridden,
        max_completion_tokens: route.endpoint.max_completion_tokens,
        max_completion_tokens_overridden: route.endpoint.max_completion_tokens_overridden,
        parallel_tool_calls: route.endpoint.parallel_tool_calls,
        parallel_tool_calls_overridden: route.endpoint.parallel_tool_calls_overridden,
        auto_compact_threshold_percent: auto_compact,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: route.endpoint.prompt_cache.clone(),
        prompt_cache_overrides: route.endpoint.prompt_cache_overrides.clone(),
        include_stream_options: route.endpoint.include_stream_options,
        accepts_images: route.endpoint.accepts_images,
        generation: 0,
        provider_scope: ProviderScope::new(
            route.endpoint.api_backend,
            route.route_name.clone(),
            route.model_id.clone(),
        ),
    })
}

fn child_sampler(config: &ChildSessionConfig, access: Arc<dyn SamplingAccess>) -> SamplerHandle {
    let mut built = sampler_config_from_route(&config.route, config.auto_compact_threshold_percent)
        .unwrap_or_else(|_| {
            sampler_placeholder(&config.route, config.auto_compact_threshold_percent)
        });
    let provider = if config.route.route_name.is_empty() {
        built.provider_scope.provider_id.clone()
    } else {
        config.route.route_name.clone()
    };
    built.model = config.route.model_id.clone();
    built.provider_scope = ProviderScope::new(built.api_backend, provider, built.model.clone());
    built.api_key = None;
    built.headers.clear();
    built.header_values = sampler::HeaderValues::Literal;
    built.query_params.clear();
    SamplerHandle::spawn_with_access(built, access)
}

async fn project_with_cleanup(
    handle: SessionHandle,
    workspace: protocol::WorkspaceIdentity,
    project: impl FnOnce(
        SessionHandle,
        protocol::WorkspaceIdentity,
    ) -> Result<RuntimeSession, (Box<SessionHandle>, ProtocolError)>,
) -> acp::AcpResult<RuntimeSession> {
    match project(handle, workspace) {
        Ok(runtime) => Ok(runtime),
        Err((handle, error)) => {
            let _ = handle.shutdown().await;
            let _ = handle.shutdown_history().await;
            Err(error)
        }
    }
}

struct BoundHelper(Arc<HelperClient>);

#[async_trait]
impl TerminalHelper for BoundHelper {
    async fn prepare(&self, spec: CommandSpec) -> tools::BackendResult<PreparedShellJob> {
        let state = spec.restored_shell.clone().unwrap_or(ShellStateSnapshot {
            cwd: spec.cwd.clone(),
            exports: String::new(),
        });
        self.0.prepare(spec, state).await
    }

    async fn start(
        &self,
        job: &HelperJobId,
        cancel: CancellationToken,
        admit: tools::CommandStartAdmission<'_>,
    ) -> tools::BackendResult<()> {
        self.0.start_guarded(job, cancel, admit).await
    }

    async fn status(&self, job: &HelperJobId) -> tools::BackendResult<tools::HelperJobStatus> {
        self.0.status(job).await
    }

    async fn output(
        &self,
        job: &HelperJobId,
        cursor: OutputCursor,
    ) -> tools::BackendResult<HelperOutput> {
        self.0.output(job, cursor).await
    }

    async fn state(&self, job: &HelperJobId) -> tools::BackendResult<ShellStateSnapshot> {
        self.0.state(job).await
    }

    async fn kill(&self, job: &HelperJobId) -> tools::BackendResult<()> {
        self.0.kill(job).await
    }

    async fn release(&self, job: &HelperJobId) -> tools::BackendResult<()> {
        self.0.release(job).await
    }
}

struct HelperSupervisor {
    runtime: McpRuntime,
    client: Arc<HelperClient>,
}

impl HelperSupervisor {
    async fn shutdown(self) -> usize {
        let pid = self.client.child_pid();
        self.client.suspend_heartbeat();
        let _ = self.runtime.shutdown().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        usize::from(process_alive(pid))
    }
}

async fn bind_helper(
    binding: &HelperBinding,
    profile: &WorkspaceProfileConfig,
    cwd: &Path,
) -> Result<HelperSupervisor, String> {
    if !binding.program.is_file() {
        return Err("helper program is not available".into());
    }
    let mut config =
        McpServerConfig::stdio("tandrio-helper", binding.program.display().to_string());
    config.args = binding.args.clone();
    if !matches!(profile.namespace.as_str(), "native" | "local") {
        for root in &profile.trusted_roots {
            config.args.push("--workspace-root".into());
            config.args.push(root.to_string_lossy().into_owned());
        }
    }
    config.role = McpServerRole::WorkspaceHelper;
    if let Some(root) = &binding.shared_root {
        config
            .env
            .insert("TANDRIO_HELPER_ROOT".into(), root.display().to_string());
    }
    let mut configs = BTreeMap::new();
    configs.insert("tandrio-helper".into(), config);
    let runtime = McpRuntime::new(configs, cwd.to_path_buf());
    runtime
        .initialize(CancellationToken::new())
        .await
        .map_err(|_| "helper did not become ready".to_string())?;
    let client = runtime
        .connected_client("tandrio-helper")
        .ok_or_else(|| "helper did not become ready".to_string())?;
    Ok(HelperSupervisor {
        runtime,
        client: Arc::new(HelperClient::from_connected(client, &profile.namespace)),
    })
}

struct WorkspaceSupervisor {
    client: Arc<McpClient>,
}

impl WorkspaceSupervisor {
    async fn shutdown(self) -> usize {
        let pid = self.client.child_pid();
        let _ = self.client.shutdown().await;
        usize::from(process_alive(pid))
    }
}

async fn bind_workspace(
    profile: &WorkspaceProfileConfig,
    cwd: &Path,
) -> Result<(WorkspaceSupervisor, McpWorkspaceBinding), String> {
    let program = profile
        .service
        .as_ref()
        .ok_or_else(|| "workspace service is not configured".to_string())?;
    let mut config = McpServerConfig::stdio("tandrio-workspace", program.to_string_lossy());
    config.args = profile.service_args.clone();
    config.role = McpServerRole::WorkspaceHelper;
    let client = McpClient::connect(config, cwd.to_path_buf(), CancellationToken::new())
        .await
        .map_err(|_| "workspace service did not become ready".to_string())?;
    let binding = McpWorkspaceBinding::new(
        &profile.namespace,
        crate::acp_workspace_service::READ,
        crate::acp_workspace_service::WRITE,
        crate::acp_workspace_service::DIRECTORY,
        crate::acp_workspace_service::BINARY,
        crate::acp_workspace_service::METADATA,
        crate::acp_workspace_service::REVISION,
    )
    .with_transport(client.message_transport(), "workspace-validation");
    Ok((WorkspaceSupervisor { client }, binding))
}

pub async fn run_acp(cli: Cli, env: EnvSnapshot, fallback_home: Option<PathBuf>) -> i32 {
    if let Some(message) = permission_conflict(&cli) {
        eprintln!("{message}");
        return 2;
    }
    if let Some(message) = config_flag_conflict(&cli) {
        eprintln!("{message}");
        return 2;
    }
    if let Some(message) = provider_flag_conflict(&cli) {
        eprintln!("{message}");
        return 2;
    }
    if let Some(message) = acp_conflict(&cli) {
        eprintln!("{message}");
        return 2;
    }
    let state_dir = match cli.acp_state_dir.clone().or(fallback_home) {
        Some(dir) => dir,
        None => {
            eprintln!("`--acp` requires --acp-state-dir or a home directory");
            return 2;
        }
    };
    if !state_dir.is_absolute() {
        eprintln!("invalid ACP configuration: state directory must be an absolute path");
        return 2;
    }
    if let Err(error) = std::fs::create_dir_all(&state_dir) {
        eprintln!("invalid ACP configuration: {error}");
        return 2;
    }
    let (cfg, acp_cfg) = match load_startup_config_with_acp(&cli, &env, &state_dir) {
        Ok(config) => config,
        Err(error) => {
            emit_startup_config_diagnostic(&error, true, &mut std::io::stderr().lock());
            return 2;
        }
    };
    let config_file = crate::config::config_path(&state_dir);
    let profile = match acp_cfg.active() {
        Ok(profile) => profile.clone(),
        Err(error) => {
            emit_startup_config_diagnostic(&error, true, &mut std::io::stderr().lock());
            return 2;
        }
    };
    if !cfg.mcp_diagnostics.is_empty() {
        // Typed MCP parser diagnostics can include unparsed env/header values.
        eprintln!(
            "ACP configuration: ignored {} invalid MCP server configurations",
            cfg.mcp_diagnostics.len()
        );
    }
    let secrets = secret_values(&cfg);
    let rust_log = std::env::var("RUST_LOG").unwrap_or_default();
    let log_sink = if let Some(path) = cli.log_file.as_deref() {
        match open_log_file(path) {
            Ok(file) => LogSink::File(Mutex::new(file)),
            Err(err) => {
                eprintln!("invalid --log-file: {err}");
                return 2;
            }
        }
    } else {
        let stderr = LogFilter::acp(&rust_log, false);
        LogSink::rolling(&state_dir.join(".tandrio"), Some(stderr))
    };
    let filter = LogFilter::acp(&rust_log, cli.log_file.is_none());
    let _tracing = install_tracing_subscriber(secrets.clone(), true, filter, log_sink);
    let permission_mode = permission_mode_from_cli(&cli);
    let skill_home = Some(state_dir.clone());
    let skill_user_dir = Some(state_dir.join(".tandrio"));
    let factory = Arc::new(TandrioSessionFactory::new(
        cfg.clone(),
        SessionStorageLayout {
            root: state_dir.clone(),
        },
        profile.clone(),
        permission_mode,
        cli.max_turns,
        SkillPaths {
            user_dir: skill_user_dir,
            home: skill_home,
            config_dir: config_file.parent().map(Path::to_path_buf),
        },
    ));
    let shutdown = CancellationToken::new();
    let gateway = Gateway::new(
        factory.clone(),
        AcpServerOptions {
            limits: acp_cfg.limits,
            storage: SessionStorageLayout {
                root: state_dir.clone(),
            },
            workspace: WorkspaceProfile {
                namespace: profile.namespace.clone(),
                writable_roots: profile.writable_roots.clone(),
            },
            shutdown: shutdown.clone(),
        },
    );
    gateway.set_secure_entry_url(acp_cfg.secure_entry_url.clone());
    let auth = match gateway.install_auth(
        Arc::new(AppCredentialSource::new(Some(config_file.clone()), cli)),
        &cfg.route_name,
    ) {
        Ok(auth) => auth,
        Err(error) => {
            eprintln!("acp authentication is unavailable: {error}");
            return 2;
        }
    };
    factory.install_auth(auth.clone());
    factory.install_sampling_access(auth);
    gateway.set_terminal_login_config(config_file.clone());
    #[cfg(unix)]
    gateway.set_terminal_login_handoff(Arc::new(
        crate::acp_terminal_handoff::TerminalHandoff::new(config_file),
    ));
    gateway.set_terminal_login_ready(true);
    let helper = if let Some(binding) = &acp_cfg.helper {
        if let Some(root) = &binding.shared_root {
            gateway.set_shared_helper_root(root.clone());
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| state_dir.clone());
        match bind_helper(binding, &profile, &cwd).await {
            Ok(helper) => {
                gateway.set_shell_helper(Arc::new(BoundHelper(helper.client.clone())));
                Some(helper)
            }
            Err(error) => {
                eprintln!("acp helper: {error}");
                return 2;
            }
        }
    } else {
        None
    };
    let workspace_service = if !matches!(profile.namespace.as_str(), "native" | "local") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| state_dir.clone());
        match bind_workspace(&profile, &cwd).await {
            Ok((supervisor, binding)) => match gateway.set_workspace_mcp(binding) {
                Ok(()) => Some(supervisor),
                Err(_) => {
                    let _ = supervisor.shutdown().await;
                    if let Some(helper) = helper {
                        let _ = helper.shutdown().await;
                    }
                    eprintln!("acp workspace: invalid service binding");
                    return 2;
                }
            },
            Err(error) => {
                if let Some(helper) = helper {
                    let _ = helper.shutdown().await;
                }
                eprintln!("acp workspace: {error}");
                return 2;
            }
        }
    } else {
        None
    };
    let registry = gateway.lifecycle().registry();
    let sig = shutdown.clone();
    let sig_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sighup = signal(SignalKind::hangup()).ok();
            let mut sigint = signal(SignalKind::interrupt()).ok();
            async fn next_term_signal(
                sigterm: &mut Option<tokio::signal::unix::Signal>,
                sighup: &mut Option<tokio::signal::unix::Signal>,
                sigint: &mut Option<tokio::signal::unix::Signal>,
            ) -> i32 {
                let term = async {
                    match sigterm.as_mut() {
                        Some(s) => s.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let hup = async {
                    match sighup.as_mut() {
                        Some(s) => s.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let int = async {
                    match sigint.as_mut() {
                        Some(s) => s.recv().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    Some(()) = term => libc::SIGTERM,
                    Some(()) = hup => libc::SIGHUP,
                    Some(()) = int => libc::SIGINT,
                    else => std::future::pending().await,
                }
            }
            let _first = next_term_signal(&mut sigterm, &mut sighup, &mut sigint).await;
            sig.cancel();
            let second = next_term_signal(&mut sigterm, &mut sighup, &mut sigint).await;
            unsafe {
                libc::signal(second, libc::SIG_DFL);
                let mut set: libc::sigset_t = std::mem::zeroed();
                if libc::sigemptyset(&mut set) == 0 && libc::sigaddset(&mut set, second) == 0 {
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                }
                libc::raise(second);
            }
            std::process::exit(128 + second);
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            sig.cancel();
            let _ = tokio::signal::ctrl_c().await;
            std::process::exit(130);
        }
    });
    let served = gateway.serve_stdio().await;
    sig_task.abort();
    shutdown.cancel();
    let deadline = gateway
        .stdio_cleanup_deadline()
        .unwrap_or_else(|| std::time::Instant::now() + acp_cfg.limits.cleanup_hard);
    let unconfirmed = wait_for_acp_cleanup(
        deadline.saturating_duration_since(std::time::Instant::now()),
        &TokioCleanupClock,
        || registry.live_identities(),
    )
    .await;
    let stdio = gateway
        .stdio_cleanup_status()
        .unwrap_or(acp::StdioCleanupStatus {
            retirement_thread_joined: true,
            ..Default::default()
        });
    // Fixed identities for the actual IO owner and its retained thread handle;
    // no count-based guess and no dynamically growing stdio resource registry.
    let stdio_unconfirmed = [
        stdio.pending_input.then_some("stdio:stdin"),
        stdio.pending_output.then_some("stdio:stdout"),
        (!stdio.retirement_thread_joined).then_some("stdio:retirement_thread"),
    ];
    let mut live = unconfirmed.len() + stdio_unconfirmed.iter().flatten().count();
    drop(gateway);
    if let Some(helper) = helper {
        live = live.saturating_add(helper.shutdown().await);
    }
    if let Some(workspace_service) = workspace_service {
        live = live.saturating_add(workspace_service.shutdown().await);
    }
    eprintln!(
        "{} stdio_unconfirmed={},{},{}",
        format_acp_shutdown(live, &unconfirmed),
        stdio_unconfirmed[0].unwrap_or("-"),
        stdio_unconfirmed[1].unwrap_or("-"),
        stdio_unconfirmed[2].unwrap_or("-")
    );
    eprintln!("acp_stdio_cleanup pending_input={} pending_output={} failed_input={} failed_output={} thread_joined={} thread_failed={} io_failed={} soft_deadline_exceeded={}",
        stdio.pending_input, stdio.pending_output, stdio.failed_input, stdio.failed_output,
        stdio.retirement_thread_joined, stdio.retirement_thread_failed, stdio.io_failed, stdio.soft_deadline_exceeded);
    let cleanup_finished =
        unconfirmed.is_empty() && live == 0 && stdio.confirmed() && !stdio.retirement_thread_failed;
    match served {
        Ok(()) if cleanup_finished => 0,
        Err(error) if cleanup_finished => {
            let message = redact_secrets(&error.to_string(), &secrets);
            if connection_ended(&message) {
                0
            } else {
                eprintln!("acp connection closed: {message}");
                1
            }
        }
        Ok(()) => 1,
        Err(error) => {
            let message = redact_secrets(&error.to_string(), &secrets);
            if !connection_ended(&message) {
                eprintln!("acp connection closed: {message}");
            }
            1
        }
    }
}

#[async_trait]
pub trait AcpCleanupClock: Send + Sync {
    fn now(&self) -> std::time::Instant;
    async fn sleep(&self, duration: std::time::Duration);
}

struct TokioCleanupClock;

#[async_trait]
impl AcpCleanupClock for TokioCleanupClock {
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }

    async fn sleep(&self, duration: std::time::Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Wait until `pending` is empty, or until `hard` elapses. The returned names are
/// resources still unconfirmed at the deadline. An empty list means cleanup finished.
pub async fn wait_for_acp_cleanup<C: AcpCleanupClock>(
    hard: std::time::Duration,
    clock: &C,
    pending: impl Fn() -> Vec<String>,
) -> Vec<String> {
    let deadline = clock.now() + hard;
    loop {
        let pending = pending();
        if pending.is_empty() {
            return Vec::new();
        }
        let now = clock.now();
        if now >= deadline {
            return pending;
        }
        let slice = (deadline - now).min(std::time::Duration::from_millis(20));
        clock.sleep(slice).await;
    }
}

pub fn format_acp_shutdown(live: usize, unconfirmed: &[String]) -> String {
    if unconfirmed.is_empty() {
        format!("acp_shutdown live_owned_resources={live}")
    } else {
        format!(
            "acp_shutdown live_owned_resources={live} unconfirmed={}",
            unconfirmed.join(" ")
        )
    }
}

fn connection_ended(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("eof")
        || lower.contains("closed")
        || lower.contains("unexpected end")
        || lower.contains("broken pipe")
}

fn push_secret(secrets: &mut Vec<String>, value: &str) {
    if value.len() >= 6 && !secrets.iter().any(|existing| existing == value) {
        secrets.push(value.to_string());
    }
}

fn secret_values(cfg: &AppConfig) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Some(key) = &cfg.api_key {
        push_secret(&mut secrets, key);
    }
    for (_, value) in &cfg.headers {
        push_secret(&mut secrets, value);
    }
    for (_, value) in &cfg.query_params {
        push_secret(&mut secrets, value);
    }
    for provider in &cfg.catalog.providers {
        if let Some(key) = &provider.api_key {
            push_secret(&mut secrets, key);
        }
        for (_, value) in &provider.headers {
            push_secret(&mut secrets, value);
        }
        for (_, value) in &provider.query_params {
            push_secret(&mut secrets, value);
        }
    }
    for server in cfg.mcp_servers.values() {
        for value in server.headers.values() {
            push_secret(&mut secrets, value);
        }
        for value in server.env.values() {
            push_secret(&mut secrets, value);
        }
    }
    secrets
}

fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "<redacted>");
        }
    }
    out
}

const CACHE_TRACE_TARGET: &str = "tandrio::prompt_cache";

fn parse_level_filter(raw: &str) -> Option<LevelFilter> {
    if raw.eq_ignore_ascii_case("off") {
        Some(LevelFilter::OFF)
    } else if raw.eq_ignore_ascii_case("error") {
        Some(LevelFilter::ERROR)
    } else if raw.eq_ignore_ascii_case("warn") {
        Some(LevelFilter::WARN)
    } else if raw.eq_ignore_ascii_case("info") {
        Some(LevelFilter::INFO)
    } else if raw.eq_ignore_ascii_case("debug") {
        Some(LevelFilter::DEBUG)
    } else if raw.eq_ignore_ascii_case("trace") {
        Some(LevelFilter::TRACE)
    } else {
        None
    }
}

struct LogFilter {
    default_level: LevelFilter,
    cache_default_level: LevelFilter,
    directives: Vec<(String, LevelFilter)>,
    has_directives: bool,
}

impl LogFilter {
    fn acp(rust_log: &str, rolling: bool) -> Self {
        // The legacy text visitor can include the cache key. Keep that target
        // opt-in on stderr and --log-file, unlike the allowlisted JSON sink.
        let cache = if rolling {
            LevelFilter::INFO
        } else {
            LevelFilter::OFF
        };
        Self::parse(rust_log, LevelFilter::INFO, cache)
    }

    fn parse(
        rust_log: &str,
        mut default_level: LevelFilter,
        mut cache_default_level: LevelFilter,
    ) -> Self {
        let mut directives = Vec::new();
        let mut has_directives = false;
        for part in rust_log.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((target, level_raw)) = part.split_once('=') {
                let target = target.trim();
                let level_raw = level_raw.trim();
                if !target.is_empty() {
                    if let Some(level) = parse_level_filter(level_raw) {
                        directives.push((target.to_string(), level));
                        has_directives = true;
                    }
                }
            } else if let Some(level) = parse_level_filter(part) {
                default_level = level;
                cache_default_level = level;
                has_directives = true;
            } else if is_valid_trace_target(part) {
                directives.push((part.to_string(), LevelFilter::TRACE));
                has_directives = true;
            }
        }
        Self {
            default_level,
            cache_default_level,
            directives,
            has_directives,
        }
    }

    fn limit_for_target(&self, target: &str) -> LevelFilter {
        self.directives
            .iter()
            .filter(|(prefix, _)| {
                target == prefix
                    || target
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with("::"))
            })
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, level)| *level)
            .unwrap_or_else(|| {
                if target == CACHE_TRACE_TARGET {
                    self.cache_default_level
                } else {
                    self.default_level
                }
            })
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let limit = self.limit_for_target(metadata.target());
        LevelFilter::from_level(*metadata.level()) <= limit
    }

    fn max_level(&self) -> LevelFilter {
        self.directives.iter().map(|(_, level)| *level).fold(
            self.default_level.max(self.cache_default_level),
            LevelFilter::max,
        )
    }
}

enum LogSink {
    Stderr,
    File(Mutex<std::fs::File>),
    Rolling(Mutex<crate::rolling_log::RollingLog>, Option<LogFilter>),
}

impl LogSink {
    fn rolling(home: &Path, stderr: Option<LogFilter>) -> Self {
        Self::Rolling(
            Mutex::new(crate::rolling_log::RollingLog::new(home)),
            stderr,
        )
    }
}

fn is_valid_trace_target(part: &str) -> bool {
    !part.is_empty()
        && part.split("::").all(|seg| {
            let mut chars = seg.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

fn open_log_file(path: &Path) -> Result<std::fs::File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|err| format!("failed to open log file '{}': {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("failed to inspect log file '{}': {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "log file '{}' must be a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(format!(
                "failed to inspect flags for log file '{}': {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) } != 0 {
            return Err(format!(
                "failed to configure log file '{}': {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed to secure log file '{}': {err}", path.display()))?;
    }
    Ok(file)
}

pub(crate) fn install_standalone_tracing(
    cfg: &AppConfig,
    log_file: Option<&Path>,
    print_mode: bool,
    home: Option<&Path>,
) -> Result<(), String> {
    let rust_log = std::env::var("RUST_LOG").unwrap_or_default();
    if let Some(path) = log_file {
        let file = open_log_file(path)?;
        let filter = LogFilter::parse(&rust_log, LevelFilter::INFO, LevelFilter::INFO);
        let _ = install_tracing_subscriber(
            secret_values(cfg),
            false,
            filter,
            LogSink::File(Mutex::new(file)),
        );
    } else if let Some(home) = home {
        let filter = LogFilter::parse(&rust_log, LevelFilter::INFO, LevelFilter::INFO);
        // Keep explicitly requested headless stderr diagnostics. Never echo into the TUI.
        let stderr =
            print_mode.then(|| LogFilter::parse(&rust_log, LevelFilter::OFF, LevelFilter::OFF));
        let _ = install_tracing_subscriber(
            secret_values(cfg),
            false,
            filter,
            LogSink::rolling(home, stderr),
        );
    } else if print_mode {
        let filter = LogFilter::parse(&rust_log, LevelFilter::OFF, LevelFilter::OFF);
        if filter.has_directives {
            let _ = install_tracing_subscriber(secret_values(cfg), false, filter, LogSink::Stderr);
        }
    }
    Ok(())
}

fn install_tracing_subscriber(
    secrets: Vec<String>,
    acp: bool,
    filter: LogFilter,
    sink: LogSink,
) -> bool {
    tracing::subscriber::set_global_default(StderrTracing {
        acp,
        filter,
        sink,
        next: AtomicU64::new(1),
        secrets: Arc::new(secrets),
    })
    .is_ok()
}

struct StderrTracing {
    acp: bool,
    filter: LogFilter,
    sink: LogSink,
    next: AtomicU64,
    secrets: Arc<Vec<String>>,
}

impl Subscriber for StderrTracing {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.enabled(metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.filter.max_level())
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed).max(1))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        let now = chrono::Utc::now();
        let plain_text = || {
            let mut visitor = RedactingVisit {
                secrets: &self.secrets,
                cache_target: event.metadata().target() == CACHE_TRACE_TARGET,
                fields: String::new(),
            };
            event.record(&mut visitor);
            let prefix = if self.acp {
                "acp_trace"
            } else {
                "tandrio_trace"
            };
            format!(
                "{prefix} {} {}{}",
                event.metadata().level(),
                event.metadata().target(),
                visitor.fields
            )
        };
        // A closed diagnostic pipe must not unwind the turn or skip the file sink.
        let write_stderr = || {
            let line = plain_text();
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        };
        match &self.sink {
            LogSink::Stderr => write_stderr(),
            LogSink::File(file) => {
                let line = plain_text();
                let ts = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                let mut guard = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = writeln!(*guard, "{ts} {line}");
            }
            LogSink::Rolling(file, stderr) => {
                if stderr
                    .as_ref()
                    .is_some_and(|filter| filter.enabled(event.metadata()))
                {
                    write_stderr();
                }
                let Some(line) = json_log_line(event, now, &self.secrets) else {
                    return;
                };
                let mut guard = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = guard.write(now.with_timezone(&chrono::Local).date_naive(), &line);
            }
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

// Rolling logs are always on. Never derive an event name from a formatted
// message, which may contain user content or an entire provider error.
fn json_log_line(
    event: &tracing::Event<'_>,
    now: chrono::DateTime<chrono::Utc>,
    secrets: &[String],
) -> Option<String> {
    let metadata = event.metadata();
    let mut visitor = JsonVisit {
        secrets,
        target: metadata.target(),
        fields: serde_json::Map::new(),
    };
    event.record(&mut visitor);
    let mut fields = visitor.fields;
    let name = fields
        .remove("kind")
        .filter(|v| v.is_string())
        .unwrap_or_else(|| metadata.name().into());
    fields.insert("event".into(), name);
    fields.insert(
        "timestamp".into(),
        now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into(),
    );
    fields.insert("level".into(), metadata.level().as_str().into());
    fields.insert("pid".into(), std::process::id().into());
    fields.insert("target".into(), metadata.target().into());
    let mut line = serde_json::to_string(&fields).ok()?;
    line.push('\n');
    Some(line)
}

struct JsonVisit<'a> {
    secrets: &'a [String],
    target: &'a str,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl JsonVisit<'_> {
    fn number(&mut self, field: &Field, value: impl Into<serde_json::Value>) {
        let name = field.name();
        // Only typed measurements get exceptions to the credential filter.
        if !secret_field(name)
            || matches!(
                name,
                "first_token_ms"
                    | "response_headers_ms"
                    | "input_tokens"
                    | "output_tokens"
                    | "cached_input_tokens"
                    | "cache_creation_input_tokens"
                    | "total_tokens"
                    | "reasoning_tokens"
                    | "before_tokens"
                    | "after_tokens"
                    | "saved_tokens"
                    | "request_tokens"
                    | "request_input_tokens"
                    | "context_tokens"
                    | "estimated_tokens"
                    | "estimated_input_tokens"
                    | "budget_tokens"
                    | "max_output_tokens"
            )
        {
            self.fields.insert(name.into(), value.into());
        }
    }

    // Only identifiers and diagnostic labels may carry text. In particular,
    // skip message, error, full URLs, paths, tool data, thinking and cache keys,
    // even under RUST_LOG=trace. Do not format unknown Debug values.
    fn text_field(&self, name: &str) -> bool {
        match name {
            // Approval audit reasons, unlike reset and retry codes, are free text.
            "reason" => matches!(
                self.target,
                "sampler::request"
                    | CACHE_TRACE_TARGET
                    | "tandrio::turn"
                    | "tandrio::compaction"
                    | "tandrio::catalog"
            ),
            "sent" | "next" | "label" => self.target == "sampler::request",
            "source" | "decision" | "action" | "outcome" => true,
            "status" => self.target == CACHE_TRACE_TARGET,
            "failure" | "endpoint_id" | "origin" => self.target == "tandrio::approval",
            _ => matches!(
                name,
                "kind"
                    | "session_id"
                    | "parent_session_id"
                    | "turn_id"
                    | "request_id"
                    | "tool_call_id"
                    | "compaction_id"
                    | "model"
                    | "provider"
                    | "provider_id"
                    | "backend"
                    | "previous_model"
                    | "current_model"
                    | "from_model"
                    | "to_model"
                    | "old_model"
                    | "new_model"
                    | "previous_backend"
                    | "current_backend"
                    | "input_stage"
                    | "request_kind"
                    | "request_type"
                    | "stage"
                    | "phase"
                    | "trigger"
                    | "stop_reason"
                    | "error_kind"
                    | "error_class"
                    | "error_category"
                    | "retry_reason"
                    | "cache_mode"
                    | "changed"
                    | "changed_sections"
                    | "previous_format"
                    | "current_format"
            ),
        }
    }
}

impl Visit for JsonVisit<'_> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if !secret_field(field.name()) || field.name() == "cache_key_expected" {
            self.fields.insert(field.name().into(), value.into());
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.number(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.number(field, value);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.number(field, serde_json::Number::from_u128(value));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.number(field, serde_json::Number::from_i128(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.number(field, value);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();
        if !self.text_field(name) {
            return;
        }
        let allowed = match name {
            "status" => matches!(value, "completed" | "failed" | "empty"),
            "reason" | "failure" | "sent" | "next" | "source" | "decision" | "action"
            | "outcome" => {
                !value.is_empty()
                    && value.len() <= 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }
            // Only the endpoint fingerprint and canonical HTTP(S) origin are
            // diagnostic. Reject credentials, paths, query strings and fragments.
            "endpoint_id" => {
                value == "endpoint_unknown"
                    || (value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit()))
            }
            "origin" => url::Url::parse(value).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.origin().ascii_serialization() == value
            }),
            _ => true,
        };
        if allowed {
            self.fields
                .insert(name.into(), redact_secrets(value, self.secrets).into());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if self.text_field(field.name()) {
            self.record_str(field, &format!("{value:?}"));
        }
    }
}

struct RedactingVisit<'a> {
    cache_target: bool,
    secrets: &'a [String],
    fields: String,
}

impl Visit for RedactingVisit<'_> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if self.cache_target && field.name() == "cache_key_expected" {
            self.append(field.name(), if value { "true" } else { "false" });
        } else {
            self.record_debug(field, &value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.push(field.name(), &format!("{value:?}"), false);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(
            field.name(),
            value,
            self.cache_target && field.name() == "prompt_cache_key",
        );
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if self.cache_target
            && matches!(
                field.name(),
                "input_tokens" | "cached_input_tokens" | "cache_creation_input_tokens"
            )
        {
            self.append(field.name(), &value.to_string());
        } else {
            self.record_debug(field, &value);
        }
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if self.cache_target && field.name() == "cache_hit_percent" {
            self.append(field.name(), &value.to_string());
        } else {
            self.record_debug(field, &value);
        }
    }
}

impl RedactingVisit<'_> {
    fn push(&mut self, name: &str, value: &str, safe_key_field: bool) {
        let sensitive = if safe_key_field {
            self.secrets
                .iter()
                .any(|secret| !secret.is_empty() && value.contains(secret))
        } else {
            secret_field(name) || self.cache_target && name == "cache_hit_percent"
        };
        if sensitive {
            self.append(name, "<redacted>");
        } else {
            self.append(name, &redact_secrets(value, self.secrets));
        }
    }

    fn append(&mut self, name: &str, rendered: &str) {
        self.fields.push(' ');
        self.fields.push_str(name);
        self.fields.push('=');
        self.fields.push_str(rendered);
    }
}

fn secret_field(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("key")
        || name.contains("token")
        || name.contains("secret")
        || name.contains("authorization")
        || name.contains("password")
        || name.contains("header")
        || name.contains("credential")
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    pid != 0 && unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod small_model_tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use acp::{ConnectionId, CredentialSource, ProviderOverlaySnapshot, ServerLimits};
    use clap::Parser;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tools::AtomicPermission;

    fn native_profile() -> WorkspaceProfileConfig {
        WorkspaceProfileConfig {
            name: "local".into(),
            namespace: "native".into(),
            writable_roots: Vec::new(),
            trusted_roots: Vec::new(),
            service: None,
            service_args: Vec::new(),
        }
    }

    use super::*;

    struct MockRequest {
        auth_header: Option<String>,
        headers: Vec<String>,
        body: String,
    }

    impl MockRequest {
        fn header(&self, name: &str) -> Option<String> {
            let prefix = format!("{}:", name.to_ascii_lowercase());
            self.headers.iter().find_map(|line| {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with(&prefix) {
                    line.split_once(':').map(|(_, v)| v.trim().to_string())
                } else {
                    None
                }
            })
        }
    }

    struct MockServer {
        url: String,
        hits: AtomicUsize,
        requests: Mutex<Vec<MockRequest>>,
        replies: Mutex<VecDeque<String>>,
        auxiliary: bool,
    }

    impl MockServer {
        async fn spawn(replies: impl IntoIterator<Item = String>) -> Arc<Self> {
            Self::start(replies, false).await
        }

        async fn spawn_auxiliary() -> Arc<Self> {
            Self::start([], true).await
        }

        async fn start(replies: impl IntoIterator<Item = String>, auxiliary: bool) -> Arc<Self> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = Arc::new(Self {
                url: format!("http://127.0.0.1:{port}/v1"),
                hits: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into_iter().collect()),
                auxiliary,
            });
            let serve = Arc::clone(&server);
            tokio::spawn(async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    let srv = Arc::clone(&serve);
                    tokio::spawn(async move {
                        let _ = handle_sse(socket, srv).await;
                    });
                }
            });
            server
        }

        fn hit_count(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        fn aux_request_count(&self) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| is_aux_request(&r.body))
                .count()
        }

        fn primary_request_count(&self) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| !is_aux_request(&r.body))
                .count()
        }

        fn requests(&self) -> Vec<MockRequest> {
            let guard = self.requests.lock().unwrap();
            guard
                .iter()
                .map(|r| MockRequest {
                    auth_header: r.auth_header.clone(),
                    headers: r.headers.clone(),
                    body: r.body.clone(),
                })
                .collect()
        }
    }

    fn is_approval_request(body: &str) -> bool {
        serde_json::from_str::<Value>(body).is_ok_and(|request| {
            request
                .pointer("/tool_choice/function/name")
                .and_then(Value::as_str)
                == Some("respond_approval")
        })
    }

    fn is_aux_request(body: &str) -> bool {
        is_approval_request(body)
            || body.contains(
                "You are a security classifier for an AI coding agent operating in auto mode.",
            )
            || body.contains("Generate a concise title that captures")
            || body.contains("Classify the reasoning difficulty of the user's programming task.")
    }

    fn text_sse(text: &str) -> String {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {"content": text},
                "finish_reason": Value::Null
            }]
        });
        format!(
            "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
        )
    }

    fn tool_call_sse(id: &str, name: &str, arguments: &str) -> String {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments
                        }
                    }]
                },
                "finish_reason": Value::Null
            }]
        });
        format!(
            "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
        )
    }

    fn factory_test_config(base_url: &str) -> String {
        format!(
            r#"
[[providers]]
id = "main"
api = "chat_completions"
base_url = "{base_url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "test-model"
"#
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn factory_projection_failure_closes_actor_and_history() {
        let dir = tempfile::tempdir().unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("native".into(), dir.path().to_path_buf(), vec![])
                .unwrap();
        let cli = Cli::try_parse_from(["tandrio", "--acp"]).unwrap();
        let cfg = crate::load_config(
            &cli,
            &EnvSnapshot::default(),
            Some(&factory_test_config("http://127.0.0.1:9/v1")),
        )
        .unwrap();
        let (route, _) = crate::route_snapshots(&cfg);
        let scope = scope_for_route(&route, cfg.auto_compact_threshold_percent).unwrap();
        let wiring = shell::SessionWiring::new(scope.provider_scope.clone())
            .with_subagents(false)
            .with_storage(SessionStorageLayout {
                root: dir.path().to_path_buf(),
            });
        let handle = AgentHost::new_session_in_workspace(
            workspace.clone(),
            scope,
            Arc::new(AtomicPermission::allow_all()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();
        persist_session_manifest(&handle, &workspace).await.unwrap();
        let path = handle.session_path();
        assert!(chat::session_manifest_path(&path).is_file());
        let probe = handle.actor_exit_probe();
        assert!(!probe.exited());
        assert!(matches!(
            chat::SessionWriteLease::acquire(&path),
            Err(chat::ChatError::WriterActive)
        ));
        let expected = ProtocolError::internal("journal open failed");

        let Err(error) = project_with_cleanup(handle, workspace, |handle, _| {
            Err((Box::new(handle), expected.clone()))
        })
        .await
        else {
            panic!("journal failure unexpectedly yielded a runtime session");
        };

        assert_eq!(error, expected);
        assert!(probe.exited());
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn factory_max_turns_precedence() {
        let mock = MockServer::spawn(
            (0..7).map(|i| tool_call_sse(&format!("list-{i}"), "list_dir", r#"{"file_path":"."}"#)),
        )
        .await;
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let storage = SessionStorageLayout {
            root: state.path().to_path_buf(),
        };
        let config_file = state.path().join("config.toml");
        let toml = factory_test_config(&mock.url);
        std::fs::write(&config_file, &toml).unwrap();
        let cli = Cli::try_parse_from(["tandrio", "--acp"]).unwrap();
        let cfg = crate::load_config(&cli, &EnvSnapshot::default(), Some(&toml)).unwrap();
        let factory = Arc::new(TandrioSessionFactory::new(
            cfg,
            storage.clone(),
            native_profile(),
            PermissionMode::Default,
            Some(7),
            SkillPaths {
                user_dir: None,
                home: None,
                config_dir: None,
            },
        ));
        let shutdown = CancellationToken::new();
        let _shutdown = shutdown.clone().drop_guard();
        let gateway = Gateway::new(
            factory.clone(),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown,
            },
        );
        let auth = gateway
            .install_auth(
                Arc::new(AppCredentialSource::new(Some(config_file), cli)),
                "main",
            )
            .unwrap();
        auth.login(acp::CONFIGURED_CREDENTIALS).unwrap();
        factory.install_sampling_access(auth);
        let (mut start, mut bindings) =
            gateway.open_inputs(workspace.path().to_path_buf()).unwrap();
        start.max_turns = Some(3);
        bindings.delivery = shell::EventDeliveryPolicy::Native;
        bindings.permission = Arc::new(AtomicPermission::allow_all());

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
        let outcome = tokio::time::timeout(Duration::from_secs(10), result)
            .await
            .expect("turn timed out")
            .expect("session dropped the prompt");
        runtime.handle.shutdown().await.unwrap();
        runtime.handle.shutdown_history().await.unwrap();
        assert_eq!(outcome, shell::TurnOutcome::MaxTurnsReached { limit: 3 });
    }

    async fn handle_sse(socket: TcpStream, server: Arc<MockServer>) -> std::io::Result<()> {
        let mut reader = BufReader::new(socket);
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Ok(());
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            headers.push(line);
        }
        let auth_header = headers.iter().find_map(|h| {
            let lower = h.to_ascii_lowercase();
            lower
                .strip_prefix("authorization:")
                .map(|v| v.trim().to_string())
        });
        let content_length = headers
            .iter()
            .find_map(|h| {
                h.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body).await?;
        }
        let body = String::from_utf8_lossy(&body).into_owned();
        let sse = if server.auxiliary && is_approval_request(&body) {
            tool_call_sse(
                "approval",
                "respond_approval",
                r#"{"verdict":"allow","reason":""}"#,
            )
        } else if server.auxiliary && body.contains("Classify the reasoning difficulty") {
            text_sse("medium")
        } else if server.auxiliary {
            text_sse("Run a shell command")
        } else {
            server
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| text_sse("ok"))
        };
        server.requests.lock().unwrap().push(MockRequest {
            auth_header,
            headers,
            body,
        });
        server.hits.fetch_add(1, Ordering::SeqCst);
        let mut socket = reader.into_inner();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.shutdown().await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_factory_small_model_authorization_and_provider_disable_isolation() {
        let alt_mock = MockServer::spawn_auxiliary().await;
        let work_dir = tempfile::tempdir().unwrap();
        let approved_marker = work_dir.path().join("approved.txt");
        let blocked_marker = work_dir.path().join("blocked-after-disable.txt");
        let main_mock = MockServer::spawn([
            tool_call_sse(
                "c1",
                "bash",
                &json!({"command": "printf ok > approved.txt"}).to_string(),
            ),
            text_sse("turn-1-done"),
            tool_call_sse(
                "c2",
                "bash",
                &json!({"command": format!("echo nope > {}", blocked_marker.display())})
                    .to_string(),
            ),
            text_sse("turn-2-done"),
        ])
        .await;

        let state_dir = tempfile::tempdir().unwrap();
        let tandrio_dir = state_dir.path().join(".tandrio");
        std::fs::create_dir_all(&tandrio_dir).unwrap();
        let config_file = tandrio_dir.join("config.toml");
        let toml_text = format!(
            r#"
provider = "main"
model = "main-model"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{main_url}"
api_key = "main-secret"
model_discovery = false
[[providers.models]]
id = "main-model"
reasoning = true
[providers.models.thinking_level_map]
low = "low"
high = "high"

[[providers]]
id = "alt"
api = "chat_completions"
base_url = "{alt_url}"
api_key = "alt-secret"
model_discovery = false
[[providers.models]]
id = "alt-small"

[small_model]
provider = "alt"
model = "alt-small"
"#,
            main_url = main_mock.url,
            alt_url = alt_mock.url
        );
        std::fs::write(&config_file, &toml_text).unwrap();

        let cli = Cli::try_parse_from(["tandrio", "--acp", "--auto"]).unwrap();
        assert_eq!(permission_mode_from_cli(&cli), PermissionMode::Auto);
        let cfg = load_startup_config(&cli, &EnvSnapshot::default(), Some(state_dir.path()))
            .expect("load_startup_config");
        assert!(cfg.small_model.is_some());

        let factory = Arc::new(TandrioSessionFactory::new(
            cfg.clone(),
            acp::SessionStorageLayout {
                root: state_dir.path().to_path_buf(),
            },
            native_profile(),
            permission_mode_from_cli(&cli),
            None,
            SkillPaths {
                user_dir: None,
                home: Some(state_dir.path().to_path_buf()),
                config_dir: config_file.parent().map(Path::to_path_buf),
            },
        ));
        let shutdown = CancellationToken::new();
        let gateway = Gateway::new(
            factory.clone(),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage: acp::SessionStorageLayout {
                    root: state_dir.path().to_path_buf(),
                },
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown,
            },
        );
        let auth = gateway
            .install_auth(
                Arc::new(AppCredentialSource::new(
                    Some(config_file.clone()),
                    cli.clone(),
                )),
                "main",
            )
            .expect("install_auth");
        factory.install_auth(auth.clone());
        factory.install_sampling_access(auth.clone());
        auth.login(acp::CONFIGURED_CREDENTIALS).expect("login main");

        let enabled_ctx = FactoryContext {
            connection: ConnectionId::fresh(),
            providers: ProviderOverlaySnapshot::default(),
            auth_generation: 1,
        };
        let routes = factory.projected_routes(&enabled_ctx);
        let startup = factory.startup_route(&enabled_ctx, &routes).unwrap();

        // 1. Pre-session disabled alt provider -> UnavailableInConnection
        let mut disabled_overlay = ProviderOverlaySnapshot::default();
        disabled_overlay.disabled.insert("alt".into());
        let disabled_ctx = FactoryContext {
            connection: ConnectionId::fresh(),
            providers: disabled_overlay,
            auth_generation: 1,
        };
        let disabled_routes = factory.projected_routes(&disabled_ctx);
        let disabled_projected =
            factory.projected_small_model(&disabled_ctx, &disabled_routes, &startup);
        assert!(
            matches!(
                disabled_projected,
                SmallModelRoute::UnavailableInConnection {
                    ref provider,
                    ref model
                } if provider == "alt" && model == "alt-small"
            ),
            "expected UnavailableInConnection, got {disabled_projected:?}"
        );

        // 2. Enabled alt provider -> projected_small_model authorizes alt credentials via ConnectionAuth
        assert!(!auth.has_grant("alt"));
        let small_route = factory.projected_small_model(&enabled_ctx, &routes, &startup);
        assert!(
            !auth.has_grant("alt"),
            "aux scope must not promote provider-wide grant"
        );
        assert!(
            matches!(
                sampler::SamplingAccess::begin_turn(
                    auth.as_ref(),
                    &protocol::ProviderScope::new(
                        protocol::ApiBackend::ChatCompletions,
                        "alt",
                        "alt-small",
                    ),
                ),
                Err(sampler::SamplingAccessError::AuthRequired)
            ),
            "strict ConnectionAuth must reject unlogged aux scope"
        );
        assert!(
            !sampler::SamplingAccess::allows_child_model(auth.as_ref(), "alt", "alt-small"),
            "an auxiliary grant cannot enable the explorer grade"
        );
        assert!(sampler::SamplingAccess::allows_child_model(
            auth.as_ref(),
            &startup.route_name,
            &startup.model_id
        ));
        let aux_access = auth.aux_sampling_access();
        assert!(
            sampler::SamplingAccess::begin_turn(
                aux_access.as_ref(),
                &protocol::ProviderScope::new(
                    protocol::ApiBackend::ChatCompletions,
                    "alt",
                    "alt-small",
                ),
            )
            .is_ok(),
            "registered aux small-model scope must be authorized on aux_sampling_access"
        );
        let SmallModelRoute::Available(ref snap) = small_route else {
            panic!("expected Available small_model, got {small_route:?}");
        };
        assert_eq!(snap.route_name, "alt");
        assert!(snap.endpoint.api_key.is_none(), "route must stay redacted");

        // 3. Live session executes Auto bash approval using ConnectionAuth for "alt" (alt-secret header)
        let scope = scope_for_route(&startup, cfg.auto_compact_threshold_percent).unwrap();
        let policy = crate::session_wiring_from_app_config(
            &cfg,
            work_dir.path(),
            scope.provider_scope.clone(),
        )
        .unwrap();
        let catalog_access = gateway.catalog();
        let disabled_ref = Arc::clone(&catalog_access);
        let wiring = policy
            .with_small_model(small_route)
            .with_sampling_access(auth.clone())
            .with_aux_sampling_access(aux_access)
            .with_sampler_override(SamplerHandle::spawn_with_access(
                scope.clone(),
                auth.clone(),
            ))
            .with_disabled_providers(move |visit| disabled_ref.inspect_disabled(visit))
            .with_permission_mode(PermissionMode::Auto);
        let handle = AgentHost::new_session_in_workspace(
            protocol::WorkspaceIdentity::new(
                "native".into(),
                work_dir.path().to_path_buf(),
                vec![],
            )
            .unwrap(),
            scope,
            Arc::new(AtomicPermission::deny_by_default()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();
        handle.set_effort_auto(true).await.unwrap();
        let mut events = handle.subscribe().unwrap();
        let (tx1, _rx1) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "run echo".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx1,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(tokio::time::Instant::now() < deadline, "turn 1 timed out");
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Some(shell::SessionEvent::TurnEnded { .. })) => break,
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        // Wait for Turn 1's detached background title task so its pre-disable HTTP hit finishes cleanly.
        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while alt_mock.hit_count() < 3 && tokio::time::Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let alt_reqs = alt_mock.requests();
        assert_eq!(std::fs::read_to_string(&approved_marker).unwrap(), "ok");
        assert!(
            alt_reqs
                .iter()
                .filter(|r| is_approval_request(&r.body))
                .any(|r| r
                    .auth_header
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case("Bearer alt-secret"))),
            "distinct small_model provider alt must carry authorized alt-secret header: {:?}",
            alt_reqs.iter().map(|r| &r.auth_header).collect::<Vec<_>>()
        );
        assert_eq!(
            main_mock.aux_request_count(),
            0,
            "Turn 1 must route all aux requests to alt, never main_mock"
        );

        // 4. Mid-session disable_provider("alt") -> 0 further HTTP requests hit alt AND 0 aux fallback hits main_mock
        let alt_before = alt_mock.hit_count();
        let main_primary_before = main_mock.primary_request_count();
        auth.disable_provider("alt").unwrap();
        let (tx2, _rx2) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p2".into(),
            text: "follow-up bash with alt disabled".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx2,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut turn2_outcome = None;
        loop {
            assert!(tokio::time::Instant::now() < deadline, "turn 2 timed out");
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Some(shell::SessionEvent::TurnEnded { outcome, .. })) => {
                    turn2_outcome = Some(outcome);
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            turn2_outcome,
            Some(shell::TurnOutcome::PermissionDenied),
            "Layer 3 bash must fail closed via ask->deny when small_model is disabled"
        );
        assert!(
            !blocked_marker.exists(),
            "Layer 3 bash must NOT execute after disable_provider(alt)"
        );
        assert_eq!(
            alt_mock.hit_count(),
            alt_before,
            "disabled small_model provider must receive 0 requests"
        );
        assert_eq!(
            main_mock.aux_request_count(),
            0,
            "disabled small_model must NOT fall back to main_mock for difficulty, approval, or title"
        );
        assert!(
            main_mock.primary_request_count() > main_primary_before,
            "main conversation turn must still reach main_mock while aux roles stay blocked"
        );

        // 4b. Also disable main -> 0 requests hit either alt or main
        auth.disable_provider("main").unwrap();
        let main_before = main_mock.hit_count();
        let (tx3, rx3) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p3".into(),
            text: "blocked main".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx3,
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), rx3).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(alt_mock.hit_count(), alt_before);
        assert_eq!(main_mock.hit_count(), main_before);

        // 5. Missing credentials on alt during projection -> UnavailableInConnection
        std::fs::write(
            &config_file,
            toml_text.replace("api_key = \"alt-secret\"", ""),
        )
        .unwrap();
        let err_factory = Arc::new(TandrioSessionFactory::new(
            cfg,
            acp::SessionStorageLayout {
                root: state_dir.path().to_path_buf(),
            },
            native_profile(),
            PermissionMode::Auto,
            None,
            SkillPaths {
                user_dir: None,
                home: None,
                config_dir: None,
            },
        ));
        let err_gateway = Gateway::new(
            err_factory.clone(),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage: acp::SessionStorageLayout {
                    root: state_dir.path().to_path_buf(),
                },
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        );
        let err_auth = err_gateway
            .install_auth(
                Arc::new(AppCredentialSource::new(Some(config_file), cli)),
                "main",
            )
            .expect("install_auth for err_gateway");
        err_auth
            .login(acp::CONFIGURED_CREDENTIALS)
            .expect("login main on err_gateway");
        assert!(!err_auth.is_disabled("alt"));
        err_factory.install_auth(err_auth);
        let missing_cred = err_factory.projected_small_model(&enabled_ctx, &routes, &startup);
        assert!(
            matches!(
                missing_cred,
                SmallModelRoute::UnavailableInConnection {
                    ref provider,
                    ref model
                } if provider == "alt" && model == "alt-small"
            ),
            "expected UnavailableInConnection, got {missing_cred:?}"
        );

        let _ = handle.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_factory_auth_none_small_model_unavailable_and_revocation_fail_closed() {
        let ollama_mock = MockServer::spawn_auxiliary().await;

        let work_pre = tempfile::tempdir().unwrap();
        let pre_marker = work_pre.path().join("pre-unavailable.txt");
        let main_mock_pre = MockServer::spawn([
            tool_call_sse(
                "c_pre",
                "bash",
                &json!({"command": format!("echo pre > {}", pre_marker.display())}).to_string(),
            ),
            text_sse("pre-done"),
        ])
        .await;

        let state_dir = tempfile::tempdir().unwrap();
        let tandrio_dir = state_dir.path().join(".tandrio");
        std::fs::create_dir_all(&tandrio_dir).unwrap();
        let config_file = tandrio_dir.join("config.toml");
        let pre_toml = format!(
            r#"
provider = "main"
model = "main-model"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{main_url}"
api_key = "main-secret"
model_discovery = false
[[providers.models]]
id = "main-model"
reasoning = true
[providers.models.thinking_level_map]
low = "low"
high = "high"

[[providers]]
id = "ollama"
api = "chat_completions"
base_url = "{ollama_url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "qwen3:8b"

[small_model]
provider = "ollama"
model = "qwen3:8b"
"#,
            main_url = main_mock_pre.url,
            ollama_url = ollama_mock.url
        );
        std::fs::write(&config_file, &pre_toml).unwrap();

        let cli = Cli::try_parse_from(["tandrio", "--acp", "--auto"]).unwrap();
        let cfg_pre = load_startup_config(&cli, &EnvSnapshot::default(), Some(state_dir.path()))
            .expect("load_startup_config");
        let factory_pre = Arc::new(TandrioSessionFactory::new(
            cfg_pre.clone(),
            acp::SessionStorageLayout {
                root: state_dir.path().to_path_buf(),
            },
            native_profile(),
            PermissionMode::Auto,
            None,
            SkillPaths {
                user_dir: None,
                home: Some(state_dir.path().to_path_buf()),
                config_dir: config_file.parent().map(Path::to_path_buf),
            },
        ));
        let gw_pre = Gateway::new(
            factory_pre.clone(),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage: acp::SessionStorageLayout {
                    root: state_dir.path().to_path_buf(),
                },
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        );
        let auth_pre = gw_pre
            .install_auth(
                Arc::new(AppCredentialSource::new(
                    Some(config_file.clone()),
                    cli.clone(),
                )),
                "main",
            )
            .expect("install_auth pre");
        factory_pre.install_auth(auth_pre.clone());
        factory_pre.install_sampling_access(auth_pre.clone());
        auth_pre
            .login(acp::CONFIGURED_CREDENTIALS)
            .expect("login main");

        // 1. Pre-session disabled AuthScheme::None ("ollama") -> UnavailableInConnection
        //    Running an actual Turn with effort_auto=true and Layer 3 bash produces 0 aux hits on BOTH ollama_mock and main_mock_pre.
        let mut disabled_overlay = ProviderOverlaySnapshot::default();
        disabled_overlay.disabled.insert("ollama".into());
        let disabled_ctx = FactoryContext {
            connection: ConnectionId::fresh(),
            providers: disabled_overlay,
            auth_generation: 1,
        };
        let disabled_routes = factory_pre.projected_routes(&disabled_ctx);
        let startup_pre = factory_pre
            .startup_route(&disabled_ctx, &disabled_routes)
            .unwrap();
        let pre_small =
            factory_pre.projected_small_model(&disabled_ctx, &disabled_routes, &startup_pre);
        assert!(matches!(
            pre_small,
            SmallModelRoute::UnavailableInConnection {
                ref provider,
                ref model
            } if provider == "ollama" && model == "qwen3:8b"
        ));

        let scope_pre =
            scope_for_route(&startup_pre, cfg_pre.auto_compact_threshold_percent).unwrap();
        let policy_pre = crate::session_wiring_from_app_config(
            &cfg_pre,
            work_pre.path(),
            scope_pre.provider_scope.clone(),
        )
        .unwrap();
        let cat_pre = gw_pre.catalog();
        let wiring_pre = policy_pre
            .with_small_model(pre_small)
            .with_sampling_access(auth_pre.clone())
            .with_sampler_override(SamplerHandle::spawn_with_access(
                scope_pre.clone(),
                auth_pre.clone(),
            ))
            .with_disabled_providers(move |visit| cat_pre.inspect_disabled(visit))
            .with_permission_mode(PermissionMode::Auto);
        let handle_pre = AgentHost::new_session_in_workspace(
            protocol::WorkspaceIdentity::new(
                "native".into(),
                work_pre.path().to_path_buf(),
                vec![],
            )
            .unwrap(),
            scope_pre,
            Arc::new(AtomicPermission::deny_by_default()),
            None,
            None,
            wiring_pre,
        )
        .await
        .unwrap();
        handle_pre.set_effort_auto(true).await.unwrap();
        let mut events_pre = handle_pre.subscribe().unwrap();
        let (tx_pre, _rx_pre) = tokio::sync::oneshot::channel();
        handle_pre.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "pre-1".into(),
            text: "attempt bash while ollama UnavailableInConnection".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx_pre,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut pre_outcome = None;
        loop {
            assert!(tokio::time::Instant::now() < deadline, "pre turn timed out");
            match tokio::time::timeout(Duration::from_millis(200), events_pre.recv()).await {
                Ok(Some(shell::SessionEvent::TurnEnded { outcome, .. })) => {
                    pre_outcome = Some(outcome);
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            pre_outcome,
            Some(shell::TurnOutcome::PermissionDenied),
            "pre-session UnavailableInConnection must fail closed on Layer 3 bash"
        );
        assert!(!pre_marker.exists());
        assert_eq!(
            ollama_mock.hit_count(),
            0,
            "pre-session UnavailableInConnection ollama must receive 0 requests"
        );
        assert_eq!(
            main_mock_pre.aux_request_count(),
            0,
            "pre-session UnavailableInConnection must send 0 aux fallback requests to main"
        );
        assert_eq!(main_mock_pre.primary_request_count(), 1);
        let _ = handle_pre.shutdown().await;

        // 2. Enabled AuthScheme::None ("ollama") -> Turn 1 routes aux via ollama with no Authorization header,
        //    then post-session disable_provider("ollama") revokes both ollama and aux fallback to main.
        let work_post = tempfile::tempdir().unwrap();
        let approved_marker = work_post.path().join("approved.txt");
        let post_marker = work_post.path().join("post-revoked.txt");
        let main_mock_post = MockServer::spawn([
            tool_call_sse(
                "c_ok",
                "bash",
                &json!({"command": "printf ok > approved.txt"}).to_string(),
            ),
            text_sse("turn-1-ok"),
            tool_call_sse(
                "c_rev",
                "bash",
                &json!({"command": format!("echo rev > {}", post_marker.display())}).to_string(),
            ),
            text_sse("turn-2-ok"),
        ])
        .await;
        let post_toml = pre_toml.replace(&main_mock_pre.url, &main_mock_post.url);
        std::fs::write(&config_file, &post_toml).unwrap();

        let cfg_post = load_startup_config(&cli, &EnvSnapshot::default(), Some(state_dir.path()))
            .expect("load_startup_config post");
        let factory_post = Arc::new(TandrioSessionFactory::new(
            cfg_post.clone(),
            acp::SessionStorageLayout {
                root: state_dir.path().to_path_buf(),
            },
            native_profile(),
            PermissionMode::Auto,
            None,
            SkillPaths {
                user_dir: None,
                home: Some(state_dir.path().to_path_buf()),
                config_dir: config_file.parent().map(Path::to_path_buf),
            },
        ));
        let gw_post = Gateway::new(
            factory_post.clone(),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage: acp::SessionStorageLayout {
                    root: state_dir.path().to_path_buf(),
                },
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        );
        let auth_post = gw_post
            .install_auth(
                Arc::new(AppCredentialSource::new(Some(config_file), cli)),
                "main",
            )
            .expect("install_auth post");
        factory_post.install_auth(auth_post.clone());
        factory_post.install_sampling_access(auth_post.clone());
        auth_post
            .login(acp::CONFIGURED_CREDENTIALS)
            .expect("login main post");

        let enabled_ctx = FactoryContext {
            connection: ConnectionId::fresh(),
            providers: ProviderOverlaySnapshot::default(),
            auth_generation: 1,
        };
        let post_routes = factory_post.projected_routes(&enabled_ctx);
        let post_startup = factory_post
            .startup_route(&enabled_ctx, &post_routes)
            .unwrap();
        assert!(!auth_post.has_grant("ollama"));
        let post_small =
            factory_post.projected_small_model(&enabled_ctx, &post_routes, &post_startup);
        assert!(
            !auth_post.has_grant("ollama"),
            "aux scope must not promote provider-wide grant"
        );
        assert!(
            matches!(
                sampler::SamplingAccess::begin_turn(
                    auth_post.as_ref(),
                    &protocol::ProviderScope::new(
                        protocol::ApiBackend::ChatCompletions,
                        "ollama",
                        "qwen3:8b",
                    ),
                ),
                Err(sampler::SamplingAccessError::AuthRequired)
            ),
            "strict ConnectionAuth must reject unlogged ollama aux scope"
        );
        let post_aux_access = auth_post.aux_sampling_access();
        assert!(
            sampler::SamplingAccess::begin_turn(
                post_aux_access.as_ref(),
                &protocol::ProviderScope::new(
                    protocol::ApiBackend::ChatCompletions,
                    "ollama",
                    "qwen3:8b",
                ),
            )
            .is_ok(),
            "registered ollama aux scope must be authorized on aux_sampling_access"
        );
        assert!(matches!(
            post_small,
            SmallModelRoute::Available(ref snap) if snap.route_name == "ollama" && snap.model_id == "qwen3:8b"
        ));

        let scope_post =
            scope_for_route(&post_startup, cfg_post.auto_compact_threshold_percent).unwrap();
        let policy_post = crate::session_wiring_from_app_config(
            &cfg_post,
            work_post.path(),
            scope_post.provider_scope.clone(),
        )
        .unwrap();
        let cat_post = gw_post.catalog();
        let wiring_post = policy_post
            .with_small_model(post_small)
            .with_sampling_access(auth_post.clone())
            .with_aux_sampling_access(post_aux_access)
            .with_sampler_override(SamplerHandle::spawn_with_access(
                scope_post.clone(),
                auth_post.clone(),
            ))
            .with_disabled_providers(move |visit| cat_post.inspect_disabled(visit))
            .with_permission_mode(PermissionMode::Auto);
        let handle_post = AgentHost::new_session_in_workspace(
            protocol::WorkspaceIdentity::new(
                "native".into(),
                work_post.path().to_path_buf(),
                vec![],
            )
            .unwrap(),
            scope_post,
            Arc::new(AtomicPermission::deny_by_default()),
            None,
            None,
            wiring_post,
        )
        .await
        .unwrap();
        handle_post.set_effort_auto(true).await.unwrap();
        let mut events_post = handle_post.subscribe().unwrap();

        let (tx1, _rx1) = tokio::sync::oneshot::channel();
        handle_post.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "post-1".into(),
            text: "run echo ok".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx1,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "post turn 1 timed out"
            );
            match tokio::time::timeout(Duration::from_millis(200), events_post.recv()).await {
                Ok(Some(shell::SessionEvent::TurnEnded { .. })) => break,
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while ollama_mock.hit_count() < 3 && tokio::time::Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ollama_mock.hit_count() >= 3);
        assert_eq!(std::fs::read_to_string(&approved_marker).unwrap(), "ok");
        assert!(ollama_mock
            .requests()
            .iter()
            .any(|r| is_approval_request(&r.body)));
        assert!(
            ollama_mock
                .requests()
                .iter()
                .all(|r| r.auth_header.is_none()),
            "AuthScheme::None small model must not send Authorization header"
        );
        assert_eq!(main_mock_post.aux_request_count(), 0);

        let ollama_before = ollama_mock.hit_count();
        let main_post_primary_before = main_mock_post.primary_request_count();
        auth_post.disable_provider("ollama").unwrap();
        let (tx2, _rx2) = tokio::sync::oneshot::channel();
        handle_post.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "post-2".into(),
            text: "attempt bash after ollama disable".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx2,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut post_outcome2 = None;
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "post turn 2 timed out"
            );
            match tokio::time::timeout(Duration::from_millis(200), events_post.recv()).await {
                Ok(Some(shell::SessionEvent::TurnEnded { outcome, .. })) => {
                    post_outcome2 = Some(outcome);
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(post_outcome2, Some(shell::TurnOutcome::PermissionDenied));
        assert!(!post_marker.exists());
        assert_eq!(
            ollama_mock.hit_count(),
            ollama_before,
            "disabled AuthScheme::None ollama must receive 0 additional requests"
        );
        assert_eq!(
            main_mock_post.aux_request_count(),
            0,
            "disabled AuthScheme::None ollama must trigger 0 aux fallback requests to main"
        );
        assert!(main_mock_post.primary_request_count() > main_post_primary_before);

        let _ = handle_post.shutdown().await;
    }

    #[test]
    fn projected_small_model_rejects_overridden_provider_without_discovered_models() {
        let cfg = crate::load_config(
            &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
            &crate::EnvSnapshot::default(),
            Some(
                r#"
[[providers]]
id = "main"
api = "chat_completions"
base_url = "https://main.example/v1"
auth = "api_key"
api_key = "k-main"
[[providers.models]]
id = "main-m"

[[providers]]
id = "alt"
api = "chat_completions"
base_url = "https://alt.example/v1"
auth = "api_key"
api_key = "k-alt"
[[providers.models]]
id = "alt-small"

[small_model]
provider = "alt"
model = "alt-small"
"#,
            ),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let factory = TandrioSessionFactory::new(
            cfg,
            acp::SessionStorageLayout {
                root: tmp.path().to_path_buf(),
            },
            native_profile(),
            PermissionMode::Auto,
            None,
            SkillPaths {
                user_dir: None,
                home: None,
                config_dir: None,
            },
        );
        let mut providers = acp::ProviderOverlaySnapshot::default();
        providers.overrides.insert(
            "alt".into(),
            acp::ProviderEndpointOverride {
                api_type: "chat_completions".into(),
                base_url: "https://alt.new.example/v1".into(),
                headers: acp::SecretHeaders::from_pairs(Vec::new()),
            },
        );
        let context = acp::FactoryContext {
            connection: ConnectionId::fresh(),
            providers,
            auth_generation: 1,
        };
        let routes = factory.projected_routes(&context);
        let startup = factory.startup_route(&context, &routes).unwrap();
        let small = factory.projected_small_model(&context, &routes, &startup);
        assert!(
            matches!(small, SmallModelRoute::UnavailableInConnection { ref provider, ref model } if provider == "alt" && model == "alt-small"),
            "overridden small_model provider without discovered models must be UnavailableInConnection: {small:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headers_acp_overlay_stays_literal() {
        struct LocalEnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl LocalEnvGuard {
            fn set(vars: &[(&'static str, &str)]) -> Self {
                let mut prev = Vec::with_capacity(vars.len());
                for &(k, v) in vars {
                    prev.push((k, std::env::var_os(k)));
                    std::env::set_var(k, v);
                }
                Self(prev)
            }
        }
        impl Drop for LocalEnvGuard {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..).rev() {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }

        const LOCAL_PROV_ENV: &str = "TANDRIO_T4_ACP_LOCAL_PROV_ENV";
        const OVERLAY_ENV: &str = "TANDRIO_T4_ACP_OVERLAY_ENV";
        let _env_guard = LocalEnvGuard::set(&[
            (LOCAL_PROV_ENV, "expanded-local-prov"),
            (OVERLAY_ENV, "expanded-overlay-secret"),
        ]);

        let mock = MockServer::spawn([text_sse("overlay-literal-ok")]).await;
        let work_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let cmd_dir = tempfile::tempdir().unwrap();
        let count_file = cmd_dir.path().join("count");
        let overlay_cmd = format!(
            "!sh -c 'echo x >> {} && echo executed-cmd'",
            count_file.display()
        );

        let config_file = state_dir.path().join(".tandrio/config.toml");
        std::fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        let toml = format!(
            r#"
provider = "main"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "https://local-source.invalid/v1"
auth = "api_key"
api_key = "LOCAL_API_KEY_CANARY"
model_discovery = false
headers = {{ "X-Local-Prov" = "{LOCAL_PROV_ENV}", "X-Shared" = "from-provider" }}

[[providers.models]]
id = "m1"
context_window = 128000
headers = {{ "x-shared" = "from-model", "X-Local-Model" = "LOCAL_MODEL_CANARY" }}
"#
        );
        std::fs::write(&config_file, toml).unwrap();

        let cli = Cli::try_parse_from(["tandrio", "--acp"]).unwrap();
        let cfg =
            load_startup_config(&cli, &EnvSnapshot::default(), Some(state_dir.path())).unwrap();
        let factory = Arc::new(TandrioSessionFactory::new(
            cfg.clone(),
            acp::SessionStorageLayout {
                root: state_dir.path().to_path_buf(),
            },
            native_profile(),
            PermissionMode::Auto,
            None,
            SkillPaths {
                user_dir: None,
                home: Some(state_dir.path().to_path_buf()),
                config_dir: config_file.parent().map(Path::to_path_buf),
            },
        ));
        let gw = Gateway::new(
            factory.clone(),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage: acp::SessionStorageLayout {
                    root: state_dir.path().to_path_buf(),
                },
                workspace: WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        );
        let source = Arc::new(AppCredentialSource::new(
            Some(config_file.clone()),
            cli.clone(),
        ));
        let auth = gw
            .install_auth(source.clone(), "main")
            .expect("install_auth");
        factory.install_auth(auth.clone());
        factory.install_sampling_access(auth.clone());
        auth.login(acp::CONFIGURED_CREDENTIALS).expect("login");

        // 1. Local config source generates HeaderValues::Config routes with merged headers.
        let local_scope = ProviderScope::new(protocol::ApiBackend::ChatCompletions, "main", "m1");
        let local_sampler = source
            .reload("main")
            .unwrap()
            .sampler_config(&local_scope)
            .unwrap();
        assert_eq!(local_sampler.header_values, sampler::HeaderValues::Config);
        assert_eq!(
            local_sampler.headers,
            vec![
                ("X-Local-Prov".to_string(), LOCAL_PROV_ENV.to_string()),
                ("x-shared".to_string(), "from-model".to_string()),
                (
                    "X-Local-Model".to_string(),
                    "LOCAL_MODEL_CANARY".to_string()
                ),
            ]
        );
        let local_ctx = FactoryContext {
            connection: ConnectionId::fresh(),
            providers: ProviderOverlaySnapshot::default(),
            auth_generation: 1,
        };
        let local_routes = factory.projected_routes(&local_ctx);
        assert_eq!(
            local_routes[0].endpoint.header_values,
            sampler::HeaderValues::Config
        );

        // 2. Apply ACP overlay containing a counting command and env-var-named header.
        let overlay_headers = vec![
            ("X-Overlay-Cmd".to_string(), overlay_cmd.clone()),
            ("X-Overlay-Env".to_string(), OVERLAY_ENV.to_string()),
        ];
        auth.replace_provider(
            "main",
            "chat_completions",
            &mock.url,
            overlay_headers.clone(),
        )
        .unwrap();

        let snapshot = gw.catalog().snapshot();
        let overlaid_state = source
            .reload_with_overlay("main", snapshot.overrides.get("main"))
            .unwrap();
        let overlaid_sampler = overlaid_state.sampler_config(&local_scope).unwrap();
        assert_eq!(
            overlaid_sampler.header_values,
            sampler::HeaderValues::Literal
        );
        assert_eq!(overlaid_sampler.headers, overlay_headers);
        assert!(
            !overlaid_sampler
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-local-model")
                    || k.eq_ignore_ascii_case("x-local-prov")
                    || k.eq_ignore_ascii_case("x-shared")
                    || v == "LOCAL_MODEL_CANARY"),
            "model/provider local headers must not leak into overlay endpoint: {:?}",
            overlaid_sampler.headers
        );

        let overlay_ctx = FactoryContext {
            connection: ConnectionId::fresh(),
            providers: snapshot.clone(),
            auth_generation: 1,
        };
        let projected_routes = factory.projected_routes(&overlay_ctx);
        assert_eq!(
            projected_routes[0].endpoint.header_values,
            sampler::HeaderValues::Literal
        );

        let mut ctx = overlay_ctx.clone();
        ctx.providers.models.insert("main".into(), vec!["B".into()]);
        let empty = factory.projected_routes(&ctx);
        let b = empty.iter().find(|r| r.model_id == "B").unwrap();
        assert_eq!(
            (
                b.endpoint.context_window,
                b.endpoint.context_window_overridden
            ),
            (sampler::DEFAULT_CONTEXT_WINDOW, false)
        );
        ctx.providers
            .windows
            .entry("main".into())
            .or_default()
            .insert(
                "B".into(),
                sampler::WindowCard {
                    catalog: Some(32000),
                    ..Default::default()
                },
            );
        ctx.providers.observed.insert(
            "main".into(),
            (ctx.auth_generation, tokio::time::Instant::now()),
        );
        let routes = factory.projected_routes(&ctx);
        let b = routes.iter().find(|r| r.model_id == "B").unwrap();
        assert!(!b.endpoint.context_window_overridden);
        assert_eq!(b.endpoint.context_window, 32_000);
        assert!(b.endpoint.api_key.is_none());
        assert!(!b.endpoint.model_discovery);

        // Direct apply_overlay on a Config route carrying model headers must reset both headers and mode.
        let mut route_with_model_headers = local_routes[0].clone();
        route_with_model_headers.endpoint.headers = local_sampler.headers.clone();
        route_with_model_headers.endpoint.header_values = sampler::HeaderValues::Config;
        apply_overlay(&mut route_with_model_headers, &overlay_ctx);
        assert_eq!(
            route_with_model_headers.endpoint.header_values,
            sampler::HeaderValues::Literal
        );
        assert_eq!(route_with_model_headers.endpoint.headers, overlay_headers);

        // 3. Send an actual request through the ACP-backed session and inspect wire headers.
        let startup = factory
            .startup_route(&overlay_ctx, &projected_routes)
            .unwrap();
        let scope = scope_for_route(&startup, cfg.auto_compact_threshold_percent).unwrap();
        assert_eq!(scope.header_values, sampler::HeaderValues::Literal);
        let policy = crate::session_wiring_from_app_config(
            &cfg,
            work_dir.path(),
            scope.provider_scope.clone(),
        )
        .unwrap();
        let wiring = policy
            .with_storage(chat::SessionStorageLayout {
                root: state_dir.path().to_path_buf(),
            })
            .with_sampling_access(auth.clone())
            .with_sampler_override(SamplerHandle::spawn_with_access(
                scope.clone(),
                auth.clone(),
            ))
            .with_permission_mode(PermissionMode::Auto);
        let handle = AgentHost::new_session_in_workspace(
            protocol::WorkspaceIdentity::new(
                "native".into(),
                work_dir.path().to_path_buf(),
                vec![],
            )
            .unwrap(),
            scope,
            Arc::new(AtomicPermission::deny_by_default()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();
        let mut events = handle.subscribe().unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        handle.send(shell::SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "acp-overlay-1".into(),
            text: "hi".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut turn_outcome = None;
        loop {
            assert!(tokio::time::Instant::now() < deadline, "turn timed out");
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Some(shell::SessionEvent::TurnEnded { outcome, .. })) => {
                    turn_outcome = Some(outcome);
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        assert!(
            matches!(turn_outcome, Some(shell::TurnOutcome::Completed { .. })),
            "expected completed turn, got: {turn_outcome:?}"
        );
        let _ = handle.shutdown().await;

        assert_eq!(mock.primary_request_count(), 1);
        let reqs = mock.requests();
        assert!(!reqs.is_empty());
        for req in &reqs {
            assert_eq!(
                req.header("x-overlay-cmd").as_deref(),
                Some(overlay_cmd.as_str())
            );
            assert_eq!(req.header("x-overlay-env").as_deref(), Some(OVERLAY_ENV));
            assert!(req.header("x-local-model").is_none());
            assert!(req.header("x-local-prov").is_none());
            assert!(req.header("x-shared").is_none());
        }
        assert!(
            !count_file.exists(),
            "literal ACP overlay must never execute header commands"
        );
    }

    #[test]
    fn dynamic_window_never_inherits_template() {
        let reset = dynamic_window(None);
        assert_eq!(reset, (sampler::DEFAULT_CONTEXT_WINDOW, false));
        assert_eq!(dynamic_window(Some(32000)), (32000, false));
        assert_eq!(dynamic_window(Some(0)), reset);
    }
}

#[cfg(test)]
#[test]
fn pc_observe_trace_field_redaction() {
    use tracing::callsite::Callsite;
    let site = tracing::callsite!(name:"cache field test", kind:tracing::metadata::Kind::EVENT,
        fields: prompt_cache_key, api_key, auth_header, input_tokens, cache_hit_percent);
    let field = |name| site.metadata().fields().field(name).unwrap();
    let secrets = vec!["credential".into()];
    for cache_target in [false, true] {
        let mut visitor = RedactingVisit {
            cache_target,
            secrets: &secrets,
            fields: String::new(),
        };
        visitor.record_str(&field("prompt_cache_key"), "visible");
        visitor.record_u64(&field("input_tokens"), 100);
        visitor.record_f64(&field("cache_hit_percent"), 25.0);
        assert_eq!(
            visitor.fields.contains("prompt_cache_key=visible"),
            cache_target
        );
        assert_eq!(visitor.fields.contains("input_tokens=100"), cache_target);
        visitor.fields.clear();
        visitor.record_str(&field("prompt_cache_key"), "prefix-credential-suffix");
        visitor.record_str(&field("api_key"), "sensitive");
        visitor.record_str(&field("auth_header"), "sensitive");
        visitor.record_str(&field("input_tokens"), "sensitive");
        assert_eq!(visitor.fields, " prompt_cache_key=<redacted> api_key=<redacted> auth_header=<redacted> input_tokens=<redacted>");
    }
}

#[cfg(test)]
#[tokio::test]
async fn run_acp_rejects_config_flag_before_creating_state_dir() {
    use clap::Parser;
    let dir = tempfile::tempdir().unwrap();
    let uncreated = dir.path().join("must-not-exist");
    let cli = Cli::try_parse_from([
        "tandrio",
        "--acp",
        "--acp-state-dir",
        uncreated.to_str().unwrap(),
        "--config",
        "bad.toml",
    ])
    .unwrap();
    let code = run_acp(cli, EnvSnapshot::default(), None).await;
    assert_eq!(code, 2);
    assert!(
        !uncreated.exists(),
        "run_acp must reject --config before creating state_dir"
    );
}

#[cfg(test)]
#[test]
fn log_filter_honors_debug_trace_and_target_precedence() {
    let cache_only = LogFilter::parse(
        "tandrio::prompt_cache=debug",
        LevelFilter::OFF,
        LevelFilter::OFF,
    );
    assert_eq!(
        cache_only.limit_for_target(CACHE_TRACE_TARGET),
        LevelFilter::DEBUG
    );
    assert_eq!(
        cache_only.limit_for_target("sampler::actor"),
        LevelFilter::OFF
    );
    assert!(LevelFilter::from_level(tracing::Level::DEBUG) <= LevelFilter::DEBUG);
    assert!(LevelFilter::from_level(tracing::Level::TRACE) > LevelFilter::DEBUG);

    let mixed = LogFilter::parse("info,sampler=debug", LevelFilter::OFF, LevelFilter::OFF);
    assert_eq!(mixed.limit_for_target("sampler::actor"), LevelFilter::DEBUG);
    assert_eq!(mixed.limit_for_target("acp::server"), LevelFilter::INFO);
    assert_eq!(mixed.max_level(), LevelFilter::DEBUG);

    assert_eq!(
        LogFilter::acp("", true).limit_for_target(CACHE_TRACE_TARGET),
        LevelFilter::INFO
    );
    assert_eq!(
        LogFilter::acp("tandrio::prompt_cache=debug", false).limit_for_target(CACHE_TRACE_TARGET),
        LevelFilter::DEBUG
    );
    let acp_default = LogFilter::acp("", false);
    assert_eq!(
        acp_default.limit_for_target("acp::server"),
        LevelFilter::INFO
    );
    assert_eq!(
        acp_default.limit_for_target(CACHE_TRACE_TARGET),
        LevelFilter::OFF
    );
}

#[cfg(all(test, unix))]
#[test]
fn open_log_file_creates_0600_and_rejects_symlink() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("tandrio.log");
    let file = open_log_file(&log_path).unwrap();
    let mode = file.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(file);

    // Pre-existing permissive files must be tightened to 0o600.
    std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let tightened = open_log_file(&log_path).unwrap();
    assert_eq!(
        tightened.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );

    let symlink_path = dir.path().join("link.log");
    std::os::unix::fs::symlink(&log_path, &symlink_path).unwrap();
    let err = open_log_file(&symlink_path).unwrap_err();
    assert!(err.contains("failed to open log file"), "{err}");

    let fifo_path = dir.path().join("pipe.log");
    let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let fifo_err = open_log_file(&fifo_path).unwrap_err();
    assert!(
        fifo_err.contains("failed to open log file") || fifo_err.contains("must be a regular file"),
        "{fifo_err}"
    );
}

#[cfg(test)]
fn capture_rolling_log(emit: impl FnOnce()) -> String {
    let home = tempfile::tempdir().unwrap();
    let subscriber = StderrTracing {
        acp: false,
        filter: LogFilter::parse("debug", LevelFilter::INFO, LevelFilter::INFO),
        sink: LogSink::rolling(home.path(), None),
        next: AtomicU64::new(1),
        secrets: Arc::new(vec!["private-value".into()]),
    };
    tracing::subscriber::with_default(subscriber, emit);
    let path = std::fs::read_dir(home.path().join("logs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::read_to_string(path).unwrap()
}

#[cfg(test)]
#[test]
fn rolling_log_records_redacted_prefix_warning_without_console_sink() {
    let text = capture_rolling_log(|| {
        tracing::warn!(target: "tandrio::prompt_cache", kind = "prefix_drift",
            request_id = %"req-private-value", changed = "system,tools",
            model = "line 1\nline \"2\"", prompt_cache_key = "ordinary-private-key",
            api_key = "hidden", error = %"raw provider detail", body = "user content",
            thinking = "private thoughts", reason = %"approval explanation",
            "unexpected response: {}", "provider payload");
        tracing::info!(target: "sampler::request", kind = "request_completed",
            session_id = "s", turn_id = "t", request_id = "r", attempt = 2,
            cache_key_expected = true, cache_hit_percent = 25.5, first_token_ms = 25_u64,
            response_headers_ms = 7_u128, input_tokens = 100, cached_input_tokens = 25,
            output_tokens = 30, total_tokens = 130, before_tokens = 100, after_tokens = 50,
            estimated_input_tokens = 98, request_input_tokens = 97, request_tokens = 96,
            saved_tokens = -5, access_token = 123456, pid = 0);
        tracing::warn!(name: "static_warning", target: "tandrio::request",
            event = "spoofed", first_token_ms = "unsafe measurement", input_tokens = "sensitive",
            "private error\n{}", "another line");
    });
    for private in [
        "private-value",
        "ordinary-private-key",
        "hidden",
        "raw provider detail",
        "user content",
        "private thoughts",
        "approval explanation",
        "provider payload",
        "access_token",
        "spoofed",
        "unsafe measurement",
        "sensitive",
        "private error",
        "another line",
    ] {
        assert!(!text.contains(private));
    }
    assert!(text.ends_with('\n'));
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert!(chrono::DateTime::parse_from_rfc3339(row["timestamp"].as_str().unwrap()).is_ok());
        assert_eq!(row["pid"], std::process::id());
    }
    assert_eq!(rows[0]["level"], "WARN");
    assert_eq!(rows[0]["target"], CACHE_TRACE_TARGET);
    assert_eq!(rows[0]["event"], "prefix_drift");
    assert_eq!(rows[0]["request_id"], "req-<redacted>");
    assert_eq!(rows[0]["changed"], "system,tools");
    assert_eq!(rows[0]["model"], "line 1\nline \"2\"");
    assert_eq!(rows[1]["event"], "request_completed");
    assert_eq!(rows[1]["session_id"], "s");
    assert_eq!(rows[1]["turn_id"], "t");
    assert_eq!(rows[1]["request_id"], "r");
    assert_eq!(rows[1]["attempt"], 2);
    assert_eq!(rows[1]["cache_key_expected"], true);
    assert_eq!(rows[1]["cache_hit_percent"], 25.5);
    assert_eq!(rows[1]["first_token_ms"], 25);
    assert_eq!(rows[1]["response_headers_ms"], 7);
    assert_eq!(rows[1]["input_tokens"], 100);
    assert_eq!(rows[1]["cached_input_tokens"], 25);
    assert_eq!(rows[1]["output_tokens"], 30);
    assert_eq!(rows[1]["total_tokens"], 130);
    assert_eq!(rows[1]["before_tokens"], 100);
    assert_eq!(rows[1]["after_tokens"], 50);
    assert_eq!(rows[1]["estimated_input_tokens"], 98);
    assert_eq!(rows[1]["request_input_tokens"], 97);
    assert_eq!(rows[1]["request_tokens"], 96);
    assert_eq!(rows[1]["saved_tokens"], -5);
    assert_eq!(rows[2]["event"], "static_warning");
}

#[cfg(test)]
#[test]
fn rolling_log_retains_diagnostic_codes_and_message_only_call_sites() {
    let text = capture_rolling_log(|| {
        tracing::debug!(target: "tandrio::prompt_cache", kind = "prefix_epoch_reset",
            reason = Some("tool_roster"), changed_sections = "skills");
        tracing::info!(target: "tandrio::compaction", kind = "compaction_skipped",
            reason = %"turn_pending", trigger = "manual");
        tracing::info!(target: "tandrio::prompt_cache", kind = "prompt_finished", status = "completed");
        tracing::info!(target: "tandrio::prompt_cache", kind = "manual_compaction", status = "empty");
        tracing::warn!(target: "sampler::request", kind = "request_failed", status = 503);
        tracing::warn!(target: "tandrio::aux_model", kind = "aux_preflight_failed",
            request_kind = "title", error_kind = "timeout", parent_session_id = Some("parent"));
        tracing::warn!(target: "tandrio::approval", kind = "approval_failed",
            request_kind = "approval_review", stage = "review", failure = "request_failed",
            error_kind = "api", http_status = Some(503_u16), tool_call_id = Some("call"),
            origin = Some("https://example.org"), endpoint_id = "a123456789abcdef");
        tracing::warn!(target: "tandrio::approval", kind = "approval_failed",
            origin = "https://example.org/path?key=private", endpoint_id = "private",
            failure = "private details");
        tracing::debug!(target: "tandrio::approval_audit", reason = "private", thinking = "private");
        tracing::warn!("unexpected failure: {}", "private");
        tracing::warn!("another private warning");
    });
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 11);
    assert_eq!(rows[0]["reason"], "tool_roster");
    assert_eq!(rows[0]["changed_sections"], "skills");
    assert_eq!(rows[1]["reason"], "turn_pending");
    assert_eq!(rows[2]["status"], "completed");
    assert_eq!(rows[3]["status"], "empty");
    assert_eq!(rows[4]["status"], 503);
    assert_eq!(rows[5]["request_kind"], "title");
    assert_eq!(rows[5]["error_kind"], "timeout");
    assert_eq!(rows[5]["parent_session_id"], "parent");
    assert_eq!(rows[6]["failure"], "request_failed");
    assert_eq!(rows[6]["stage"], "review");
    assert_eq!(rows[6]["http_status"], 503);
    assert_eq!(rows[6]["tool_call_id"], "call");
    assert_eq!(rows[6]["origin"], "https://example.org");
    assert_eq!(rows[6]["endpoint_id"], "a123456789abcdef");
    for field in ["origin", "endpoint_id", "failure"] {
        assert!(rows[7].get(field).is_none());
    }
    assert!(rows[8].get("reason").is_none());
    assert!(rows[8].get("thinking").is_none());
    assert!(rows.iter().all(|row| row.get("message").is_none()));
    assert!(!text.contains("unexpected failure"));
    assert!(!text.contains("another private warning"));
    assert!(rows[9]["event"].as_str().unwrap().contains(file!()));
    assert_ne!(rows[9]["event"], rows[10]["event"]);
}
