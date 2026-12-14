use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

struct ServerSlot {
    status: McpServerStatus,
    role: McpServerRole,
    client: Option<Arc<McpClient>>,
    registrations: Vec<RegisteredTool>,
    last_error: Option<String>,
}

struct RuntimeState {
    generation: u64,
    epoch: u64,
    dirty: BTreeSet<String>,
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
                    status: if config.enabled {
                        McpServerStatus::Stopped
                    } else {
                        McpServerStatus::Disabled
                    },
                    role: config.role,
                    client: None,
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
                    epoch: 1,
                    dirty: BTreeSet::new(),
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
        !self.inner.lock_state().dirty.is_empty()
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
        self.inner.mark_dirty(server);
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

        let epoch = {
            let mut state = self.inner.lock_state();
            for config in &enabled {
                if let Some(slot) = state.servers.get_mut(&config.name) {
                    slot.status = McpServerStatus::Connecting;
                }
            }
            state.epoch
        };

        let init_cancel = cancel.child_token();
        if self.inner.lifetime.is_cancelled() || cancel.is_cancelled() {
            init_cancel.cancel();
        }
        let deadline_cancel = init_cancel.clone();
        let lifetime = self.inner.lifetime.clone();
        let startup_deadline = self.inner.startup_deadline;
        let watchdog = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = lifetime.cancelled() => deadline_cancel.cancel(),
                _ = tokio::time::sleep(startup_deadline) => deadline_cancel.cancel(),
                _ = deadline_cancel.cancelled() => {}
            }
        });

        let semaphore = Arc::new(Semaphore::new(self.inner.concurrency));
        let mut joins = JoinSet::new();
        for config in enabled {
            let permit = Arc::clone(&semaphore);
            let cwd = self.inner.cwd.clone();
            let lifetime = self.inner.lifetime.child_token();
            let init_cancel = init_cancel.clone();
            let session_id = self.inner.session_id.clone();
            let injected = self.inner.injected.get(&config.name).cloned();
            let handler = self.interaction();
            joins.spawn(async move {
                let _permit = permit.acquire_owned().await.ok();
                if init_cancel.is_cancelled() || lifetime.is_cancelled() {
                    lifetime.cancel();
                    return (
                        config.name,
                        Err(connect_abort_error(&init_cancel, &lifetime)),
                    );
                }
                let name = config.name.clone();
                let result = tokio::select! {
                    biased;
                    _ = init_cancel.cancelled() => {
                        lifetime.cancel();
                        Err(connect_abort_error(&init_cancel, &lifetime))
                    }
                    _ = lifetime.cancelled() => Err(McpError::Cancelled),
                    result = connect_configured(config, cwd, lifetime.clone(), &session_id, injected, handler) => result,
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
        watchdog.abort();

        let mut late = Vec::new();
        let mut watch = Vec::new();
        {
            let mut state = self.inner.lock_state();
            if state.epoch != epoch || self.inner.lifetime.is_cancelled() {
                for (_, result) in outcomes {
                    if let Ok(client) = result {
                        late.push(client);
                    }
                }
                for slot in state.servers.values_mut() {
                    if slot.status == McpServerStatus::Connecting {
                        slot.status = McpServerStatus::Stopped;
                    }
                }
            } else {
                let user_cancelled = cancel.is_cancelled() || self.inner.lifetime.is_cancelled();
                let mut connected = Vec::new();
                for (name, result) in outcomes {
                    match result {
                        Ok(client) => {
                            if user_cancelled {
                                late.push(client);
                                set_status(&mut state, &name, McpServerStatus::Stopped, Vec::new());
                                continue;
                            }
                            match client.registrations() {
                                Ok(registrations) => {
                                    set_ready(
                                        &mut state,
                                        name.clone(),
                                        client.clone(),
                                        registrations,
                                    );
                                    connected.push((name, client));
                                }
                                Err(err) => {
                                    late.push(client);
                                    fail_slot(&mut state, &name, &err);
                                }
                            }
                        }
                        Err(err) => {
                            if user_cancelled {
                                set_status(&mut state, &name, McpServerStatus::Stopped, Vec::new());
                            } else {
                                // Session deadline aborts in-flight handshakes by dropping
                                // the connect future; rmcp reports that as Cancelled.
                                let err = match err {
                                    McpError::Cancelled => McpError::Timeout,
                                    other => other,
                                };
                                fail_slot(&mut state, &name, &err);
                            }
                        }
                    }
                }
                late.extend(apply_session_catalog_limits(&mut state, &BTreeSet::new()));
                for (name, client) in connected {
                    if state
                        .servers
                        .get(&name)
                        .is_some_and(|slot| slot.status == McpServerStatus::Ready)
                    {
                        watch.push((name, client));
                    }
                }
                if state
                    .servers
                    .values()
                    .any(|slot| slot.status == McpServerStatus::Ready)
                {
                    state.generation = state.generation.saturating_add(1);
                }
            }
        }
        for (name, client) in watch {
            watch_list_changed(&self.inner, &name, &client);
        }
        close_late(late).await;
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
        let (dirty, epoch) = {
            let state = self.inner.lock_state();
            (state.dirty.iter().cloned().collect::<Vec<_>>(), state.epoch)
        };
        if dirty.is_empty() {
            return Ok(());
        }
        self.inner
            .refresh_dirty_count
            .fetch_add(1, Ordering::SeqCst);

        let mut pending = Vec::new();
        let mut stale_dirty = Vec::new();
        {
            let state = self.inner.lock_state();
            for name in &dirty {
                if let Some(client) = state.servers.get(name).and_then(|slot| slot.client.clone()) {
                    pending.push((name.clone(), client.list_changed_generation(), client));
                } else {
                    stale_dirty.push(name.clone());
                }
            }
        }

        let mut succeeded = Vec::new();
        let mut failed = Vec::new();
        let mut cancelled = false;
        let mut still_dirty = BTreeSet::new();
        for (name, start_gen, client) in pending {
            if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
                cancelled = true;
                still_dirty.insert(name);
                continue;
            }
            match client.refresh_tools_with_cancel(&cancel).await {
                Ok(registrations) => succeeded.push((
                    name,
                    registrations,
                    client.catalog_diagnostics(),
                    start_gen,
                    client,
                )),
                Err(McpError::Cancelled) => {
                    cancelled = true;
                    still_dirty.insert(name);
                }
                Err(err) => failed.push((name, err, client)),
            }
        }

        let mut late = Vec::new();
        {
            let mut state = self.inner.lock_state();
            let stale_epoch = state.epoch != epoch || self.inner.lifetime.is_cancelled();
            if stale_epoch {
                for (_, _, _, _, client) in succeeded {
                    late.push(client);
                }
                for (_, _, client) in failed {
                    late.push(client);
                }
            } else if cancelled {
                for (name, _, _, _, _) in &succeeded {
                    state.dirty.insert(name.clone());
                }
                for (name, _, _) in &failed {
                    state.dirty.insert(name.clone());
                }
                for name in still_dirty {
                    state.dirty.insert(name);
                }
                for name in stale_dirty {
                    state.dirty.remove(&name);
                }
            } else {
                let mut touched = BTreeSet::new();
                for (name, registrations, diagnostics, start_gen, client) in succeeded {
                    touched.insert(name.clone());
                    if let Some(slot) = state.servers.get_mut(&name) {
                        slot.registrations = registrations;
                        slot.status = McpServerStatus::Ready;
                        slot.last_error = ready_last_error(&diagnostics);
                    }
                    if !still_dirty.contains(&name) && client.list_changed_generation() <= start_gen
                    {
                        state.dirty.remove(&name);
                    }
                }
                for (name, err, client) in failed {
                    touched.insert(name.clone());
                    fail_slot(&mut state, &name, &err);
                    late.push(client);
                }
                for name in stale_dirty {
                    state.dirty.remove(&name);
                }
                let protected = state
                    .servers
                    .iter()
                    .filter(|(name, slot)| {
                        slot.status == McpServerStatus::Ready && !touched.contains(*name)
                    })
                    .map(|(name, _)| name.clone())
                    .collect();
                late.extend(apply_session_catalog_limits(&mut state, &protected));
                for name in still_dirty {
                    state.dirty.insert(name);
                }
                state.generation = state.generation.saturating_add(1);
            }
        }
        close_late(late).await;
        if cancelled {
            Err(McpError::Cancelled)
        } else {
            Ok(())
        }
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
        let (old, epoch) = {
            let mut state = self.inner.lock_state();
            let epoch = state.epoch;
            let old = if let Some(slot) = state.servers.get_mut(server) {
                slot.status = McpServerStatus::Connecting;
                slot.registrations.clear();
                slot.client.take()
            } else {
                None
            };
            (old, epoch)
        };
        if let Some(old) = old {
            let _ = old.shutdown().await;
        }
        let connect_lifetime = self.inner.lifetime.child_token();
        let abort_connect = connect_lifetime.clone();
        let op_cancel = cancel.clone();
        let watchdog = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = op_cancel.cancelled() => abort_connect.cancel(),
                _ = abort_connect.cancelled() => {}
            }
        });
        if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
            connect_lifetime.cancel();
            watchdog.abort();
            self.fail(server, &McpError::Cancelled);
            return Err(McpError::Cancelled);
        }
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                connect_lifetime.cancel();
                Err(McpError::Cancelled)
            }
            _ = self.inner.lifetime.cancelled() => {
                connect_lifetime.cancel();
                Err(McpError::Cancelled)
            }
            result = connect_configured(
                config,
                self.inner.cwd.clone(),
                connect_lifetime.clone(),
                &self.inner.session_id,
                self.inner.injected.get(server).cloned(),
                self.interaction(),
            ) => result,
        };
        watchdog.abort();
        if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
            if let Ok(client) = result {
                let _ = client.shutdown().await;
            }
            self.fail(server, &McpError::Cancelled);
            return Err(McpError::Cancelled);
        }
        match result {
            Ok(client) => match client.registrations() {
                Ok(registrations) => {
                    let mut stale = false;
                    let (late, excluded) = {
                        let mut state = self.inner.lock_state();
                        if state.epoch != epoch || self.inner.lifetime.is_cancelled() {
                            stale = true;
                            (vec![client.clone()], true)
                        } else {
                            set_ready(
                                &mut state,
                                server.to_string(),
                                client.clone(),
                                registrations,
                            );
                            let protected = state
                                .servers
                                .iter()
                                .filter(|(name, slot)| {
                                    slot.status == McpServerStatus::Ready && *name != server
                                })
                                .map(|(name, _)| name.clone())
                                .collect();
                            let late = apply_session_catalog_limits(&mut state, &protected);
                            let excluded = state
                                .servers
                                .get(server)
                                .is_some_and(|slot| slot.status != McpServerStatus::Ready);
                            state.dirty.remove(server);
                            state.generation = state.generation.saturating_add(1);
                            (late, excluded)
                        }
                    };
                    close_late(late).await;
                    if stale {
                        return Err(McpError::Cancelled);
                    }
                    if excluded {
                        return Err(McpError::CatalogLimit(format!(
                            "server '{server}' excluded by session catalog limits"
                        )));
                    }
                    watch_list_changed(&self.inner, server, &client);
                    Ok(())
                }
                Err(err) => {
                    let _ = client.shutdown().await;
                    self.fail(server, &err);
                    Err(err)
                }
            },
            Err(err) => {
                self.fail(server, &err);
                Err(err)
            }
        }
    }

    pub async fn shutdown(&self) -> Result<(), McpError> {
        let clients = {
            let mut state = self.inner.lock_state();
            state.epoch = state.epoch.saturating_add(1);
            state.dirty.clear();
            let mut clients = Vec::new();
            for slot in state.servers.values_mut() {
                if let Some(client) = slot.client.take() {
                    clients.push(client);
                }
                slot.registrations.clear();
                if slot.status != McpServerStatus::Disabled {
                    slot.status = McpServerStatus::Stopped;
                }
            }
            clients
        };
        self.inner.lifetime.cancel();
        close_late(clients).await;
        Ok(())
    }

    fn fail(&self, server: &str, err: &McpError) {
        let mut state = self.inner.lock_state();
        fail_slot(&mut state, server, err);
        state.generation = state.generation.saturating_add(1);
    }
}

