use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::{join_all, BoxFuture, Shared};
use futures::FutureExt;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tools::{RegisteredTool, ToolOrigin};

use crate::adapter::{read_mcp_resource_tool, ResourceToolConfig};
use crate::client::McpClient;
use crate::config::{McpError, McpServerConfig, McpServerRole};
use crate::interaction::{DeclineHandler, McpInteractionHandler};
use crate::resources::ScopedResourceAccess;
use crate::transport::McpMessageTransport;
use crate::workspace_backend::McpRuntimeBinding;
use crate::{
    MAX_CONCURRENT_STARTUPS, MAX_SESSION_SCHEMA_BYTES, MAX_TOOLS_PER_SESSION,
    SESSION_STARTUP_DEADLINE_SECS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpServerStatus {
    Disabled,
    Connecting,
    Ready,
    Failed,
    AuthRequired,
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerInfo {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct McpRuntimeSnapshot {
    pub generation: u64,
    pub statuses: BTreeMap<String, McpServerStatus>,
    pub registrations: Vec<RegisteredTool>,
    pub last_errors: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CatalogVersion {
    notifications: u64,
    manual: u64,
}

// The slot, replacement attempts and shutdown share one cleanup task. Only
// an unconfirmed shutdown retains the old client for a later reap attempt.
type Retirement = Shared<BoxFuture<'static, Result<(), (String, Option<Arc<McpClient>>)>>>;

struct ServerSlot {
    attempt: u64,
    manual_changes: u64,
    refreshed: CatalogVersion,
    status: McpServerStatus,
    role: McpServerRole,
    client: Option<Arc<McpClient>>,
    retiring: Option<Retirement>,
    registrations: Vec<RegisteredTool>,
    last_error: Option<String>,
}

impl ServerSlot {
    fn retire(&mut self) -> Option<Retirement> {
        let client = match self.retiring.take() {
            Some(task) => match task.peek() {
                None => {
                    self.retiring = Some(task.clone());
                    return Some(task);
                }
                Some(Err((_, client))) => client.clone()?,
                Some(Ok(())) => self.client.take()?,
            },
            None => self.client.take()?,
        };
        client.request_shutdown();
        let task = tokio::spawn(async move {
            client
                .shutdown()
                .await
                .map_err(|err| (err.to_string(), Some(client)))
        })
        .map(|result| result.unwrap_or_else(|err| Err((err.to_string(), None))))
        .boxed()
        .shared();
        self.retiring = Some(task.clone());
        Some(task)
    }

    // Check the current client's counter on demand. A background watch task
    // holding the runtime alive would also keep its own sender alive.
    fn pending_refresh(&self) -> Option<(&Arc<McpClient>, CatalogVersion)> {
        if self.status != McpServerStatus::Ready {
            return None;
        }
        let client = self.client.as_ref()?;
        let version = CatalogVersion {
            notifications: client.list_changed_generation(),
            manual: self.manual_changes,
        };
        (version != self.refreshed).then_some((client, version))
    }
}

struct RuntimeState {
    generation: u64,
    next_attempt: u64,
    servers: BTreeMap<String, ServerSlot>,
}

struct Inner {
    cwd: PathBuf,
    configs: BTreeMap<String, McpServerConfig>,
    session_id: String,
    injected: BTreeMap<String, Arc<dyn McpMessageTransport>>,
    lifetime: CancellationToken,
    interaction: Mutex<Arc<dyn McpInteractionHandler>>,
    concurrency: usize,
    startup_deadline: Duration,
    state: Mutex<RuntimeState>,
    refresh_dirty_count: AtomicU64,
}

#[derive(Clone)]
pub struct McpRuntime {
    inner: Arc<Inner>,
}

impl McpRuntime {
    pub fn new(configs: BTreeMap<String, McpServerConfig>, cwd: PathBuf) -> Self {
        Self::with_startup_limits(
            configs,
            cwd,
            MAX_CONCURRENT_STARTUPS,
            Duration::from_secs(SESSION_STARTUP_DEADLINE_SECS),
        )
    }

    pub fn with_startup_limits(
        configs: BTreeMap<String, McpServerConfig>,
        cwd: PathBuf,
        concurrency: usize,
        startup_deadline: Duration,
    ) -> Self {
        Self::assemble(
            configs,
            cwd,
            concurrency,
            startup_deadline,
            "session".into(),
            BTreeMap::new(),
        )
    }

    fn assemble(
        configs: BTreeMap<String, McpServerConfig>,
        cwd: PathBuf,
        concurrency: usize,
        startup_deadline: Duration,
        session_id: String,
        injected: BTreeMap<String, Arc<dyn McpMessageTransport>>,
    ) -> Self {
        let mut servers = BTreeMap::new();
        for (name, config) in &configs {
            servers.insert(
                name.clone(),
                ServerSlot {
                    attempt: 0,
                    manual_changes: 0,
                    refreshed: CatalogVersion::default(),
                    status: if config.enabled {
                        McpServerStatus::Stopped
                    } else {
                        McpServerStatus::Disabled
                    },
                    role: config.role,
                    client: None,
                    retiring: None,
                    registrations: Vec::new(),
                    last_error: None,
                },
            );
        }
        Self {
            inner: Arc::new(Inner {
                cwd,
                configs,
                session_id,
                injected,
                lifetime: CancellationToken::new(),
                interaction: Mutex::new(Arc::new(DeclineHandler)),
                concurrency: concurrency.max(1),
                startup_deadline,
                state: Mutex::new(RuntimeState {
                    generation: 0,
                    next_attempt: 0,
                    servers,
                }),
                refresh_dirty_count: AtomicU64::new(0),
            }),
        }
    }

    pub fn from_bindings(
        session_id: impl Into<String>,
        bindings: Vec<McpRuntimeBinding>,
        cwd: PathBuf,
    ) -> Self {
        let mut configs = BTreeMap::new();
        let mut injected = BTreeMap::new();
        for binding in bindings {
            let mut config = binding.config;
            config.role = binding.role;
            if let Some(transport) = binding.transport {
                injected.insert(config.name.clone(), transport);
            }
            configs.insert(config.name.clone(), config);
        }
        Self::assemble(
            configs,
            cwd,
            MAX_CONCURRENT_STARTUPS,
            Duration::from_secs(SESSION_STARTUP_DEADLINE_SECS),
            session_id.into(),
            injected,
        )
    }

    pub fn set_interaction(&self, handler: Arc<dyn McpInteractionHandler>) {
        *self
            .inner
            .interaction
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = handler;
    }

    fn interaction(&self) -> Arc<dyn McpInteractionHandler> {
        Arc::clone(
            &self
                .inner
                .interaction
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        )
    }

    pub fn connected_client(&self, name: &str) -> Option<Arc<McpClient>> {
        self.inner
            .lock_state()
            .servers
            .get(name)
            .and_then(|slot| slot.client.clone())
    }

    pub fn model_tools(&self) -> Vec<RegisteredTool> {
        let state = self.inner.lock_state();
        let mut tools = collect_registrations(&state.servers);
        let has_model = state.servers.values().any(|slot| {
            slot.role == McpServerRole::ModelTools && slot.status == McpServerStatus::Ready
        });
        if !has_model {
            return tools;
        }
        let roles = {
            let map: BTreeMap<String, McpServerRole> = state
                .servers
                .iter()
                .map(|(name, slot)| (name.clone(), slot.role))
                .collect();
            Arc::new(move |server: &str| {
                map.get(server)
                    .copied()
                    .unwrap_or(McpServerRole::WorkspaceHelper)
            }) as Arc<dyn Fn(&str) -> McpServerRole + Send + Sync>
        };
        let mut servers = BTreeMap::new();
        for (name, slot) in &state.servers {
            if let Some(client) = &slot.client {
                servers.insert(name.clone(), (slot.role, client.message_transport()));
            }
        }
        let access = Arc::new(ScopedResourceAccess {
            session_id: self.inner.session_id.clone(),
            servers,
        });
        let tool = read_mcp_resource_tool(ResourceToolConfig {
            access,
            role_of: roles,
            permit: Arc::new(|_server, _uri| true),
        });
        if tools
            .iter()
            .any(|existing| existing.tool.id() == tool.tool.id())
        {
            return tools;
        }
        tools.push(tool);
        tools
    }

    pub fn snapshot(&self) -> McpRuntimeSnapshot {
        let state = self.inner.lock_state();
        let registrations = collect_registrations(&state.servers);
        McpRuntimeSnapshot {
            generation: state.generation,
            statuses: state
                .servers
                .iter()
                .map(|(name, slot)| (name.clone(), slot.status))
                .collect(),
            registrations,
            last_errors: state
                .servers
                .iter()
                .filter_map(|(name, slot)| {
                    slot.last_error
                        .as_ref()
                        .map(|error| (name.clone(), error.clone()))
                })
                .collect(),
        }
    }

    pub fn status_list(&self) -> Vec<McpServerInfo> {
        self.snapshot().server_info()
    }

    pub fn is_dirty(&self) -> bool {
        self.inner
            .lock_state()
            .servers
            .values()
            .any(|slot| slot.pending_refresh().is_some())
    }

    pub fn refresh_dirty_count(&self) -> u64 {
        self.inner.refresh_dirty_count.load(Ordering::SeqCst)
    }

    pub fn child_pids(&self) -> Vec<u32> {
        self.inner
            .lock_state()
            .servers
            .values()
            .filter_map(|slot| {
                slot.client
                    .as_ref()
                    .map(|client| client.child_pid())
                    .filter(|pid| *pid != 0)
            })
            .collect()
    }

    pub fn has_enabled_servers(&self) -> bool {
        self.inner.configs.values().any(|config| config.enabled)
    }

    pub fn mark_connecting(&self, server: Option<&str>) {
        let mut state = self.inner.lock_state();
        let names: Vec<String> = match server {
            Some(name) => self
                .inner
                .configs
                .get(name)
                .filter(|config| config.enabled)
                .map(|_| vec![name.to_string()])
                .unwrap_or_default(),
            None => self
                .inner
                .configs
                .iter()
                .filter(|(_, config)| config.enabled)
                .map(|(name, _)| name.clone())
                .collect(),
        };
        for name in names {
            if let Some(slot) = state.servers.get_mut(&name) {
                if slot.status != McpServerStatus::Disabled {
                    slot.status = McpServerStatus::Connecting;
                    slot.last_error = None;
                }
            }
        }
    }

    pub fn mark_dirty(&self, server: &str) {
        if let Some(slot) = self.inner.lock_state().servers.get_mut(server) {
            if slot.status == McpServerStatus::Ready {
                slot.manual_changes = slot.manual_changes.saturating_add(1);
            }
        }
    }

    async fn wait_for_retirement(
        &self,
        tasks: Vec<Retirement>,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<(), McpError> {
        if tasks.is_empty() {
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            _ = self.inner.lifetime.cancelled() => Err(McpError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(McpError::Timeout),
            result = finish_retirement(tasks) => result,
        }
    }

    pub async fn initialize(&self, cancel: CancellationToken) -> Result<(), McpError> {
        let enabled: Vec<McpServerConfig> = self
            .inner
            .configs
            .values()
            .filter(|config| config.enabled)
            .cloned()
            .collect();
        if enabled.is_empty() {
            return Ok(());
        }

        let deadline = tokio::time::Instant::now() + self.inner.startup_deadline;
        let (attempt, old) = self
            .inner
            .begin_connect(enabled.iter().map(|c| c.name.as_str()));
        if let Err(err) = self.wait_for_retirement(old, &cancel, deadline).await {
            if matches!(err, McpError::Cancelled) {
                return Err(err);
            }
            let mut state = self.inner.lock_state();
            for config in &enabled {
                if attempt.owns(&state, &config.name) {
                    fail_slot(&mut state, &config.name, &err);
                }
            }
            return Ok(());
        }
        let semaphore = Arc::new(Semaphore::new(self.inner.concurrency));
        let mut joins = JoinSet::new();
        for config in enabled {
            let permit = Arc::clone(&semaphore);
            let cwd = self.inner.cwd.clone();
            // Closing a failed client cancels its own token. Only the parent
            // token signals runtime shutdown and may suppress the startup error.
            let lifetime = self.inner.lifetime.clone();
            let cancel = cancel.clone();
            let session_id = self.inner.session_id.clone();
            let injected = self.inner.injected.get(&config.name).cloned();
            let handler = self.interaction();
            joins.spawn(async move {
                let _permit = permit.acquire_owned().await.ok();
                let name = config.name.clone();
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(McpError::Cancelled),
                    _ = lifetime.cancelled() => Err(McpError::Cancelled),
                    _ = tokio::time::sleep_until(deadline) => Err(McpError::Timeout),
                    result = connect_configured(config, cwd, lifetime.child_token(), &session_id, injected, handler) => result,
                };
                (name, result)
            });
        }

        let mut outcomes = Vec::new();
        while let Some(joined) = joins.join_next().await {
            if let Ok(outcome) = joined {
                outcomes.push(outcome);
            }
        }
        let mut late = Vec::new();
        {
            let mut state = self.inner.lock_state();
            let cancelled = cancel.is_cancelled() || self.inner.lifetime.is_cancelled();
            let mut connected = BTreeSet::new();
            for (name, result) in outcomes {
                if cancelled || !attempt.owns(&state, &name) {
                    if let Ok(client) = result {
                        late.push(client);
                    }
                    continue;
                }
                match result {
                    Ok(client) => match client.registrations() {
                        Ok(registrations) => {
                            set_ready(&mut state, &name, client, registrations);
                            connected.insert(name);
                        }
                        Err(err) => {
                            late.push(client);
                            fail_slot(&mut state, &name, &err);
                        }
                    },
                    Err(err) => fail_slot(&mut state, &name, &err),
                }
            }
            if !connected.is_empty() {
                late.extend(commit_catalog_changes(&mut state, &connected));
            }
        }
        drop(attempt);
        close_clients(&late).await?;
        if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
            Err(McpError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub async fn refresh_dirty(&self) -> Result<(), McpError> {
        self.refresh_dirty_with_cancel(self.inner.lifetime.child_token())
            .await
    }

    pub async fn refresh_dirty_with_cancel(
        &self,
        cancel: CancellationToken,
    ) -> Result<(), McpError> {
        if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let pending: Vec<_> = self
            .inner
            .lock_state()
            .servers
            .iter()
            .filter_map(|(name, slot)| {
                let (client, version) = slot.pending_refresh()?;
                Some((name.clone(), Arc::clone(client), version))
            })
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        self.inner
            .refresh_dirty_count
            .fetch_add(1, Ordering::SeqCst);

        // Only a fully completed refresh can acknowledge the versions we saw.
        // Cancellation leaves all invalidations pending, including newer ones.
        let mut outcomes = Vec::with_capacity(pending.len());
        for (name, client, version) in pending {
            let result = tokio::select! {
                biased;
                _ = self.inner.lifetime.cancelled() => return Err(McpError::Cancelled),
                _ = cancel.cancelled() => return Err(McpError::Cancelled),
                result = client.prepare_refresh(&cancel) => result,
            };
            if matches!(result, Err(McpError::Cancelled)) {
                return Err(McpError::Cancelled);
            }
            outcomes.push((name, client, version, result));
        }

        let mut late = Vec::new();
        {
            let mut state = self.inner.lock_state();
            if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
                return Err(McpError::Cancelled);
            }
            let mut touched = BTreeSet::new();
            let mut catalogs = Vec::new();
            for (name, client, version, result) in outcomes {
                let Some(slot) = state.servers.get_mut(&name) else {
                    continue;
                };
                // A reconnect or a newer refresh may have won while tools/list was in flight.
                if slot.status != McpServerStatus::Ready
                    || (slot.refreshed.notifications >= version.notifications
                        && slot.refreshed.manual >= version.manual)
                    || !slot
                        .client
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &client))
                {
                    continue;
                }
                match result {
                    Ok((catalog, registrations)) => {
                        slot.registrations = registrations;
                        slot.last_error = ready_last_error(&catalog.diagnostics);
                        slot.refreshed = version;
                        catalogs.push((name.clone(), catalog));
                    }
                    Err(err) => {
                        fail_slot(&mut state, &name, &err);
                        late.push(client);
                    }
                }
                touched.insert(name);
            }
            if !touched.is_empty() {
                late.extend(commit_catalog_changes(&mut state, &touched));
            }
            // Use the same slot as reconnect. Its key can differ from the
            // client's tool namespace, and catalog limits may have evicted it.
            for (name, catalog) in catalogs {
                if let Some(client) = &state.servers[&name].client {
                    client.store_catalog(catalog);
                }
            }
        }
        close_clients(&late).await?;
        Ok(())
    }

    pub async fn reconnect(&self, server: &str, cancel: CancellationToken) -> Result<(), McpError> {
        let config = self
            .inner
            .configs
            .get(server)
            .cloned()
            .ok_or_else(|| McpError::Config(format!("unknown MCP server '{server}'")))?;
        if !config.enabled {
            return Err(McpError::Config(format!("server '{server}' is disabled")));
        }
        let deadline = tokio::time::Instant::now() + self.inner.startup_deadline;
        let (attempt, old) = self.inner.begin_connect([server]);
        let connect_lifetime = self.inner.lifetime.child_token();
        let result = match self.wait_for_retirement(old, &cancel, deadline).await {
            Err(err) => Err(err),
            Ok(()) => tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    connect_lifetime.cancel();
                    Err(McpError::Cancelled)
                }
                _ = self.inner.lifetime.cancelled() => {
                    connect_lifetime.cancel();
                    Err(McpError::Cancelled)
                }
                // Explicit reconnect keeps the configured per-server handshake budget.
                result = connect_configured(
                    config,
                    self.inner.cwd.clone(),
                    connect_lifetime.clone(),
                    &self.inner.session_id,
                    self.inner.injected.get(server).cloned(),
                    self.interaction(),
                ) => result,
            },
        };
        let mut late = Vec::new();
        let outcome = {
            let mut state = self.inner.lock_state();
            let current = attempt.owns(&state, server);
            if !current || cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
                if let Ok(client) = result {
                    late.push(client);
                }
                if current {
                    fail_slot(&mut state, server, &McpError::Cancelled);
                    state.generation = state.generation.saturating_add(1);
                }
                Err(McpError::Cancelled)
            } else {
                let ready = result.and_then(|client| match client.registrations() {
                    Ok(registrations) => Ok((client, registrations)),
                    Err(err) => {
                        late.push(client);
                        Err(err)
                    }
                });
                match ready {
                    Ok((client, registrations)) => {
                        set_ready(&mut state, server, client, registrations);
                        late.extend(commit_catalog_changes(
                            &mut state,
                            &BTreeSet::from([server.to_owned()]),
                        ));
                        if state.servers[server].status != McpServerStatus::Ready {
                            Err(McpError::CatalogLimit(format!(
                                "server '{server}' excluded by session catalog limits"
                            )))
                        } else {
                            Ok(())
                        }
                    }
                    Err(err) => {
                        fail_slot(&mut state, server, &err);
                        state.generation = state.generation.saturating_add(1);
                        Err(err)
                    }
                }
            }
        };
        drop(attempt);
        close_clients(&late).await?;
        outcome
    }

    pub async fn shutdown(&self) -> Result<(), McpError> {
        let tasks = {
            let mut state = self.inner.lock_state();
            let mut tasks = Vec::new();
            let mut removed = false;
            for slot in state.servers.values_mut() {
                tasks.extend(slot.retire());
                removed |= !slot.registrations.is_empty();
                slot.registrations.clear();
                if slot.status != McpServerStatus::Disabled {
                    slot.status = McpServerStatus::Stopped;
                }
            }
            if removed {
                state.generation = state.generation.saturating_add(1);
            }
            tasks
        };
        self.inner.lifetime.cancel();
        finish_retirement(tasks).await
    }
}

// Only the attempt that put a slot into Connecting may publish its outcome
// or undo that transition when its future is dropped.
struct ConnectionAttempt<'a> {
    inner: &'a Inner,
    id: u64,
}

