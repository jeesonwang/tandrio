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
    /// Cleanup has not been confirmed.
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
    identity: Arc<ResourceIdentity>,
    key: String,
    state: ResourceState,
}

struct ResourceIdentity {
    id: ResourceId,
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
    identity: Arc<ResourceIdentity>,
    tx: mpsc::UnboundedSender<Arc<ResourceIdentity>>,
}

impl Drop for ResourceLease {
    fn drop(&mut self) {
        let _ = self.tx.send(Arc::clone(&self.identity));
    }
}

struct RegistryInner {
    connection: ConnectionId,
    entries: Mutex<Vec<Entry>>,
    drop_tx: mpsc::UnboundedSender<Arc<ResourceIdentity>>,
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
                    identity = drop_rx.recv() => {
                        let Some(identity) = identity else { break; };
                        let Some(inner) = supervisor.upgrade() else { break; };
                        let _ = cleanup_one(&inner, identity).await;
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
        Ok(self.register_with_id(owner, resource, ResourceId::fresh()))
    }

    fn register_with_id(
        &self,
        owner: ResourceOwner,
        resource: Box<dyn OwnedResource>,
        id: ResourceId,
    ) -> ResourceLease {
        let identity = Arc::new(ResourceIdentity { id });
        self.inner.entries.lock().expect("resources").push(Entry {
            identity: Arc::clone(&identity),
            key: owner.key(),
            state: ResourceState::Ready(resource),
        });
        ResourceLease {
            identity,
            tx: self.inner.drop_tx.clone(),
        }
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

async fn cleanup_one(inner: &Arc<RegistryInner>, identity: Arc<ResourceIdentity>) -> CleanupReport {
    let (mut receipt, waiters) = {
        let mut entries = inner.entries.lock().expect("resources");
        let Some(entry) = entries
            .iter_mut()
            .find(|entry| Arc::ptr_eq(&entry.identity, &identity))
        else {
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
            let identity = Arc::clone(&identity);
            tokio::spawn(async move {
                let report = finish_one(&inner, identity, key, resource).await;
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
                unconfirmed: vec![identity.id],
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
            .map(|entry| Arc::clone(&entry.identity))
            .collect::<Vec<_>>()
    };
    let mut report = CleanupReport::default();
    for identity in taken {
        merge(&mut report, cleanup_one(inner, identity).await);
    }
    report
}

async fn finish_one(
    inner: &RegistryInner,
    identity: Arc<ResourceIdentity>,
    key: String,
    mut resource: Box<dyn OwnedResource>,
) -> CleanupReport {
    let mut report = CleanupReport::default();
    let id = identity.id;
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
        if let Some(entry) = entries
            .iter_mut()
            .find(|entry| Arc::ptr_eq(&entry.identity, &identity))
        {
            entry.state = ResourceState::Ready(resource);
        } else {
            entries.push(Entry {
                identity,
                key,
                state: ResourceState::Ready(resource),
            });
        }
    } else {
        inner
            .entries
            .lock()
            .expect("resources")
            .retain(|entry| !Arc::ptr_eq(&entry.identity, &identity));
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

/// One foreground turn. Drop sends `ReleaseTurn`.
///
/// The lifecycle receipt owner holds this until the final write is confirmed
/// or the physical transport and actor are confirmed stopped.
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
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        let _ = (&self.owner, &self.prompt_id, self.generation);
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

#[cfg(test)]
mod registry_identity_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Semaphore;

    struct FakeResource {
        calls: Arc<AtomicUsize>,
        started: Arc<Semaphore>,
        proceed: Arc<Semaphore>,
        fail_first: bool,
    }

    #[async_trait]
    impl OwnedResource for FakeResource {
        async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.add_permits(1);
            self.proceed.acquire().await.unwrap().forget();
            if self.fail_first && call == 0 {
                Err(ResourceCleanupError::new(ResourceId::raw_zero(), "retry"))
            } else {
                Ok(())
            }
        }
    }

    struct FakeHandle {
        calls: Arc<AtomicUsize>,
        started: Arc<Semaphore>,
        proceed: Arc<Semaphore>,
    }

    impl FakeHandle {
        async fn wait_started(&self) {
            tokio::time::timeout(Duration::from_secs(5), self.started.acquire())
                .await
                .expect("cleanup did not start")
                .unwrap()
                .forget();
        }
    }

    fn fake(fail_first: bool, permits: usize) -> (Box<dyn OwnedResource>, FakeHandle) {
        let handle = FakeHandle {
            calls: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Semaphore::new(0)),
            proceed: Arc::new(Semaphore::new(permits)),
        };
        let resource = FakeResource {
            calls: Arc::clone(&handle.calls),
            started: Arc::clone(&handle.started),
            proceed: Arc::clone(&handle.proceed),
            fail_first,
        };
        (Box::new(resource), handle)
    }

    fn registry() -> Arc<ResourceRegistry> {
        ResourceRegistry::with_cleanup_hard(
            ConnectionId::fresh(),
            CancellationToken::new(),
            Duration::from_secs(30),
        )
    }

    #[tokio::test]
    async fn colliding_ids_keep_owners_and_retry_resources_separate() {
        let registry = registry();
        let owner_a = ResourceOwner::new(registry.connection(), "a");
        let owner_b = ResourceOwner::new(registry.connection(), "b");
        let id = ResourceId(42);
        let (a, a_handle) = fake(false, 1);
        let (b, b_handle) = fake(true, 2);
        let _a_lease = registry.register_with_id(owner_a.clone(), a, id);
        let _b_lease = registry.register_with_id(owner_b.clone(), b, id);

        let failed = registry.cleanup(owner_b.clone()).await;
        assert_eq!(failed.failed.len(), 1);
        assert_eq!(failed.failed[0].resource, id);
        assert_eq!(registry.live_count(), 2);
        assert_eq!(a_handle.calls.load(Ordering::SeqCst), 0);
        assert_eq!(b_handle.calls.load(Ordering::SeqCst), 1);

        let retry = registry.cleanup(owner_b).await;
        assert_eq!(retry.confirmed, 1);
        assert!(retry.failed.is_empty());
        assert_eq!(registry.live_identities(), vec![owner_a.key()]);
        assert_eq!(a_handle.calls.load(Ordering::SeqCst), 0);
        assert_eq!(registry.cleanup(owner_a).await.confirmed, 1);
        assert_eq!(a_handle.calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_handle.calls.load(Ordering::SeqCst), 2);
        assert_eq!(registry.live_count(), 0);
    }

    #[tokio::test]
    async fn colliding_ids_in_one_owner_snapshot_clean_each_resource() {
        let registry = registry();
        let owner = ResourceOwner::new(registry.connection(), "same-owner");
        let (a, a_handle) = fake(false, 1);
        let (b, b_handle) = fake(false, 1);
        let _a_lease = registry.register_with_id(owner.clone(), a, ResourceId(7));
        let _b_lease = registry.register_with_id(owner.clone(), b, ResourceId(7));

        let report = registry.cleanup(owner).await;
        assert_eq!(report.confirmed, 2);
        assert_eq!(a_handle.calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_handle.calls.load(Ordering::SeqCst), 1);
        assert_eq!(registry.live_count(), 0);
    }

    #[tokio::test]
    async fn colliding_registration_does_not_share_receipt_or_late_success() {
        let registry = registry();
        let owner_a = ResourceOwner::new(registry.connection(), "a");
        let owner_b = ResourceOwner::new(registry.connection(), "b");
        let (a, a_handle) = fake(false, 0);
        let (b, b_handle) = fake(false, 1);
        let _a_lease = registry.register_with_id(owner_a.clone(), a, ResourceId(9));
        let first = tokio::spawn({
            let registry = Arc::clone(&registry);
            let owner = owner_a.clone();
            async move { registry.cleanup(owner).await }
        });
        a_handle.wait_started().await;
        let _b_lease = registry.register_with_id(owner_b.clone(), b, ResourceId(9));
        let second = tokio::spawn({
            let registry = Arc::clone(&registry);
            let owner = owner_a.clone();
            async move { registry.cleanup(owner).await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while registry.cleanup_waiters(&owner_a) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup callers did not share the receipt");
        assert_eq!(registry.cleanup_waiters(&owner_b), 0);
        assert_eq!(a_handle.calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_handle.calls.load(Ordering::SeqCst), 0);
        a_handle.proceed.add_permits(1);
        assert_eq!(first.await.unwrap().confirmed, 1);
        assert_eq!(second.await.unwrap().confirmed, 1);
        assert_eq!(registry.live_identities(), vec![owner_b.key()]);
        assert_eq!(registry.cleanup(owner_b).await.confirmed, 1);
        assert_eq!(b_handle.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn colliding_resources_have_independent_active_receipts() {
        let registry = registry();
        let owner_a = ResourceOwner::new(registry.connection(), "a");
        let owner_b = ResourceOwner::new(registry.connection(), "b");
        let (a, a_handle) = fake(false, 0);
        let (b, b_handle) = fake(false, 0);
        let _a_lease = registry.register_with_id(owner_a.clone(), a, ResourceId(10));
        let _b_lease = registry.register_with_id(owner_b.clone(), b, ResourceId(10));
        let first = tokio::spawn({
            let registry = Arc::clone(&registry);
            let owner = owner_a.clone();
            async move { registry.cleanup(owner).await }
        });
        a_handle.wait_started().await;
        let second = tokio::spawn({
            let registry = Arc::clone(&registry);
            let owner = owner_b.clone();
            async move { registry.cleanup(owner).await }
        });
        b_handle.wait_started().await;
        assert_eq!(registry.cleanup_waiters(&owner_a), 1);
        assert_eq!(registry.cleanup_waiters(&owner_b), 1);
        b_handle.proceed.add_permits(1);
        assert_eq!(second.await.unwrap().confirmed, 1);
        assert_eq!(registry.live_identities(), vec![owner_a.key()]);
        a_handle.proceed.add_permits(1);
        assert_eq!(first.await.unwrap().confirmed, 1);
        assert_eq!(registry.live_count(), 0);
    }

    #[tokio::test]
    async fn late_lease_drop_does_not_clean_replacement_and_current_drop_does() {
        let registry = registry();
        let old_owner = ResourceOwner::new(registry.connection(), "old");
        let new_owner = ResourceOwner::new(registry.connection(), "new");
        let sentinel_owner = ResourceOwner::new(registry.connection(), "sentinel");
        let (old, _) = fake(false, 1);
        let old_lease = registry.register_with_id(old_owner.clone(), old, ResourceId(11));
        assert_eq!(registry.cleanup(old_owner).await.confirmed, 1);

        let (new, new_handle) = fake(false, 0);
        let new_lease = registry.register_with_id(new_owner.clone(), new, ResourceId(11));
        let (sentinel, sentinel_handle) = fake(false, 1);
        let sentinel_lease = registry.register_with_id(sentinel_owner, sentinel, ResourceId(12));
        drop(old_lease);
        drop(sentinel_lease);
        sentinel_handle.wait_started().await;
        assert_eq!(new_handle.calls.load(Ordering::SeqCst), 0);
        assert!(registry.live_identities().contains(&new_owner.key()));

        drop(new_lease);
        new_handle.wait_started().await;
        assert_eq!(new_handle.calls.load(Ordering::SeqCst), 1);
        let receipt = tokio::spawn({
            let registry = Arc::clone(&registry);
            let owner = new_owner.clone();
            async move { registry.cleanup(owner).await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while registry.cleanup_waiters(&new_owner) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop cleanup did not share its receipt");
        new_handle.proceed.add_permits(1);
        assert_eq!(receipt.await.unwrap().confirmed, 1);
        assert_eq!(registry.live_count(), 0);
    }
}
