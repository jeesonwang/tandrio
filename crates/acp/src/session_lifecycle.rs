//! Real session/new and close. Later tasks extend this service in place.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Value};

use crate::error::{AcpResult, ProtocolError};
use crate::factory::{
    execution_owner, SessionBindings, SessionFactory, SessionSetup, SessionStart,
};
use crate::limits::ServerLimits;
use crate::mcp::CancelResource;
use crate::resources::{CleanupReport, ResourceLease, ResourceRegistry};
use crate::session::{SessionCell, SessionLinks};
use crate::transport::ResourceOwner;

/// A factory can observe private MCP environment values and endpoint data.
/// Preserve the protocol category, but never publish its arbitrary diagnostics.
fn public_factory_error(error: ProtocolError) -> ProtocolError {
    let message = match error.code {
        ProtocolError::INVALID_REQUEST => "session setup is unavailable in this state",
        ProtocolError::INVALID_PARAMS => "session setup parameters were rejected",
        ProtocolError::REQUEST_CANCELLED => "session setup was cancelled",
        ProtocolError::AUTH_REQUIRED => "session authentication is required",
        ProtocolError::RESOURCE_NOT_FOUND => "session setup resource was not found",
        _ => "session setup failed",
    };
    ProtocolError::new(error.code, message)
}

struct LiveSession {
    owner: ResourceOwner,
    _leases: Vec<ResourceLease>,
    cell: SessionCell,
}

struct PendingDeletion {
    guard: tokio::sync::Mutex<chat::DeleteGuard>,
    // Dropping a lease starts background cleanup. Keep failed fork resources
    // with the delete guard so only an explicit retry drives unsubscribe.
    _preparation_leases: Vec<ResourceLease>,
}

struct Sessions {
    live: HashMap<String, LiveSession>,
    inflight: usize,
}

#[path = "session_receipts.rs"]
mod receipts;
pub(crate) use receipts::{ReceiptOwner, SetupResponse};

struct LifecycleInner {
    receipts: receipts::PendingReceipts,
    resident_budget: Arc<protocol::ContentBudget>,
    factory: Arc<dyn SessionFactory>,
    resources: Arc<ResourceRegistry>,
    limits: ServerLimits,
    links: SessionLinks,
    sessions: Mutex<Sessions>,
    catalog: Option<crate::SessionCatalogService>,
    namespace: String,
    operations: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    deletions: Mutex<HashMap<String, Arc<PendingDeletion>>>,
    recovery: tokio::sync::OnceCell<AcpResult<()>>,
    origins: Mutex<HashMap<String, SessionOrigin>>,
    recreator: Mutex<Option<SessionRecreator>>,
}

#[derive(Clone, Debug)]
pub struct SessionOrigin {
    pub cwd: PathBuf,
    pub additional: Vec<PathBuf>,
    pub mcp: Vec<Value>,
}

pub(crate) type SessionRecreator = Arc<
    dyn Fn(SessionOrigin) -> Pin<Box<dyn Future<Output = AcpResult<SessionSetup>> + Send>>
        + Send
        + Sync,
>;

/// One in-flight `create`. Drop releases the slot. The success path disarms
/// before inserting the factory id so Drop cannot free that slot.
struct ResidentSlot {
    residency: Option<protocol::ContentReservation>,
    inner: Arc<LifecycleInner>,
    armed: bool,
}

impl Drop for ResidentSlot {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        sessions.inflight = sessions.inflight.saturating_sub(1);
    }
}

impl ResidentSlot {
    fn publish(&mut self, id: String, live: LiveSession) {
        self.armed = false;
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        sessions.inflight = sessions.inflight.saturating_sub(1);
        sessions.live.insert(id, live);
    }
}

#[derive(Clone)]
pub struct SessionLifecycleService {
    inner: Arc<LifecycleInner>,
}

#[derive(Clone)]
pub(crate) struct ServiceLink(Weak<LifecycleInner>);

impl ServiceLink {
    pub(crate) fn upgrade(&self) -> Option<SessionLifecycleService> {
        self.0
            .upgrade()
            .map(|inner| SessionLifecycleService { inner })
    }
}

impl SessionLifecycleService {
    pub(crate) fn input_capabilities(&self) -> crate::InputCapabilities {
        self.inner.factory.input_capabilities()
    }

