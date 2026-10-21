//! Per-connection resource registry. Drop schedules cleanup; it does not finish it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::AcpResult;
use crate::limits::ServerLimits;
use crate::transport::{ConnectionId, ResourceOwner};

static NEXT_RESOURCE: AtomicU64 = AtomicU64::new(1);

/// Opaque id assigned when a resource is registered.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ResourceId(u64);

impl ResourceId {
    fn fresh() -> Self {
        Self(NEXT_RESOURCE.fetch_add(1, Ordering::Relaxed))
    }

    pub fn raw(self) -> u64 {
        self.0
    }

    pub(crate) fn raw_zero() -> Self {
        Self(0)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("resource {resource:?} cleanup failed: {message}")]
pub struct ResourceCleanupError {
    pub resource: ResourceId,
    pub message: String,
    /// The remote cleanup could not be sent. Local cleanup still ran.
    pub unconfirmed: bool,
}

impl ResourceCleanupError {
    pub fn new(resource: ResourceId, message: impl Into<String>) -> Self {
        Self {
            resource,
            message: message.into(),
            unconfirmed: false,
        }
    }

    pub fn unconfirmed(message: impl Into<String>) -> Self {
        Self {
            resource: ResourceId::raw_zero(),
            message: message.into(),
            unconfirmed: true,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CleanupReport {
    pub confirmed: usize,
    pub unconfirmed: Vec<ResourceId>,
    pub failed: Vec<ResourceCleanupError>,
}

#[async_trait]
pub trait OwnedResource: Send {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError>;
}

struct Entry {
    id: ResourceId,
    key: String,
    state: ResourceState,
}

enum ResourceState {
    Ready(Box<dyn OwnedResource>),
    Cleaning {
        receipt: tokio::sync::watch::Receiver<Option<CleanupReport>>,
        waiters: Arc<std::sync::atomic::AtomicUsize>,
    },
}

/// Lease is the only handle that can drop the registration. Drop asks the
/// supervisor to clean up and returns before that cleanup finishes.
pub struct ResourceLease {
    id: ResourceId,
    tx: mpsc::UnboundedSender<ResourceId>,
}

impl Drop for ResourceLease {
    fn drop(&mut self) {
        let _ = self.tx.send(self.id);
    }
}

struct RegistryInner {
    connection: ConnectionId,
    entries: Mutex<Vec<Entry>>,
    drop_tx: mpsc::UnboundedSender<ResourceId>,
    hard: Duration,
}

pub struct ResourceRegistry {
    inner: Arc<RegistryInner>,
}

impl ResourceRegistry {
    pub fn new(connection: ConnectionId, cancel: CancellationToken) -> Arc<Self> {
        Self::with_cleanup_hard(connection, cancel, ServerLimits::default().cleanup_hard)
    }

    pub fn with_cleanup_hard(
        connection: ConnectionId,
        cancel: CancellationToken,
        hard: Duration,
    ) -> Arc<Self> {
        let (drop_tx, mut drop_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(RegistryInner {
            connection,
            entries: Mutex::new(Vec::new()),
            drop_tx,
            hard,
        });
        let supervisor = Arc::downgrade(&inner);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        if let Some(inner) = supervisor.upgrade() {
                            let _ = cleanup_matching(&inner, None).await;
                        }
                        break;
                    }
                    id = drop_rx.recv() => {
                        let Some(id) = id else { break; };
                        let Some(inner) = supervisor.upgrade() else { break; };
                        let _ = cleanup_one(&inner, id).await;
                    }
                }
            }
        });
        Arc::new(Self { inner })
    }

    pub fn connection(&self) -> ConnectionId {
        self.inner.connection
    }

    /// Entries still registered. A finished cleanup removes its entry.
    pub fn live_count(&self) -> usize {
        self.live_identities().len()
    }

    /// Secret-free owner keys for entries that have not finished cleanup.
    pub fn live_identities(&self) -> Vec<String> {
        self.inner
            .entries
            .lock()
            .expect("resources")
            .iter()
            .map(|entry| entry.key.clone())
            .collect()
    }

    pub fn register(
        &self,
        owner: ResourceOwner,
        resource: Box<dyn OwnedResource>,
    ) -> AcpResult<ResourceLease> {
        let id = ResourceId::fresh();
        self.inner.entries.lock().expect("resources").push(Entry {
            id,
            key: owner.key(),
            state: ResourceState::Ready(resource),
        });
        Ok(ResourceLease {
            id,
            tx: self.inner.drop_tx.clone(),
        })
    }