impl ConnectionAttempt<'_> {
    fn owns(&self, state: &RuntimeState, name: &str) -> bool {
        state.servers.get(name).is_some_and(|slot| {
            slot.attempt == self.id && slot.status == McpServerStatus::Connecting
        })
    }
}

impl Drop for ConnectionAttempt<'_> {
    fn drop(&mut self) {
        let mut state = self.inner.lock_state();
        // Abandoning an unfinished future clears its in-progress state only.
        // A new generation must correspond to a completed catalog decision.
        for slot in state.servers.values_mut() {
            if slot.attempt == self.id && slot.status == McpServerStatus::Connecting {
                slot.status = McpServerStatus::Stopped;
            }
        }
    }
}

impl Inner {
    fn begin_connect<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> (ConnectionAttempt<'_>, Vec<Retirement>) {
        let mut state = self.lock_state();
        state.next_attempt = state.next_attempt.wrapping_add(1);
        let id = state.next_attempt;
        let mut old = Vec::new();
        let mut removed = false;
        for name in names {
            if let Some(slot) = state.servers.get_mut(name) {
                slot.attempt = id;
                slot.status = McpServerStatus::Connecting;
                slot.last_error = None;
                removed |= !slot.registrations.is_empty();
                slot.registrations.clear();
                old.extend(slot.retire());
            }
        }
        // Removal is itself a catalog change, even if this future is dropped.
        if removed {
            state.generation = state.generation.saturating_add(1);
        }
        (ConnectionAttempt { inner: self, id }, old)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        // A receive-channel failure is a real transport failure, even if no
        // subsequent tool call has yet surfaced it. Never publish a stale Ready
        // catalog after the rmcp service has stopped accepting messages.
        let mut failed = false;
        for slot in state.servers.values_mut() {
            if slot.status == McpServerStatus::Ready
                && slot
                    .client
                    .as_ref()
                    .is_some_and(|client| client.is_transport_closed())
            {
                slot.status = McpServerStatus::Failed;
                slot.registrations.clear();
                slot.last_error = Some("MCP transport closed; explicit reconnect required".into());
                failed = true;
            }
        }
        if failed {
            state.generation = state.generation.saturating_add(1);
        }
        state
    }
}