    pub(crate) fn from_factory(
        factory: Arc<dyn SessionFactory>,
        storage: chat::SessionStorageLayout,
        resources: Arc<ResourceRegistry>,
        limits: ServerLimits,
        links: SessionLinks,
        namespace: String,
    ) -> Self {
        Self {
            inner: Arc::new(LifecycleInner {
                receipts: receipts::PendingReceipts::default(),
                resident_budget: protocol::ContentBudget::new(limits.resident_sessions, 0),
                namespace,
                catalog: Some(crate::SessionCatalogService::new(
                    factory.storage().unwrap_or(storage),
                )),
                operations: Mutex::new(HashMap::new()),
                deletions: Mutex::new(HashMap::new()),
                recovery: tokio::sync::OnceCell::new(),
                origins: Mutex::new(HashMap::new()),
                recreator: Mutex::new(None),
                factory,
                resources,
                limits,
                links,
                sessions: Mutex::new(Sessions {
                    live: HashMap::new(),
                    inflight: 0,
                }),
            }),
        }
    }

    pub(crate) fn link(&self) -> ServiceLink {
        ServiceLink(Arc::downgrade(&self.inner))
    }

    pub fn namespace(&self) -> String {
        self.inner.namespace.clone()
    }

    pub fn remember_origin(&self, id: &str, origin: SessionOrigin) {
        self.inner
            .origins
            .lock()
            .expect("origins")
            .insert(id.to_string(), origin);
    }

    pub fn origin(&self, id: &str) -> Option<SessionOrigin> {
        self.inner.origins.lock().expect("origins").get(id).cloned()
    }

    pub(crate) fn has_origin(&self, id: &str) -> bool {
        self.inner.origins.lock().expect("origins").contains_key(id)
    }

    pub(crate) fn set_recreator(&self, recreator: SessionRecreator) {
        *self.inner.recreator.lock().expect("recreator") = Some(recreator);
    }

    pub async fn recreate(&self, origin: SessionOrigin) -> AcpResult<SessionSetup> {
        let recreator = self
            .inner
            .recreator
            .lock()
            .expect("recreator")
            .clone()
            .ok_or_else(|| ProtocolError::internal("session create context is unavailable"))?;
        recreator(origin).await
    }