impl Inner {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        // A receive-channel failure is a real transport failure, even if no
        // subsequent tool call has yet surfaced it. Never publish a stale Ready
        // catalog after the rmcp service has stopped accepting messages.
        let failed: Vec<_> = state
            .servers
            .iter_mut()
            .filter_map(|(name, slot)| {
                if slot.status == McpServerStatus::Ready
                    && slot
                        .client
                        .as_ref()
                        .is_some_and(|client| client.is_transport_closed())
                {
                    slot.status = McpServerStatus::Failed;
                    slot.registrations.clear();
                    slot.last_error =
                        Some("MCP transport closed; explicit reconnect required".into());
                    Some(name.clone())
                } else {
                    None
                }
            })
            .collect();
        if !failed.is_empty() {
            for name in failed {
                state.dirty.remove(&name);
            }
            state.generation = state.generation.saturating_add(1);
        }
        state
    }

    fn mark_dirty(&self, server: &str) {
        let mut state = self.lock_state();
        if state
            .servers
            .get(server)
            .is_some_and(|slot| slot.status == McpServerStatus::Ready)
        {
            state.dirty.insert(server.to_string());
        }
    }
}

fn watch_list_changed(inner: &Arc<Inner>, name: &str, client: &Arc<McpClient>) {
    let mut rx = client.list_changed();
    if *rx.borrow() > 0 {
        inner.mark_dirty(name);
    }
    let inner = Arc::clone(inner);
    let name = name.to_string();
    tokio::spawn(async move {
        loop {
            if rx.changed().await.is_err() {
                break;
            }
            inner.mark_dirty(&name);
        }
    });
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
    name: String,
    client: Arc<McpClient>,
    registrations: Vec<RegisteredTool>,
) {
    let diagnostics = client.catalog_diagnostics();
    let role = client.role();
    let slot = state.servers.entry(name).or_insert_with(|| ServerSlot {
        status: McpServerStatus::Stopped,
        role,
        client: None,
        registrations: Vec::new(),
        last_error: None,
    });
    slot.role = role;
    slot.status = McpServerStatus::Ready;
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

fn set_status(
    state: &mut RuntimeState,
    name: &str,
    status: McpServerStatus,
    registrations: Vec<RegisteredTool>,
) {
    if let Some(slot) = state.servers.get_mut(name) {
        slot.status = status;
        slot.registrations = registrations;
        if !matches!(status, McpServerStatus::Ready) {
            slot.client = None;
        }
        if matches!(
            status,
            McpServerStatus::Ready | McpServerStatus::Connecting | McpServerStatus::Disabled
        ) {
            slot.last_error = None;
        }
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
    state.dirty.remove(name);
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

fn connect_abort_error(init_cancel: &CancellationToken, lifetime: &CancellationToken) -> McpError {
    if lifetime.is_cancelled() {
        McpError::Cancelled
    } else if init_cancel.is_cancelled() {
        McpError::Timeout
    } else {
        McpError::Cancelled
    }
}

fn registration_schema_bytes(registered: &RegisteredTool) -> usize {
    let spec = registered.tool.definition();
    spec.description.len()
        + serde_json::to_vec(&spec.parameters)
            .map(|bytes| bytes.len())
            .unwrap_or(0)
}

fn apply_session_catalog_limits(
    state: &mut RuntimeState,
    protected: &BTreeSet<String>,
) -> Vec<Arc<McpClient>> {
    let mut total_tools = 0usize;
    let mut total_bytes = 0usize;
    for name in protected {
        let Some(slot) = state.servers.get(name) else {
            continue;
        };
        if slot.status != McpServerStatus::Ready || slot.role != McpServerRole::ModelTools {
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
    for (name, slot) in state.servers.iter() {
        if slot.status != McpServerStatus::Ready
            || slot.role != McpServerRole::ModelTools
            || protected.contains(name)
        {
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

async fn close_late(clients: Vec<Arc<McpClient>>) {
    for client in clients {
        let _ = client.shutdown().await;
    }
}