impl McpRuntimeSnapshot {
    pub fn server_info(&self) -> Vec<McpServerInfo> {
        self.statuses
            .iter()
            .map(|(name, status)| {
                let tool_count = self
                    .registrations
                    .iter()
                    .filter(|registered| match &registered.origin {
                        ToolOrigin::Mcp { server, .. } => server == name,
                        _ => false,
                    })
                    .count();
                McpServerInfo {
                    name: name.clone(),
                    status: *status,
                    tool_count,
                    last_error: self.last_errors.get(name).cloned(),
                }
            })
            .collect()
    }
}

fn set_ready(
    state: &mut RuntimeState,
    name: &str,
    client: Arc<McpClient>,
    registrations: Vec<RegisteredTool>,
) {
    let diagnostics = client.catalog_diagnostics();
    let role = client.role();
    let slot = state
        .servers
        .get_mut(name)
        .expect("connection attempt owns a configured server");
    slot.refreshed = CatalogVersion::default();
    slot.manual_changes = 0;
    slot.role = role;
    slot.status = McpServerStatus::Ready;
    slot.retiring = None;
    slot.client = Some(client);
    slot.registrations = registrations;
    slot.last_error = ready_last_error(&diagnostics);
}

fn ready_last_error(diagnostics: &[String]) -> Option<String> {
    if diagnostics.is_empty() {
        None
    } else {
        Some(redact_status_error(&diagnostics.join("; ")))
    }
}