    pub async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        self.recover_once().await?;
        self.inner
            .factory
            .prepare(&start, &bindings)
            .await
            .map_err(public_factory_error)?;
        self.create_prepared(start, bindings).await
    }

    pub(crate) async fn create_for_response(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
        response: &SetupResponse,
    ) -> AcpResult<SessionSetup> {
        self.recover_once().await?;
        self.inner
            .factory
            .prepare(&start, &bindings)
            .await
            .map_err(public_factory_error)?;
        self.create_prepared_with_response(start, bindings, Some(response))
            .await
    }

    pub(crate) async fn fork_for_response(
        &self,
        source: &str,
        start: SessionStart,
        bindings: SessionBindings,
        response: &SetupResponse,
    ) -> AcpResult<SessionSetup> {
        let setup = self.fork(source, start, bindings).await?;
        self.retain_setup(setup, response)
    }

    async fn create_prepared(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        self.create_prepared_with_response(start, bindings, None)
            .await
    }

    async fn create_prepared_with_response(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
        response: Option<&SetupResponse>,
    ) -> AcpResult<SessionSetup> {
        let mut slot = self.reserve_slot()?;
        let (id, live, mut setup) = self
            .create_reserved(start, bindings, false, &mut slot.residency)
            .await?;
        if response.is_some() {
            // Take authority before publishing a new identity to other handlers.
            // The registry must contain the cell before its receipt watcher starts.
            setup.lifecycle_guard = Some(Arc::new(self.operation(&id).try_lock_owned().map_err(
                |_| ProtocolError::invalid_request("session lifecycle operation in progress"),
            )?));
        }
        slot.publish(id, live);
        match response {
            Some(response) => self.retain_setup(setup, response),
            None => Ok(setup),
        }
    }

    fn reserve_slot(&self) -> AcpResult<ResidentSlot> {
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        // Failed published forks without a cell still own live cleanup guards.
        // Count them against the same admission bound until deletion retires.
        let pending_deletions = self
            .inner
            .deletions
            .lock()
            .expect("deletion owners")
            .keys()
            .filter(|id| !sessions.live.contains_key(*id))
            .count();
        if sessions.live.len() + sessions.inflight + pending_deletions
            >= self.inner.limits.resident_sessions
        {
            return Err(ProtocolError::internal("resident session limit"));
        }
        let residency = self
            .inner
            .resident_budget
            .try_reserve(1, 0)
            .map_err(|_| ProtocolError::internal("resident session limit"))?;
        sessions.inflight += 1;
        drop(sessions);
        Ok(ResidentSlot {
            residency: Some(residency),
            inner: Arc::clone(&self.inner),
            armed: true,
        })
    }

    async fn create_reserved(
        &self,
        start: SessionStart,
        mut bindings: SessionBindings,
        fork_cleanup: bool,
        residency: &mut Option<protocol::ContentReservation>,
    ) -> AcpResult<(String, LiveSession, SessionSetup)> {
        let expected_id = start
            .resume_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .and_then(|id| id.to_str())
            .map(str::to_owned);
        let connection = start.context.connection;
        let flavor = bindings.flavor;
        let cancel = bindings.cancel.clone();
        let tunnel_leases = std::mem::take(&mut bindings.mcp_tunnel_leases);
        let attachments = tunnel_leases.len();
        let (resource, gate) = CancelResource::gated(cancel.clone());
        let pending_owner = ResourceOwner {
            connection,
            execution: execution_owner(format!(
                "pending-{}",
                crate::transport::RpcToken::fresh().raw()
            )),
        };
        let pending = self
            .inner
            .resources
            .register(pending_owner.clone(), Box::new(resource))?;
        let permission_slot = bindings.permission_slot.clone();
        // Do not drop a factory future after it may have spawned an actor. Its
        // cancellation token is already signalled; reclaim its eventual result.
        bindings.resident_budget = Some(self.inner.resident_budget.clone());
        let created = self
            .inner
            .factory
            .create(start, bindings)
            .await
            .map_err(public_factory_error);
        let runtime = match created {
            Ok(runtime) => runtime,
            Err(error) => {
                let cancelled = cancel.is_cancelled();
                gate.disarm();
                drop(pending);
                let mut pending_tunnels = Vec::new();
                for tunnel in tunnel_leases {
                    pending_tunnels.push(
                        self.inner
                            .resources
                            .register(pending_owner.clone(), Box::new(tunnel))?,
                    );
                }
                let _cleanup = self.inner.resources.cleanup(pending_owner).await;
                drop(pending_tunnels);
                if cancelled {
                    return Err(ProtocolError::new(
                        ProtocolError::REQUEST_CANCELLED,
                        "session create cancelled",
                    ));
                }
                return Err(error);
            }
        };
        let creation_cancelled = !gate.disarm() || cancel.is_cancelled();
        // Success must not cancel the session token when this lease drops.
        drop(pending);
        let actual_id = runtime.handle.session_id();
        let mismatched = expected_id
            .as_ref()
            .is_some_and(|expected| expected != &actual_id);
        let existing_owner = self
            .inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .values()
            .any(|live| live.cell.owns_handle(&runtime.handle));
        if existing_owner {
            // A factory alias is borrowed from an existing owner. Never wrap it
            // in a new cleanup cell: doing so would stop the source actor.
            let mut pending_tunnels = Vec::new();
            for tunnel in tunnel_leases {
                pending_tunnels.push(
                    self.inner
                        .resources
                        .register(pending_owner.clone(), Box::new(tunnel))?,
                );
            }
            let _cleanup = self.inner.resources.cleanup(pending_owner).await;
            drop(pending_tunnels);
            return Err(ProtocolError::internal(
                "factory returned an existing session owner",
            ));
        }
        // An unexpected factory identity must not collide with another live
        // registry owner; cleanup remains attached to the requested identity.
        let id = expected_id.unwrap_or(actual_id);
        if let Some(permit) = &permission_slot {
            permit.bind(id.clone());
        }
        let owner = ResourceOwner {
            connection,
            execution: execution_owner(id.clone()),
        };
        if let Some(lease) = residency.take() {
            runtime.handle.hold_residency(lease);
        }
        let cell = SessionCell::new(
            Arc::clone(&runtime.handle),
            cancel.child_token(),
            self.inner.links.clone(),
        );
        if let Some(permit) = permission_slot.as_ref() {
            cell.bind_interaction_permit(Arc::clone(permit));
        }
        if let Some(projection) =
            permission_slot.and_then(|p| p.subagents.lock().expect("subagents").clone())
        {
            cell.bind_subagents(projection);
        }
        cell.bind_lifecycle_gate(self.operation(&id));
        cell.bind_service(self.link());
        let mut leases = Vec::with_capacity(1 + attachments);
        leases.push(
            self.inner
                .resources
                .register(owner.clone(), Box::new(cell.clone()))?,
        );
        let mut binding_error = mismatched
            .then(|| ProtocolError::internal("factory restored an unexpected session identity"));
        for tunnel in tunnel_leases {
            if let Err(error) = tunnel.rebind_owner(owner.clone()) {
                binding_error = Some(error);
            }
            leases.push(
                self.inner
                    .resources
                    .register(owner.clone(), Box::new(tunnel))?,
            );
        }
        let prepared = async {
            if creation_cancelled {
                return Err(ProtocolError::new(
                    ProtocolError::REQUEST_CANCELLED,
                    "session create cancelled",
                ));
            }
            if let Some(error) = binding_error {
                return Err(error);
            }
            cell.initialize_history().await?;
            cell.initialize_consumer(flavor).await?;
            cell.config_view().await
        }
        .await;
        let view = match prepared {
            Ok(view) => view,
            Err(error) => {
                if fork_cleanup {
                    // Keep the real target writer alive until its persistent
                    // admission fence and lease owner have been transferred.
                    self.inner.sessions.lock().expect("sessions").live.insert(
                        id.clone(),
                        LiveSession {
                            owner,
                            _leases: leases,
                            cell,
                        },
                    );
                    return Err(error);
                }
                let shutdown =
                    tokio::time::timeout(self.inner.limits.cleanup_hard, cell.close()).await;
                let cleanup = self.inner.resources.cleanup(owner.clone()).await;
                if !matches!(shutdown, Ok(Ok(_)))
                    || !cleanup.failed.is_empty()
                    || !cleanup.unconfirmed.is_empty()
                {
                    self.inner.sessions.lock().expect("sessions").live.insert(
                        id.clone(),
                        LiveSession {
                            owner,
                            _leases: leases,
                            cell,
                        },
                    );
                }
                return Err(error);
            }
        };
        let new_response =
            json!({"sessionId": id, "configOptions": view.v1_options, "modes": view.modes});
        Ok((
            id,
            LiveSession {
                owner,
                _leases: leases,
                cell,
            },
            SessionSetup {
                session: Arc::new(runtime),
                new_response,
                lifecycle_guard: None,
                receipt: None,
            },
        ))
    }

    pub async fn delete(&self, id: &str) -> AcpResult<()> {
        self.recover_once().await?;
        crate::session_transactions::validate_id(id)?;
        let operation = self.operation(id);
        let _operation = operation.try_lock_owned().map_err(|_| {
            ProtocolError::invalid_request("session lifecycle operation in progress")
        })?;
        let transactions = self
            .catalog()?
            .transactions()
            .in_namespace(&self.inner.namespace);
        transactions
            .resolve_path(id)
            .map_err(crate::session_transactions::transaction_error)?;
        self.cleanup_deleted_target(id, &transactions, Vec::new())
            .await?;
        Ok(())
    }

    pub async fn fork(
        &self,
        source: &str,
        mut start: SessionStart,
        mut bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        self.recover_once().await?;
        crate::session_transactions::validate_id(source)?;
        let operation = self.operation(source);
        let operation = operation.try_lock_owned().map_err(|_| {
            ProtocolError::invalid_request("session lifecycle operation in progress")
        })?;
        let transactions = self
            .catalog()?
            .transactions()
            .in_namespace(&self.inner.namespace)
            .with_budget(self.inner.links.content_budget.clone());
        transactions
            .resolve_path(source)
            .map_err(crate::session_transactions::transaction_error)?;
        if self.session(source).is_some_and(|cell| cell.is_busy()) {
            return Err(ProtocolError::invalid_request(
                "source has an active operation",
            ));
        }
        let mut slot = self.reserve_slot()?;
        let cancel = bindings.cancel.clone();
        if cancel.is_cancelled() {
            return Err(crate::session_transactions::cancelled());
        }
        let target = chat::SessionTransactions::target(start.workspace.clone());
        let id = target.session_id.clone();
        let fork_result = if let Some(cell) = self.session(source) {
            cell.fork_history(transactions.clone(), target).await
        } else {
            let path = transactions
                .resolve_path(source)
                .map_err(crate::session_transactions::transaction_error)?;
            let history = chat::SessionTransactions::freeze_disk_history(
                &path,
                transactions.content_budget(),
            )
            .map_err(crate::session_transactions::transaction_error)?;
            let children = shell::freeze_disk_tree(&path, transactions.content_budget())
                .await
                .map_err(ProtocolError::internal)?;
            transactions
                .fork_frozen(history, target, children)
                .await
                .map_err(crate::session_transactions::transaction_error)
        };
        let forked = match fork_result {
            Ok(forked) => forked,
            Err(error) => {
                if transactions.resolve_path(&id).is_ok() {
                    return Err(ProtocolError::internal(
                        "fork committed; finalization requires recovery",
                    )
                    .with_data(json!({"committedSessionId":id,"cause":error.to_string()})));
                }
                return Err(error);
            }
        };
        drop(operation);
        let target_operation = self.operation(&id).lock_owned().await;
        start.resume_path = Some(forked.path);
        let target_owner = ResourceOwner {
            connection: start.context.connection,
            execution: execution_owner(id.clone()),
        };
        let mut preparation_leases = Vec::new();
        // Source gate is released before target prepare/create can make reverse
        // MCP calls. The committed branch keeps its identity on cleanup failure.
        let result = async {
            // Once the root is published, preparation resources have the durable
            // target owner even if prepare/create never returns an actor. The
            // registry retains failed cleanup receipts for delete/retry.
            for tunnel in std::mem::take(&mut bindings.mcp_tunnel_leases) {
                let rebound = tunnel.rebind_owner(target_owner.clone());
                preparation_leases.push(
                    self.inner
                        .resources
                        .register(target_owner.clone(), Box::new(tunnel))?,
                );
                rebound?;
            }
            if cancel.is_cancelled() {
                return Err(crate::session_transactions::cancelled());
            }
            self.inner
                .factory
                .prepare(&start, &bindings)
                .await
                .map_err(public_factory_error)?;
            if cancel.is_cancelled() {
                return Err(crate::session_transactions::cancelled());
            }
            let (created, mut live, mut setup) = self
                .create_reserved(start, bindings, true, &mut slot.residency)
                .await?;
            live._leases.append(&mut preparation_leases);
            if created != id {
                slot.publish(id.clone(), live);
                return Err(ProtocolError::internal("fork factory identity mismatch"));
            }
            slot.publish(created, live);
            setup.lifecycle_guard = Some(Arc::new(target_operation));
            Ok(setup)
        }
        .await;
        match result {
            Ok(setup) => Ok(setup),
            Err(error) => match self
                .cleanup_deleted_target(&id, &transactions, preparation_leases)
                .await
            {
                Ok(()) => Err(error),
                Err(cleanup) => Err(ProtocolError::internal(
                    "fork committed; target cleanup unconfirmed",
                )
                .with_data(json!({"committedSessionId":id,"cause":cleanup.to_string()}))),
            },
        }
    }

    pub(crate) async fn recover_once(&self) -> AcpResult<()> {
        self.inner
            .recovery
            .get_or_init(|| async {
                self.catalog()?
                    .transactions()
                    .in_namespace(&self.inner.namespace)
                    .recover()
                    .await
                    .map(|_| ())
                    .map_err(crate::session_transactions::transaction_error)
            })
            .await
            .clone()
    }

    async fn cleanup_deleted_target(
        &self,
        id: &str,
        transactions: &chat::SessionTransactions,
        preparation_leases: Vec<ResourceLease>,
    ) -> AcpResult<()> {
        let existing = self
            .inner
            .deletions
            .lock()
            .expect("deletion owners")
            .get(id)
            .cloned();
        let pending = if let Some(pending) = existing {
            pending
        } else {
            let guard = match self.session(id) {
                Some(cell) if cell.native_id() == id => cell.prepare_delete().await?,
                _ => transactions
                    .prepare_delete(id)
                    .map_err(crate::session_transactions::transaction_error)?,
            };
            let pending = Arc::new(PendingDeletion {
                guard: tokio::sync::Mutex::new(guard),
                _preparation_leases: preparation_leases,
            });
            self.inner
                .deletions
                .lock()
                .expect("deletion owners")
                .insert(id.into(), pending.clone());
            pending
        };
        if let Some(cell) = self.session(id) {
            tokio::time::timeout(self.inner.limits.cleanup_hard, cell.close())
                .await
                .map_err(|_| {
                    ProtocolError::internal("session shutdown unconfirmed; retry delete")
                })??;
        }
        pending
            .guard
            .lock()
            .await
            .lock_descendants()
            .map_err(crate::session_transactions::transaction_error)?;
        let owner = ResourceOwner {
            connection: self.inner.links.connection,
            execution: execution_owner(id.to_owned()),
        };
        let report = self.inner.resources.cleanup(owner).await;
        if !report.failed.is_empty() || !report.unconfirmed.is_empty() {
            return Err(ProtocolError::internal(
                "session resource cleanup unconfirmed",
            ));
        }
        pending
            .guard
            .lock()
            .await
            .finish()
            .await
            .map_err(crate::session_transactions::transaction_error)?;
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .remove(id);
        self.inner
            .deletions
            .lock()
            .expect("deletion owners")
            .remove(id);
        Ok(())
    }

    pub async fn close(&self, id: &str) -> AcpResult<CleanupReport> {
        self.close_request(id, None).await
    }

    pub(crate) async fn close_request(
        &self,
        id: &str,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) -> AcpResult<CleanupReport> {
        let pending = self.pending_close_entry(id);
        let _close = match &pending {
            Some(entry) => Some(
                entry
                    .close_gate()
                    .try_lock_owned()
                    .map_err(|_| ProtocolError::invalid_request("session close in progress"))?,
            ),
            None => None,
        };
        let authority = self.begin_receipt_close(id, batch)?;
        let _operation = match authority {
            Some(authority) => authority,
            None => Arc::new(self.operation(id).try_lock_owned().map_err(|_| {
                ProtocolError::invalid_request("session lifecycle operation in progress")
            })?),
        };
        self.retain_close_authority(id, _operation.clone());
        let report =
            tokio::time::timeout(self.inner.limits.cleanup_hard, self.close_locked(id, batch))
                .await
                .map_err(|_| {
                    ProtocolError::internal("session close receipt unconfirmed; retry close")
                })??;
        self.finish_receipt_cleanup(id, batch);
        Ok(report)
    }

    async fn close_locked(
        &self,
        id: &str,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) -> AcpResult<CleanupReport> {
        let report = match self.receipt_close_report(id) {
            Some(report) => report,
            None => {
                let report = self.quiesce_locked(id).await?;
                self.confirm_receipt_quiescence(id, &report);
                report
            }
        };
        self.wait_close_receipts(id, batch).await;
        let live = self
            .inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .remove(id);
        drop(live);
        Ok(report)
    }

    async fn quiesce_locked(&self, id: &str) -> AcpResult<CleanupReport> {
        let cell = self.session(id).ok_or_else(|| {
            ProtocolError::new(ProtocolError::RESOURCE_NOT_FOUND, "unknown session")
        })?;
        tokio::time::timeout(self.inner.limits.cleanup_hard, cell.close())
            .await
            .map_err(|_| ProtocolError::internal("session shutdown unconfirmed; retry close"))??;
        let owner = self
            .inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .get(id)
            .expect("live session")
            .owner
            .clone();
        let report = self.inner.resources.cleanup(owner).await;
        if !report.failed.is_empty() || !report.unconfirmed.is_empty() {
            return Err(ProtocolError::internal(
                "session resource cleanup unconfirmed",
            ));
        }
        Ok(report)
    }

    pub(crate) fn operation(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.settle_written_receipts(id);
        let mut operations = self.inner.operations.lock().expect("operations");
        operations.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = operations.get(id).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        operations.insert(id.into(), Arc::downgrade(&gate));
        gate
    }

    pub fn catalog(&self) -> AcpResult<&crate::SessionCatalogService> {
        self.inner
            .catalog
            .as_ref()
            .ok_or_else(|| ProtocolError::internal("persistent catalog unavailable"))
    }

    pub async fn load(
        &self,
        id: &str,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        self.load_with_response(id, start, bindings, None).await
    }

    pub(crate) async fn load_with_response(
        &self,
        id: &str,
        start: SessionStart,
        bindings: SessionBindings,
        response: Option<&SetupResponse>,
    ) -> AcpResult<SessionSetup> {
        let setup = self.restore(id, start, bindings).await?;
        let setup = match response {
            Some(response) => self.retain_setup(setup, response)?,
            None => setup,
        };
        let cell = self
            .session(id)
            .ok_or_else(|| ProtocolError::internal("restored session disappeared"))?;
        crate::HistoryProjector::new(crate::ProtocolFlavor::V1)
            .replay(&cell, crate::ReplayStart::Start)
            .await?
            .written()
            .await?;
        cell.publish_session_info().await?;
        Ok(setup)
    }

    pub async fn resume(
        &self,
        id: &str,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        self.resume_with_response(id, start, bindings, None).await
    }

    pub(crate) async fn resume_with_response(
        &self,
        id: &str,
        start: SessionStart,
        bindings: SessionBindings,
        response: Option<&SetupResponse>,
    ) -> AcpResult<SessionSetup> {
        let setup = self.restore(id, start, bindings).await?;
        let setup = match response {
            Some(response) => self.retain_setup(setup, response)?,
            None => setup,
        };
        if let Some(cell) = self.session(id) {
            cell.publish_session_info().await?;
        }
        Ok(setup)
    }

    async fn restore(
        &self,
        id: &str,
        mut start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        self.recover_once().await?;
        self.settle_written_receipts(id);
        let operation = self.operation(id);
        let operation = operation.try_lock_owned().map_err(|_| {
            ProtocolError::invalid_request("session lifecycle operation in progress")
        })?;
        let (_, path) = self.catalog()?.resolve_workspace(id, &start.workspace)?;
        self.inner
            .factory
            .prepare(&start, &bindings)
            .await
            .map_err(public_factory_error)?;
        let mut replacement = None;
        if let Some(cell) = self.session(id) {
            if cell.is_busy() {
                return Err(ProtocolError::invalid_request(
                    "session has an active prompt",
                ));
            }
            self.quiesce_locked(id).await?;
            let old = {
                let mut sessions = self.inner.sessions.lock().expect("sessions");
                // Quiesce released the old actor's slot. Another root or child
                // may have taken it; admission must succeed before registry changes.
                let residency = self
                    .inner
                    .resident_budget
                    .try_reserve(1, 0)
                    .map_err(|_| ProtocolError::internal("resident session limit"))?;
                let old = sessions.live.remove(id);
                sessions.inflight += 1;
                replacement = Some(ResidentSlot {
                    residency: Some(residency),
                    inner: Arc::clone(&self.inner),
                    armed: true,
                });
                old
            };
            drop(old);
        }
        start.resume_path = Some(path);
        let mut setup = if let Some(mut slot) = replacement {
            let (id, live, setup) = self
                .create_reserved(start, bindings, false, &mut slot.residency)
                .await?;
            slot.publish(id, live);
            setup
        } else {
            self.create_prepared(start, bindings).await?
        };
        setup.lifecycle_guard = Some(Arc::new(operation));
        Ok(setup)
    }

    pub fn registry(&self) -> Arc<ResourceRegistry> {
        Arc::clone(&self.inner.resources)
    }
    pub(crate) fn response_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.inner.links.response_gate.clone()
    }

    pub(crate) async fn cancel_child(&self, id: &str) -> AcpResult<()> {
        let cells: Vec<_> = self
            .inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .values()
            .map(|l| l.cell.clone())
            .collect();
        for cell in cells {
            if cell.cancel_child(id).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    pub fn pending_prompt_leases(&self) -> usize {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .values()
            .filter(|live| live.cell.handle().running_turn().is_some())
            .count()
    }

    pub fn session_count(&self) -> usize {
        let sessions = self.inner.sessions.lock().expect("sessions");
        sessions.live.len() + sessions.inflight
    }

    pub fn contains(&self, id: &str) -> bool {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .contains_key(id)
    }

    pub fn clear_rewind_choices(&self) {
        let cells: Vec<_> = self
            .inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .values()
            .map(|live| live.cell.clone())
            .collect();
        for cell in cells {
            cell.clear_rewind_choice();
        }
    }

    pub fn resident_cells(&self) -> Vec<SessionCell> {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .values()
            .map(|live| live.cell.clone())
            .collect()
    }

    pub fn session(&self, id: &str) -> Option<SessionCell> {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .get(id)
            .map(|live| live.cell.clone())
    }
}