    pub async fn cleanup(&self, owner: ResourceOwner) -> CleanupReport {
        cleanup_matching(&self.inner, Some(owner.key())).await
    }
    /// Largest number of callers sharing one active cleanup receipt for this owner.
    pub fn cleanup_waiters(&self, owner: &ResourceOwner) -> usize {
        self.inner
            .entries
            .lock()
            .expect("resources")
            .iter()
            .filter(|entry| entry.key == owner.key())
            .map(|entry| match &entry.state {
                ResourceState::Cleaning { waiters, .. } => waiters.load(Ordering::SeqCst),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }
}

async fn cleanup_one(inner: &Arc<RegistryInner>, id: ResourceId) -> CleanupReport {
    let (mut receipt, waiters) = {
        let mut entries = inner.entries.lock().expect("resources");
        let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) else {
            return CleanupReport::default();
        };
        if let ResourceState::Cleaning { receipt, waiters } = &entry.state {
            waiters.fetch_add(1, Ordering::SeqCst);
            (receipt.clone(), waiters.clone())
        } else {
            let (tx, rx) = tokio::sync::watch::channel(None);
            let waiters = Arc::new(std::sync::atomic::AtomicUsize::new(1));
            let ResourceState::Ready(resource) = std::mem::replace(
                &mut entry.state,
                ResourceState::Cleaning {
                    receipt: rx.clone(),
                    waiters: waiters.clone(),
                },
            ) else {
                unreachable!()
            };
            let key = entry.key.clone();
            let inner = Arc::clone(inner);
            tokio::spawn(async move {
                let report = finish_one(&inner, id, key, resource).await;
                tx.send_replace(Some(report));
            });
            (rx, waiters)
        }
    };
    struct Waiting(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Waiting {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _waiting = Waiting(waiters);
    loop {
        if let Some(report) = receipt.borrow().clone() {
            return report;
        }
        if receipt.changed().await.is_err() {
            return CleanupReport {
                unconfirmed: vec![id],
                ..Default::default()
            };
        }
    }
}

async fn cleanup_matching(inner: &Arc<RegistryInner>, key: Option<String>) -> CleanupReport {
    let taken = {
        let entries = inner.entries.lock().expect("resources");
        entries
            .iter()
            .filter(|entry| key.as_ref().is_none_or(|key| &entry.key == key))
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
    };
    let mut report = CleanupReport::default();
    for id in taken {
        merge(&mut report, cleanup_one(inner, id).await);
    }
    report
}

async fn finish_one(
    inner: &RegistryInner,
    id: ResourceId,
    key: String,
    mut resource: Box<dyn OwnedResource>,
) -> CleanupReport {
    let mut report = CleanupReport::default();
    match tokio::time::timeout(inner.hard, resource.cleanup()).await {
        Ok(Ok(())) => report.confirmed = 1,
        Ok(Err(mut error)) => {
            error.resource = id;
            if error.unconfirmed {
                report.unconfirmed.push(id);
            } else {
                report.failed.push(error);
            }
        }
        Err(_) => report.unconfirmed.push(id),
    }
    if !report.failed.is_empty() || !report.unconfirmed.is_empty() {
        let mut entries = inner.entries.lock().expect("resources");
        if let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) {
            entry.state = ResourceState::Ready(resource);
        } else {
            entries.push(Entry {
                id,
                key,
                state: ResourceState::Ready(resource),
            });
        }
    } else {
        inner
            .entries
            .lock()
            .expect("resources")
            .retain(|entry| entry.id != id);
    }
    report
}

fn merge(into: &mut CleanupReport, extra: CleanupReport) {
    into.confirmed = into.confirmed.saturating_add(extra.confirmed);
    into.unconfirmed.extend(extra.unconfirmed);
    into.failed.extend(extra.failed);
}

/// Identity checked before a permission reply may run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TurnKey {
    pub session_id: String,
    pub executor_id: Option<String>,
    pub turn_id: String,
}

#[derive(Clone)]
pub(crate) struct LiveTurn {
    pub connection: crate::transport::ConnectionId,
    pub generation: u64,
    pub cancel: CancellationToken,
}

pub(crate) fn turn_key(owner: &protocol::ExecutionOwner) -> Option<TurnKey> {
    let turn_id = owner.turn_id.as_deref().filter(|id| !id.is_empty())?;
    Some(TurnKey {
        session_id: owner.session_id.clone(),
        executor_id: owner.executor_id.clone(),
        turn_id: turn_id.to_string(),
    })
}

/// A late reply executes nothing. An idle parent does not supply a child turn.
pub(crate) fn reply_is_current(
    connection: crate::transport::ConnectionId,
    closed: bool,
    owner: Option<&protocol::ExecutionOwner>,
    generation: Option<u64>,
    live: Option<&LiveTurn>,
) -> bool {
    if closed || connection != live.map(|entry| entry.connection).unwrap_or(connection) {
        return false;
    }
    let Some(owner) = owner else {
        return false;
    };
    let Some(key) = turn_key(owner) else {
        return false;
    };
    let Some(generation) = generation else {
        return false;
    };
    let Some(live) = live else {
        return false;
    };
    !key.turn_id.is_empty()
        && live.connection == connection
        && live.generation == generation
        && !live.cancel.is_cancelled()
}

/// One foreground turn. Drop sends `ReleaseTurn` unless [`TurnLease::disarm`] ran.
///
/// The prompt task holds this until the turn's notifications are flushed, the
/// final response is written, and only then drops it.
pub struct TurnLease {
    pub owner: ResourceOwner,
    pub prompt_id: String,
    pub generation: u64,
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl TurnLease {
    pub(crate) fn hold(
        owner: ResourceOwner,
        prompt_id: impl Into<String>,
        generation: u64,
        release: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            owner,
            prompt_id: prompt_id.into(),
            generation,
            release: Some(Box::new(release)),
        }
    }

    /// Drop without sending `ReleaseTurn`.
    pub(crate) fn disarm(&mut self) {
        self.release.take();
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        let _ = (&self.owner, &self.prompt_id, self.generation);
        if let Some(release) = self.release.take() {
            release();
        }
    }
}