fn fail_slot(state: &mut RuntimeState, name: &str, err: &McpError) {
    let status = status_from_error(err);
    if let Some(slot) = state.servers.get_mut(name) {
        slot.status = status;
        slot.registrations.clear();
        slot.client = None;
        slot.last_error = Some(redact_status_error(&err.to_string()));
    }
}

pub fn redact_status_error(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        out.push_str(&rest[..scheme]);
        let after = &rest[scheme..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(after.len());
        let url = &after[..end];
        let (base_part, has_query) = match url.find('?') {
            Some(query) => (&url[..query], true),
            None => (url, false),
        };
        let authority_end = base_part[3..]
            .find(['/', '#'])
            .map_or(base_part.len(), |i| i + 3);
        if let Some(at) = base_part[3..authority_end].rfind('@') {
            out.push_str("://[REDACTED]");
            out.push_str(&base_part[3 + at..]);
        } else {
            out.push_str(base_part);
        }
        if has_query {
            out.push_str("?…");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    const MAX: usize = crate::MAX_SUMMARY_BYTES;
    if out.len() > MAX {
        let mut end = MAX;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

fn status_from_error(err: &McpError) -> McpServerStatus {
    match err {
        McpError::AuthRequired(_) => McpServerStatus::AuthRequired,
        McpError::Cancelled => McpServerStatus::Stopped,
        _ => McpServerStatus::Failed,
    }
}

fn registration_schema_bytes(registered: &RegisteredTool) -> usize {
    let spec = registered.tool.definition();
    spec.description.len()
        + serde_json::to_vec(&spec.parameters)
            .map(|bytes| bytes.len())
            .unwrap_or(0)
}

fn commit_catalog_changes(
    state: &mut RuntimeState,
    touched: &BTreeSet<String>,
) -> Vec<Arc<McpClient>> {
    state.generation = state.generation.saturating_add(1);
    // Reserve capacity for unaffected servers before checking changed catalogs.
    let mut total_tools = 0usize;
    let mut total_bytes = 0usize;
    for (name, slot) in &state.servers {
        if touched.contains(name)
            || slot.status != McpServerStatus::Ready
            || slot.role != McpServerRole::ModelTools
        {
            continue;
        }
        total_tools = total_tools.saturating_add(slot.registrations.len());
        total_bytes = total_bytes.saturating_add(
            slot.registrations
                .iter()
                .map(registration_schema_bytes)
                .sum::<usize>(),
        );
    }
    let mut rejected = Vec::new();
    for name in touched {
        let slot = &state.servers[name];
        if slot.status != McpServerStatus::Ready || slot.role != McpServerRole::ModelTools {
            continue;
        }
        let server_bytes = slot
            .registrations
            .iter()
            .map(registration_schema_bytes)
            .sum::<usize>();
        if total_tools.saturating_add(slot.registrations.len()) > MAX_TOOLS_PER_SESSION
            || total_bytes.saturating_add(server_bytes) > MAX_SESSION_SCHEMA_BYTES
        {
            rejected.push(name.clone());
            continue;
        }
        total_tools += slot.registrations.len();
        total_bytes += server_bytes;
    }
    let mut late = Vec::new();
    for name in rejected {
        let err = McpError::CatalogLimit(format!(
            "accepting server '{name}' would exceed session catalog limits ({MAX_TOOLS_PER_SESSION} tools or {MAX_SESSION_SCHEMA_BYTES} bytes)"
        ));
        if let Some(slot) = state.servers.get_mut(&name) {
            if let Some(client) = slot.client.take() {
                late.push(client);
            }
        }
        fail_slot(state, &name, &err);
    }
    late
}

fn collect_registrations(servers: &BTreeMap<String, ServerSlot>) -> Vec<RegisteredTool> {
    servers
        .values()
        .filter(|slot| {
            slot.status == McpServerStatus::Ready && slot.role == McpServerRole::ModelTools
        })
        .flat_map(|slot| slot.registrations.iter().cloned())
        .collect()
}

async fn connect_configured(
    config: McpServerConfig,
    cwd: PathBuf,
    lifetime: CancellationToken,
    session_id: &str,
    injected: Option<Arc<dyn McpMessageTransport>>,
    handler: Arc<dyn McpInteractionHandler>,
) -> Result<Arc<McpClient>, McpError> {
    if let Some(transport) = injected {
        McpClient::connect_injected_with_handler(config, transport, lifetime, session_id, handler)
            .await
    } else {
        McpClient::connect_scoped_with_handler(config, cwd, lifetime, session_id, handler).await
    }
}

async fn close_clients(clients: &[Arc<McpClient>]) -> Result<(), McpError> {
    // Wait for every client even if one fails.
    join_all(clients.iter().map(|client| client.shutdown()))
        .await
        .into_iter()
        .collect()
}

async fn finish_retirement(tasks: Vec<Retirement>) -> Result<(), McpError> {
    join_all(tasks)
        .await
        .into_iter()
        .try_for_each(|result| result.map_err(|(message, _)| McpError::Transport(message)))
}
