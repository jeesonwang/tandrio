//! A directory belongs to a single live agent tree. It only holds weak
//! references. Execution callbacks never look up a task by agent path.
use super::*;
use crate::task_logs::PreparedLogs;
use std::sync::Weak;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OwnerKey {
    pub session_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransferError {
    #[error("session instance unavailable or replaced")]
    Unavailable,
    #[error("requires a live direct parent in the same session tree")]
    Denied,
    #[error("task is no longer a transferable running task")]
    Changed,
    #[error("the task log advanced after transfer preparation")]
    LogAdvanced,
    #[error("receiver has insufficient background task capacity")]
    Capacity,
    #[error("cannot preserve the task log at the receiver")]
    Storage,
}

struct Resident {
    key: OwnerKey,
    parent: Option<String>,
    tasks: Weak<TaskRegistry>,
}

#[derive(Default)]
struct DirectoryState {
    live: HashMap<String, Resident>,
}

impl DirectoryState {
    fn resident(&self, key: &OwnerKey) -> Result<Arc<TaskRegistry>, TransferError> {
        self.live
            .get(&key.session_id)
            .filter(|r| r.key == *key)
            .and_then(|r| r.tasks.upgrade())
            .ok_or(TransferError::Unavailable)
    }

    fn pair(
        &self,
        from: &OwnerKey,
        to: &OwnerKey,
    ) -> Result<(Arc<TaskRegistry>, Arc<TaskRegistry>), TransferError> {
        let src = self.resident(from)?;
        let dst = self.resident(to)?;
        if self.live[&from.session_id].parent.as_ref() != Some(&to.session_id)
            || Arc::ptr_eq(&src, &dst)
            || Arc::ptr_eq(&src.inner, &dst.inner)
        {
            return Err(TransferError::Denied);
        }
        Ok((src, dst))
    }
}

#[derive(Default)]
pub struct TaskDirectory(Mutex<DirectoryState>, Arc<()>);

fn transferable(inner: &RegistryInner, id: &str, from: &OwnerKey) -> bool {
    inner.owner_session_id.as_ref() == Some(&from.session_id)
        && inner
            .owned_running(id)
            .is_some_and(|task| task.provenance.is_some())
        && inner.unobserved.contains(id)
}

fn available(inner: &RegistryInner, key: &OwnerKey) -> bool {
    inner.owner_session_id.as_ref() == Some(&key.session_id)
        && !inner.shutting_down
        && inner.command_pauses == 0
        && !inner
            .log_store
            .as_ref()
            .is_some_and(|s| s.recovery_pending())
}

// The host records request provenance before sampling. A tool can only look
// up a registered entry. In particular, a missing entry is never a snapshot.
#[derive(Default)]
pub(super) struct StopRequests {
    requests: std::collections::VecDeque<(String, HashMap<String, StopEntry>)>,
}

struct StopEntry {
    instance: Weak<Notify>,
    alert: Option<StallEvidence>,
    basis: StopBasis,
}

enum StopBasis {
    Unbound,
    // This request may observe an existing model stop, never initiate one.
    Join,
    Version(u64),
    Refresh {
        at_receipt: Option<u64>,
        result: watch::Receiver<Option<u64>>,
    },
    Refused,
}

impl StopRequests {
    pub(super) fn can_join(&self, request: &str, id: &str) -> bool {
        self.entry(request, id)
            .is_some_and(|entry| matches!(entry.basis, StopBasis::Join))
    }

    pub(super) fn accepted(&mut self, request: &str, id: &str) {
        if let Some(entry) = self
            .requests
            .iter_mut()
            .rev()
            .find(|(r, _)| r == request)
            .and_then(|(_, entries)| entries.get_mut(id))
        {
            entry.basis = StopBasis::Join;
        }
    }

    fn entry(&self, request: &str, id: &str) -> Option<&StopEntry> {
        self.requests
            .iter()
            .rev()
            .find(|(r, _)| r == request)?
            .1
            .get(id)
    }

    pub(super) fn forget_task(&mut self, id: &str) {
        for (_, entries) in &mut self.requests {
            entries.remove(id);
        }
    }

    pub(super) fn correlates(
        &self,
        request: &str,
        id: &str,
        view: &StallView,
        task: &BackgroundTask,
    ) -> bool {
        self.entry(request, id).is_some_and(|entry| {
            entry.instance.ptr_eq(&Arc::downgrade(&task.stop_notify))
                && entry.alert.as_ref() == view.get(id)
        })
    }

    pub(super) fn valid_progress(&self, request: &str, id: &str, task: &BackgroundTask) -> bool {
        let Some(entry) = self.entry(request, id) else {
            return false;
        };
        let version = match &entry.basis {
            StopBasis::Version(version) => Some(*version),
            StopBasis::Refresh { at_receipt, result } => {
                // The timer may have established the first baseline while
                // our refresh waited for the sampling mutex.
                let pinned = at_receipt.or(task.activity.initial_snapshot_version);
                if *result.borrow() != pinned {
                    return false;
                }
                pinned
            }
            _ => None,
        };
        task.activity.known
            && version == Some(task.activity.version)
            && (entry.alert.is_none() || task.activity.alert)
    }
}

impl TaskRegistry {
    /// Called with the exact alert projection about to be submitted, including
    /// an explicitly empty projection. Replays cannot replace the first one.
    pub fn bind_stop_request(&self, request: &str, view: &StallView) {
        let mut inner = self.inner.lock().unwrap();
        if request.is_empty()
            || inner.shutting_down
            || inner.command_pauses != 0
            || inner
                .stop_requests
                .requests
                .iter()
                .any(|(r, _)| r == request)
        {
            return;
        }
        let entries = inner
            .tasks
            .iter()
            .filter_map(|(id, task)| {
                if inner.owner_session_id.as_ref()? != task.owner_session_id.as_ref()?
                    || !task.origin_branch_active.load(Ordering::Acquire)
                    || *task.phase.lock().unwrap() == TaskPhase::Terminal
                {
                    return None;
                }
                let alert = view.get(id).cloned();
                let basis = match &alert {
                    Some(e)
                        if task.stall_evidence(id).is_some_and(|current| {
                            e.task_id == *id
                                && e.owner_session_id == current.owner_session_id
                                && e.progress_version == current.progress_version
                                && e.stall_count > 0
                                && e.stall_count <= current.stall_count
                        }) =>
                    {
                        StopBasis::Version(e.progress_version)
                    }
                    Some(_) => StopBasis::Refused,
                    None if *task.stop_intent.lock().unwrap() == Some(StopOrigin::Model) => {
                        StopBasis::Join
                    }
                    None => StopBasis::Unbound,
                };
                Some((
                    id.clone(),
                    StopEntry {
                        instance: Arc::downgrade(&task.stop_notify),
                        alert,
                        basis,
                    },
                ))
            })
            .collect();
        // Suppress failed handoffs across retries of this answer only. A new
        // submission can reconsider storage after the earlier failure.
        inner.declined_transfers.clear();
        let requests = &mut inner.stop_requests.requests;
        requests.push_back((request.to_owned(), entries));
        if requests.len() > MAX_UNDELIVERED_TASKS {
            requests.pop_front();
        }
    }

    /// Synchronous at receipt, before a streamed or wrapped call can queue.
    /// Snapshot backends share one bounded refresh even on duplicate delivery.
    pub fn bind_stop_call(&self, request: &str, id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let live = inner.owned_stoppable(id).map(|t| {
            (
                t.activity.sampling.is_some(),
                t.activity.known,
                t.activity.version,
            )
        });
        let Some(entry) = inner
            .stop_requests
            .requests
            .iter_mut()
            .rev()
            .find(|(r, _)| r == request)
            .and_then(|(_, entries)| entries.get_mut(id))
        else {
            return;
        };
        if !matches!(entry.basis, StopBasis::Unbound) {
            return;
        }
        entry.basis = match live {
            Some((false, true, version)) => StopBasis::Version(version),
            Some((true, known, at_receipt)) => {
                let (tx, rx) = watch::channel(None);
                let registry = Arc::downgrade(&self.inner);
                let id = id.to_owned();
                tokio::spawn(async move {
                    let refreshed = Self::sample_output(&registry, &id).await;
                    tx.send_replace(refreshed);
                });
                StopBasis::Refresh {
                    at_receipt: known.then_some(at_receipt),
                    result: rx,
                }
            }
            _ => StopBasis::Refused,
        };
    }

    pub async fn prepare_stop_call(&self, request: &str, id: &str) {
        self.bind_stop_call(request, id);
        let mut refresh = {
            let inner = self.inner.lock().unwrap();
            match inner
                .stop_requests
                .entry(request, id)
                .map(|entry| &entry.basis)
            {
                Some(StopBasis::Refresh { result, .. }) => result.clone(),
                _ => return,
            }
        };
        let _ = refresh.wait_for(Option::is_some).await;
    }

    /// The model-facing stop path. Only an entry captured by this registry
    /// before submission can authorize a signal.
    pub async fn stop_for_request(
        &self,
        id: &str,
        request: Option<&str>,
        view: &StallView,
    ) -> Result<KillOutcome, TaskProgress> {
        if let Some(request) = request {
            self.prepare_stop_call(request, id).await;
            // Refresh again immediately before checking progress and recording
            // intent. No registry lock spans a backend call.
            let joining = self
                .inner
                .lock()
                .unwrap()
                .stop_requests
                .can_join(request, id);
            if !joining {
                Self::sample_output(&Arc::downgrade(&self.inner), id).await;
            }
        }
        self.kill_inner(
            id,
            StopOrigin::Model,
            Some((request.unwrap_or_default(), view)),
            None,
        )
        .await
    }
}

impl TaskDirectory {
    pub fn bind(&self, key: OwnerKey, parent: Option<String>, tasks: &Arc<TaskRegistry>) {
        let mut state = self.0.lock().unwrap();
        {
            let mut inner = tasks.inner.lock().unwrap();
            if inner
                .directory
                .upgrade()
                .is_some_and(|tag| !Arc::ptr_eq(&tag, &self.1))
                || inner
                    .owner_session_id
                    .as_ref()
                    .is_some_and(|owner| owner != &key.session_id)
            {
                return;
            }
            inner.directory = Arc::downgrade(&self.1);
        }
        if let Some(resident) = state.live.get(&key.session_id) {
            if let Some(old) = resident.tasks.upgrade() {
                let mut inner = old.inner.lock().unwrap();
                inner.stop_requests = Default::default();
                if resident.key != key || !Arc::ptr_eq(&old, tasks) {
                    inner.withdraw_handoffs();
                }
            }
        }
        state.live.insert(
            key.session_id.clone(),
            Resident {
                key,
                parent,
                tasks: Arc::downgrade(tasks),
            },
        );
    }

    pub fn lookup(&self, id: &str) -> Option<OwnerKey> {
        self.0.lock().unwrap().live.values().find_map(|r| {
            let registry = r.tasks.upgrade()?;
            let present = registry.inner.lock().unwrap().tasks.contains_key(id);
            present.then(|| r.key.clone())
        })
    }

    pub fn storage_declined(&self, id: &str, from: &OwnerKey) -> bool {
        self.0.lock().unwrap().resident(from).is_ok_and(|registry| {
            registry
                .inner
                .lock()
                .unwrap()
                .declined_transfers
                .contains(id)
        })
    }

    pub fn receiver(&self, id: &str, from: &OwnerKey) -> Option<OwnerKey> {
        let state = self.0.lock().unwrap();
        let parent = state.live.get(&from.session_id)?.parent.as_ref()?;
        let to = &state.live.get(parent)?.key;
        let (src, dst) = state.pair(from, to).ok()?;
        let a = src.inner.lock().unwrap();
        let b = dst.inner.lock().unwrap();
        (available(&a, from) && available(&b, to) && transferable(&a, id, from)).then(|| to.clone())
    }

    pub fn reserve_transfer(
        self: &Arc<Self>,
        ids: &[String],
        from: &OwnerKey,
        to: &OwnerKey,
    ) -> Result<TransferReservation, TransferError> {
        let [id] = ids else {
            return Err(TransferError::Denied);
        };
        let (src, dst) = self.0.lock().unwrap().pair(from, to)?;
        let supervisor = src.inner.lock().unwrap().supervisor.clone();
        self.check_receiver(supervisor.as_ref(), from)?;
        let state = self.0.lock().unwrap();
        let (current_src, current_dst) = state.pair(from, to)?;
        if !Arc::ptr_eq(&src, &current_src) || !Arc::ptr_eq(&dst, &current_dst) {
            return Err(TransferError::Unavailable);
        }
        let a = src.inner.lock().unwrap();
        let mut b = dst.inner.lock().unwrap();
        if !available(&a, from) || !available(&b, to) {
            return Err(TransferError::Unavailable);
        }
        if !transferable(&a, id, from) || b.tasks.contains_key(id) {
            return Err(TransferError::Changed);
        }
        if a.log_store.is_some() != b.log_store.is_some() {
            return Err(TransferError::Storage);
        }
        if b.active_count + b.incoming >= MAX_ACTIVE_TASKS
            || b.undelivered_count + b.incoming >= MAX_UNDELIVERED_TASKS
        {
            return Err(TransferError::Capacity);
        }
        b.incoming += 1;
        Ok(TransferReservation {
            commit_id: uuid::Uuid::now_v7().to_string(),
            directory: self.clone(),
            from: from.clone(),
            to: to.clone(),
            src: src.clone(),
            dst: dst.clone(),
            id: id.clone(),
            failed_turn: false,
            takeover: Mutex::new(Ok(None)),
            cancel_epochs: (a.cancel_epoch, b.cancel_epoch),
            supervisor,
            logs: a.log_store.clone().zip(b.log_store.clone()),
            prepared: Mutex::new(None),
            committed: AtomicBool::new(false),
            declined: AtomicBool::new(false),
        })
    }
    // Never call into the tree while holding a directory or registry lock.
    fn check_receiver(
        self: &Arc<Self>,
        supervisor: Option<&Arc<dyn TaskSupervisor>>,
        from: &OwnerKey,
    ) -> Result<(), TransferError> {
        let Some(supervisor) = supervisor else {
            return Ok(());
        };
        let (directory, current) = supervisor.fallback_context().ok_or(TransferError::Denied)?;
        if !Arc::ptr_eq(self, &directory) || &current != from {
            return Err(TransferError::Unavailable);
        }
        Ok(())
    }
}

pub struct TransferReservation {
    pub commit_id: String,
    directory: Arc<TaskDirectory>,
    pub from: OwnerKey,
    pub to: OwnerKey,
    src: Arc<TaskRegistry>,
    dst: Arc<TaskRegistry>,
    id: String,
    failed_turn: bool,
    takeover: Mutex<Result<Option<(String, u64)>, TransferError>>,
    cancel_epochs: (u64, u64),
    supervisor: Option<Arc<dyn TaskSupervisor>>,
    logs: Option<(Arc<TaskLogStore>, Arc<TaskLogStore>)>,
    prepared: Mutex<Option<PreparedLogs>>,
    committed: AtomicBool,
    declined: AtomicBool,
}

impl Drop for TransferReservation {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::Acquire) {
            self.dst.inner.lock().unwrap().incoming -= 1;
        }
    }
}

impl TransferReservation {
    /// Only the host's abnormal turn boundary can skip the first stall
    /// reminder. Owner, instance, cancellation and log checks still apply.
    #[must_use]
    pub fn for_failed_turn(mut self) -> Self {
        self.failed_turn = true;
        self
    }

    pub fn decline(&self) {
        let state = self.directory.0.lock().unwrap();
        if !self.committed.load(Ordering::Acquire)
            && state
                .resident(&self.from)
                .is_ok_and(|src| Arc::ptr_eq(&src, &self.src))
        {
            self.declined.store(true, Ordering::Release);
            self.src
                .inner
                .lock()
                .unwrap()
                .declined_transfers
                .insert(self.id.clone());
        }
    }

    /// Refresh outside the inbox lock. Commit checks both bound instances
    /// again under the directory lock without re-entering the tree.
    pub fn recheck_receiver(&self) -> Result<(), TransferError> {
        let result = self
            .directory
            .check_receiver(self.supervisor.as_ref(), &self.from);
        *self.takeover.lock().unwrap() = result.map(|()| None);
        result
    }

    /// Set the current direct parent's delegation while holding the inbox
    /// lock. An idle or unrelated parent clears any earlier candidate. This
    /// cannot overturn a failed receiver check.
    pub fn set_takeover_turn_at_commit(&self, turn: Option<(String, u64)>) {
        if let Ok(current) = self.takeover.lock().unwrap().as_mut() {
            *current = turn;
        }
    }

    /// Called after releasing admission locks and before acknowledging the
    /// turn. Metadata writers independently publish the same decision first.
    pub async fn publish(&self) -> Result<(), TransferError> {
        if !self.committed.load(Ordering::Acquire) {
            return Err(TransferError::Changed);
        }
        let publish = self
            .prepared
            .lock()
            .unwrap()
            .as_ref()
            .map(PreparedLogs::publisher);
        if let Some(publish) = publish {
            tokio::task::spawn_blocking(publish)
                .await
                .map_err(|_| TransferError::Storage)?
                .map_err(|_| TransferError::Storage)?;
        }
        Ok(())
    }

    pub async fn prepare(&self) -> Result<(), TransferError> {
        if let Some((src, dst)) = &self.logs {
            let logs = src
                .prepare_transfer(
                    dst,
                    std::slice::from_ref(&self.id),
                    &self.commit_id,
                    &self.to.session_id,
                )
                .await
                .map_err(|_| TransferError::Storage)?;
            *self.prepared.lock().unwrap() = Some(logs);
        }
        self.recheck_receiver()
    }

    /// Lock order: tree/inbox, directory, child registry, parent registry,
    /// log ledgers. No filesystem work or async callbacks under these locks.
    /// A false freeze leaves every resource at its original owner.
    pub fn commit_at(
        &self,
        registry: &TaskRegistry,
        revision: u64,
        freeze: impl FnOnce() -> bool,
    ) -> Result<(), TransferError> {
        // One inbox probe belongs to one commit attempt. Never re-enter the
        // supervisor or carry a stale turn through a failed freeze.
        let takeover = self
            .takeover
            .lock()
            .unwrap()
            .as_mut()
            .map_err(|e| *e)?
            .take();
        let state = self.directory.0.lock().unwrap();
        let (src, dst) = state.pair(&self.from, &self.to)?;
        if !Arc::ptr_eq(&src, &self.src)
            || !Arc::ptr_eq(&dst, &self.dst)
            || !Arc::ptr_eq(&src.inner, &registry.inner)
        {
            return Err(TransferError::Unavailable);
        }
        let mut a = src.inner.lock().unwrap();
        let mut b = dst.inner.lock().unwrap();
        if a.revision != revision
            || self.cancel_epochs != (a.cancel_epoch, b.cancel_epoch)
            || !available(&a, &self.from)
            || !available(&b, &self.to)
            || self.committed.load(Ordering::Acquire)
            || self.declined.load(Ordering::Acquire)
        {
            return Err(TransferError::Changed);
        }
        let id = &self.id;
        let same_supervisor = match (&a.supervisor, &self.supervisor) {
            (Some(current), Some(expected)) => Arc::ptr_eq(current, expected),
            (None, None) => true,
            _ => false,
        };
        if !transferable(&a, id, &self.from)
            || b.tasks.contains_key(id)
            || a.declined_transfers.contains(id)
            || !same_supervisor
        {
            return Err(TransferError::Changed);
        }
        // Stall timers and real output need not change the registry revision.
        // Recheck the current silence round while both registries are locked.
        // Output clears the round's reminder, a repeat alert does not.
        if !self.failed_turn
            && a.tasks.get(id).is_some_and(|task| {
                let progress = &task.activity;
                progress.known && progress.alert && !progress.reminded
            })
        {
            return Err(TransferError::Changed);
        }
        match (&self.logs, &a.log_store, &b.log_store) {
            (Some((old, new)), Some(s), Some(t)) if Arc::ptr_eq(old, s) && Arc::ptr_eq(new, t) => {
                let mut prep = self.prepared.lock().unwrap();
                s.transfer_logs(
                    t,
                    prep.as_mut().ok_or(TransferError::Storage)?,
                    &self.to.session_id,
                    &self.commit_id,
                    freeze,
                )?;
            }
            (None, None, None) => {
                if !freeze() {
                    return Err(TransferError::Changed);
                }
            }
            _ => return Err(TransferError::Storage),
        }
        let mut task = a.tasks.remove(id).unwrap();
        task.owner_session_id = Some(self.to.session_id.clone());
        if task.pgid > 1 {
            a.native_reaps.retain(|r| {
                if r.task_id.as_ref() == Some(id) && !r.token.is_cancelled() {
                    b.native_reaps.push(r.clone());
                    false
                } else {
                    true
                }
            });
        }
        a.forwarded.insert(id.clone(), (*dst).clone());
        a.stop_requests.forget_task(id);
        a.unobserved.remove(id);
        a.retained.remove(id);
        a.takeover_turns.remove(id);
        if let Some(turn) = takeover {
            b.takeover_turns.insert(id.clone(), turn);
        }
        task.activity.observed_stall = 0;
        task.activity.wake_consumed = false;
        b.unobserved.insert(id.clone());
        a.received.remove(id);
        // Publish the parent inbox under the same locks as ownership. The
        // lifecycle event is a prompt to drain it, never the source of truth.
        b.received.insert(
            id.clone(),
            ReceivedHandoff {
                receipt: protocol::TransferReceipt {
                    commit_id: self.commit_id.clone(),
                    previous_session_id: self.from.session_id.clone(),
                    owner_session_id: self.to.session_id.clone(),
                    task: protocol::BackgroundTaskReportEntry {
                        task_id: id.clone(),
                        origin_session_id: task
                            .provenance
                            .as_ref()
                            .map(|p| p.origin_session_id.clone()),
                        origin_agent_path: task
                            .provenance
                            .as_ref()
                            .map(|p| p.origin_agent_path.clone()),
                        status: protocol::BackgroundReportStatus::Running,
                        phase: Some(protocol::BackgroundReportPhase::Running),
                        command_summary: Some(protocol::background_command_summary(&task.command)),
                        exit_code: None,
                        signal: None,
                        termination_reason: None,
                        cleanup_unconfirmed: false,
                        output_drain_incomplete: false,
                    },
                },
                notice: HandoffNotice::Pending,
            },
        );
        dst.monitor_output(id, &task);
        if let Some(sink) = &b.event_sink {
            sink.emit_started(TaskStartEvent {
                id: id.clone(),
                origin: task.registration.origin,
                detached: false,
                command: task.command.clone(),
                description: task.description.clone(),
                cwd: task.cwd.clone(),
                started_at_ms: task.started_at_ms,
                tool_call_id: task.tool_call_id.clone(),
                owner_session_id: task.owner_session_id.clone(),
            });
        }
        task.notify.notify_waiters();
        let alert = task.activity.alert;
        b.tasks.insert(id.clone(), task);
        if alert {
            dst.stall_notify.notify_waiters();
        }
        a.active_count -= 1;
        a.undelivered_count -= 1;
        b.incoming -= 1;
        b.active_count += 1;
        b.undelivered_count += 1;
        a.revision = a.revision.wrapping_add(1);
        b.revision = b.revision.wrapping_add(1);
        self.committed.store(true, Ordering::Release);
        // Only metadata is retried. The new registry and terminal waiter
        // remain authoritative even while the sidecar writer is unavailable.
        if let Some((src, dst)) = self.logs.clone() {
            tokio::spawn(async move {
                for store in [dst, src] {
                    for attempt in 0..3 {
                        if store.sync_meta().await.is_ok() {
                            break;
                        }
                        if attempt == 2 {
                            tracing::warn!("service handoff metadata pending");
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            });
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn tree(
        child: &Arc<TaskRegistry>,
        parent: &Arc<TaskRegistry>,
    ) -> (Arc<TaskDirectory>, OwnerKey, OwnerKey) {
        let d = Arc::new(TaskDirectory::default());
        let from = OwnerKey {
            session_id: "child".into(),
            generation: 1,
        };
        let to = OwnerKey {
            session_id: "root".into(),
            generation: 1,
        };
        d.bind(from.clone(), Some("root".into()), child);
        d.bind(to.clone(), None, parent);
        (d, from, to)
    }
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn pair() -> (Arc<TaskRegistry>, Arc<TaskRegistry>) {
        let child = Arc::new(TaskRegistry::new());
        let parent = Arc::new(TaskRegistry::new());
        child.set_owner_session_id("child");
        parent.set_owner_session_id("root");
        (child, parent)
    }

    fn service(child: &TaskRegistry, pgid: i32) -> String {
        child.register_reserved(
            child
                .reserve_capacity()
                .unwrap()
                .with_origin(TaskOriginRef {
                    origin_session_id: "child".into(),
                    origin_agent_path: "/root/worker".into(),
                    started_turn_id: "launch".into(),
                    generation: 1,
                }),
            "service".into(),
            pgid,
            Arc::new(Mutex::new(String::new())),
            None,
        )
    }

    #[tokio::test]
    async fn bg_p1_owner_capacity() {
        let (child, parent) = pair();
        let id = service(&child, 0);
        let mut slots: Vec<_> = (0..MAX_ACTIVE_TASKS)
            .map(|_| parent.reserve_capacity().unwrap())
            .collect();
        assert!(parent.reserve_capacity().is_err());
        assert!(child.snapshot(&id).is_some());
        let (dir, from, to) = tree(&child, &parent);
        let reserve = || dir.reserve_transfer(std::slice::from_ref(&id), &from, &to);
        assert_eq!(dir.receiver(&id, &from), Some(to.clone()));
        assert!(matches!(reserve(), Err(TransferError::Capacity)));
        slots.pop();
        let pending = reserve().unwrap();
        assert_eq!(dir.lookup(&id), Some(from.clone()));
        // A pending transfer must hold the last receiver slot.
        assert!(parent.reserve_capacity().is_err());
        drop(pending);
        assert!(parent.reserve_capacity().is_ok());
        let pending = reserve().unwrap();
        dir.bind(
            OwnerKey {
                generation: 2,
                ..to.clone()
            },
            None,
            &parent,
        );
        assert!(pending
            .commit_at(&child, child.versioned_records().0, || true)
            .is_err());
        assert!(child.snapshot(&id).is_some());
        assert!(parent.snapshot(&id).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bg_p1_owner_lifetime() {
        use crate::{process_group::*, TaskLogConfig, TaskLogStore};
        let dir = tempfile::tempdir().unwrap();
        let (child, parent) = pair();
        for r in [&child, &parent] {
            r.set_log_store(Arc::new(
                TaskLogStore::new_persistent(
                    dir.path().join(r.owner_session_id().unwrap()),
                    TaskLogConfig::default(),
                )
                .unwrap(),
            ));
        }
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        let (pending, group) = child.track_spawn().unwrap();
        let (mut guard, _out, _err) = spawn_tracked_pgid_leader(cmd, pending).unwrap();
        group.store(guard.pgid(), Ordering::Release);
        let pgid = guard.pgid();
        let id = service(&child, pgid);
        let stop = child.stop_notify(&id).unwrap();
        let waiter = tokio::spawn({
            let child = child.clone();
            let id = id.clone();
            async move {
                stop.notified().await;
                let _ = terminate_controlled_pgid(&mut guard, true).await;
                child.commit_terminal(&id, TerminationReason::SessionClosed, false, false, None);
            }
        });
        child.attach_waiter(&id, waiter);
        child.append_log_chunk(&id, b"before ");
        let (directory, from, to) = tree(&child, &parent);
        let reservation = directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap();
        reservation.prepare().await.unwrap();
        reservation
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        assert_eq!(directory.lookup(&id), Some(to));
        assert_eq!(child.undelivered_count(), 0);
        assert_eq!(parent.undelivered_count(), 1);
        let report = child.shutdown_all_bounded(Duration::from_secs(2)).await;
        assert!(!report.timed_out);
        assert!(parent.snapshot(&id).is_some());
        assert!(!group_is_gone(pgid));
        assert_eq!(child.kill(&id).await, KillOutcome::NotFound);
        child.append_log_chunk(&id, b"after");
        parent.log_store().unwrap().flush().await.unwrap();
        assert_eq!(
            parent.read_task_log_page(&id, 0, 100).unwrap().content,
            "before after"
        );
        assert!(child.read_task_log_page(&id, 0, 100).is_err());
        assert!(
            !parent
                .shutdown_all_bounded(Duration::from_secs(2))
                .await
                .timed_out
        );
        assert_eq!(
            parent.record_snapshot(&id).unwrap().termination,
            Some(TerminationReason::SessionClosed)
        );
        assert!(group_is_gone(pgid));
    }

    #[tokio::test]
    async fn bg_p1_b04_nested_handoff_recovers_only_final_owner() {
        let dir = tempfile::tempdir().unwrap();
        let directory = Arc::new(TaskDirectory::default());
        let resident = |name: &str, generation, parent: Option<&str>| {
            let key = OwnerKey {
                session_id: name.into(),
                generation,
            };
            let path = dir.path().join(format!("{name}.jsonl"));
            let (sink, events) = TaskEventSink::channel();
            let registry = Arc::new(TaskRegistry::with_event_sink(sink));
            registry.set_owner_session_id(name);
            registry.set_log_store(Arc::new(
                TaskLogStore::new_persistent(&path, Default::default()).unwrap(),
            ));
            directory.bind(key.clone(), parent.map(str::to_owned), &registry);
            (registry, key, path, events)
        };
        let (root, top, root_path, mut root_events) = resident("root", 11, None);
        let (parent, mid, parent_path, mut parent_events) = resident("parent", 22, Some("root"));
        let (leaf, bottom, leaf_path, mut leaf_events) = resident("leaf", 33, Some("parent"));
        let origin = TaskOriginRef {
            origin_session_id: "leaf".into(),
            origin_agent_path: "/root/parent/leaf".into(),
            started_turn_id: "launch".into(),
            generation: 7,
        };
        let id = leaf.register_reserved(
            leaf.reserve_capacity().unwrap().with_origin(origin.clone()),
            "nested service".into(),
            0,
            Default::default(),
            None,
        );
        let ids = std::slice::from_ref(&id);
        let signals = count_stops(&leaf, &id);
        let started = |event: TaskLifecycleEvent, owner: &str| {
            let TaskLifecycleEvent::Started(start) = event else {
                panic!("expected start")
            };
            assert_eq!(start.id, id);
            assert_eq!(start.owner_session_id.as_deref(), Some(owner));
            start.started_at_ms
        };
        let launch = started(leaf_events.try_recv().unwrap(), "leaf");
        let early_root = sample(&root, "before-either-transfer");
        assert!(matches!(
            directory.reserve_transfer(ids, &bottom, &top),
            Err(TransferError::Denied)
        ));
        assert_eq!(directory.lookup(&id), Some(bottom.clone()));
        assert!(parent_events.try_recv().is_err() && root_events.try_recv().is_err());
        assert!(root.incoming_handoffs("root").handoffs.is_empty());
        assert!(!request(&root, &early_root, &id).await.ok);

        let mut visible = Vec::new();
        for (source, from, target, to, events, chunk) in [
            (&leaf, &bottom, &parent, &mid, &mut parent_events, "leaf\n"),
            (&parent, &mid, &root, &top, &mut root_events, "parent\n"),
        ] {
            // Execution callbacks keep using the launch registry at both hops.
            leaf.append_log_chunk(&id, chunk.as_bytes());
            let stale = sample(source, "before-giving-up");
            source.bind_stop_call("before-giving-up", &id);
            let too_early = sample(target, "before-takeover");
            assert_eq!(directory.receiver(&id, from).as_ref(), Some(to));
            let ticket = directory.reserve_transfer(ids, from, to).unwrap();
            ticket.prepare().await.unwrap();
            assert_eq!(directory.lookup(&id).as_ref(), Some(from));
            assert!(events.try_recv().is_err());
            ticket
                .commit_at(source, source.versioned_records().0, || true)
                .unwrap();
            ticket.publish().await.unwrap();
            assert_eq!(directory.lookup(&id).as_ref(), Some(to));
            assert_eq!(started(events.try_recv().unwrap(), &to.session_id), launch);
            assert!(events.try_recv().is_err());
            assert!(source.record_snapshot(&id).is_none());
            assert!(source.read_task_log_page(&id, 0, 128).is_err());
            assert!(source
                .incoming_handoffs(&from.session_id)
                .handoffs
                .is_empty());
            assert_eq!(
                (source.undelivered_count(), target.undelivered_count()),
                (0, 1)
            );
            assert_eq!(
                target.record_snapshot(&id).unwrap().provenance.as_ref(),
                Some(&origin)
            );
            let report = target.incoming_handoffs(&to.session_id);
            let [receipt] = report.handoffs.as_slice() else {
                panic!("one incoming receipt")
            };
            assert_eq!(
                report.unresolved.as_slice(),
                std::slice::from_ref(&receipt.task)
            );
            assert_eq!(receipt.task.task_id, id);
            assert_eq!(receipt.task.origin_session_id.as_deref(), Some("leaf"));
            assert_eq!(receipt.previous_session_id, from.session_id);
            assert_eq!(receipt.owner_session_id, to.session_id);
            assert_eq!(receipt.commit_id, ticket.commit_id);
            assert_eq!(target.handoff_notice_status(receipt), Some("pending"));
            assert!(!target.try_handoff_notice(receipt, || {
                visible.push(receipt.clone());
                true
            }));
            assert_eq!(target.handoff_notice_status(receipt), Some("delivered"));
            assert!(!target.try_handoff_notice(receipt, || panic!("duplicate notice")));
            assert!(!request(source, &stale, &id).await.ok);
            assert!(
                !request(source, &sample(source, "after-giving-up"), &id)
                    .await
                    .ok
            );
            assert!(!request(target, &too_early, &id).await.ok);
            assert_eq!(signals.load(Ordering::Acquire), 0);
        }
        let [first, last] = visible.as_slice() else {
            panic!("one notice per hop")
        };
        assert_ne!(first.commit_id, last.commit_id);
        assert_eq!(parent.handoff_notice_status(first), None);
        assert_eq!(root.handoff_notice_status(first), None);
        assert!(directory.receiver(&id, &top).is_none());
        assert_eq!(
            leaf.forwarded_records()[0].owner_session_id.as_deref(),
            Some("root")
        );
        assert!(!request(&root, &early_root, &id).await.ok);
        leaf.append_log_chunk(&id, b"root\n");
        assert!(request(&root, &sample(&root, "owner-close"), &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 1);
        assert_eq!(root.handoff_notice_status(last), None);
        let TaskLifecycleEvent::Completed(exit) = root_events.try_recv().unwrap() else {
            panic!("terminal notification belongs to the root")
        };
        assert_eq!(exit.id, id);
        assert_eq!(exit.snapshot.owner_session_id.as_deref(), Some("root"));
        assert_eq!(
            exit.snapshot.termination,
            Some(TerminationReason::ModelStopped)
        );
        assert!(leaf_events.try_recv().is_err() && parent_events.try_recv().is_err());
        assert!(root_events.try_recv().is_err());

        for registry in [&leaf, &parent, &root] {
            let store = registry.log_store().unwrap();
            store.flush().await.unwrap();
            store.sync_meta().await.unwrap();
            store.quiesce_for_delete().await;
        }
        for path in [&leaf_path, &parent_path] {
            assert!(TaskLogStore::recover_persisted_tasks(path)
                .unwrap()
                .is_empty());
            assert!(TaskLogStore::read_persisted_log_page(path, &id, 0, 128).is_err());
        }
        let page = TaskLogStore::read_persisted_log_page(&root_path, &id, 0, 128).unwrap();
        assert_eq!(page.content, "leaf\nparent\nroot\n");
        let restored =
            Arc::new(TaskLogStore::new_persistent(&root_path, Default::default()).unwrap());
        let rows = restored.recovered_snapshots();
        let [row] = rows.as_slice() else {
            panic!("one final task")
        };
        assert_eq!(row.id, id);
        assert_eq!(row.provenance.as_ref(), Some(&origin));
        assert_eq!(row.owner_session_id.as_deref(), Some("root"));
        assert_eq!(
            row.confirmed_termination(),
            Some(&TerminationReason::ModelStopped)
        );
        assert!(restored.has_transfer(row));
        let reopened = TaskRegistry::new().with_log_store(restored.clone());
        reopened.set_owner_session_id("root");
        assert!(reopened.received_service(&id) && reopened.is_log_only(&id));
        assert!(reopened.incoming_handoffs("root").handoffs.is_empty());
        assert!(reopened.stop_notify(&id).is_none() && !reopened.retainable(&id));
        assert_eq!(reopened.handoff_notice_status(last), None);
        restored.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn bg_p1_b04_legacy_log_cannot_control_live_task() {
        let dir = tempfile::tempdir().unwrap();
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);

        // A legacy list can claim the same ID. It carries no execution handle,
        // even if obsolete authorization fields name the receiving session.
        let path = dir.path().join("historical.jsonl");
        let meta = crate::tasks_meta_path_for(&path);
        std::fs::create_dir_all(meta.parent().unwrap()).unwrap();
        let mut old = serde_json::to_value(child.record_snapshot(&id).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("provenance");
        old["owner_session_id"] = serde_json::json!("root");
        old["service_grants"] = serde_json::json!({"receiver":"root","revoked":false});
        old["supervised_stop"] = serde_json::json!({"from":"child","to":"root","active":true});
        std::fs::write(&meta, serde_json::to_vec(&[old]).unwrap()).unwrap();
        let store = Arc::new(TaskLogStore::new_persistent(path, Default::default()).unwrap());
        parent.set_log_store(store.clone());
        let saved = parent.record_snapshot(&id).unwrap();
        assert!(saved.provenance.is_none() && saved.cleanup_unconfirmed);
        assert_eq!(
            saved.termination,
            Some(TerminationReason::InterruptedOnRestart)
        );
        assert!(parent.is_log_only(&id) && !parent.received_service(&id));
        assert!(!parent.is_retained(&id) && !parent.retainable(&id));
        assert!(parent.incoming_handoffs("root").handoffs.is_empty());
        assert!(parent.stop_notify(&id).is_none());
        assert_eq!(directory.lookup(&id).as_ref(), Some(&from));
        assert!(directory.receiver(&id, &to).is_none());
        let old_request = sample(&parent, "history");
        assert_eq!(
            parent
                .stop_for_request(&id, Some("history"), &old_request.stall_view)
                .await
                .unwrap(),
            KillOutcome::AlreadyExited
        );
        assert!(
            !request(&parent, &old_request, &format!("/root/worker:{id}"))
                .await
                .ok
        );
        assert!(!request(&child, &old_request, &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 0);
        assert!(child.stop_reason(&id).is_none());
        assert!(
            request(&child, &sample(&child, "current-owner"), &id)
                .await
                .ok
        );
        assert_eq!(signals.load(Ordering::Acquire), 1);
        store.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn bg_p1_delivery_storage_failure_and_reopen() {
        use crate::{tasks_meta_path_for, TaskLogStore};
        let root = tempfile::tempdir().unwrap();
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let src = root.path().join("child.jsonl");
        let dst = root.path().join("parent.jsonl");
        let store = |path: &std::path::Path| {
            Arc::new(TaskLogStore::new_persistent(path, Default::default()).unwrap())
        };
        child.set_log_store(store(&src));
        parent.set_log_store(store(&dst));
        let id = service(&child, 0);
        let reserve = || {
            directory
                .reserve_transfer(std::slice::from_ref(&id), &from, &to)
                .unwrap()
        };
        let rev = child.versioned_records().0;
        let rejected = reserve();
        let path = parent.log_path(&id).unwrap();
        std::fs::write(&path, b"unrelated").unwrap();
        assert_eq!(rejected.prepare().await, Err(TransferError::Storage));
        drop(rejected);
        assert_eq!(std::fs::read(&path).unwrap(), b"unrelated");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(directory.lookup(&id), Some(from.clone()));
        let reservation = reserve();
        reservation.prepare().await.unwrap();
        assert!(reservation.commit_at(&child, rev, || false).is_err());
        assert!(parent.snapshot(&id).is_none());
        // A directory at the metadata path forces the first atomic write
        // to fail. Clear the fault only after observing that failed write.
        let meta = tasks_meta_path_for(&dst);
        std::fs::create_dir(&meta).unwrap();
        reservation.commit_at(&child, rev, || true).unwrap();
        let receiver = parent.log_store().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while receiver.record_snapshot(&id).unwrap().log_availability
                != LogAvailability::Incomplete("metadata_write_error".into())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(directory.lookup(&id), Some(to.clone()));
        assert!(reservation
            .commit_at(&child, rev, || panic!("duplicate freeze"))
            .is_err());
        std::fs::remove_dir(&meta).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !meta.is_file() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let persisted = std::fs::read_to_string(&meta).unwrap();
        assert!(persisted.contains(&reservation.commit_id));
        child.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
        receiver.sync_meta().await.unwrap();
        child.log_store().unwrap().sync_meta().await.unwrap();
        let reopened = store(&dst);
        let [saved] = &reopened.recovered_snapshots()[..] else {
            panic!("one transferred result")
        };
        assert!(reopened.has_transfer(saved));
        assert_eq!(saved.termination, Some(TerminationReason::Exited(7)));
        assert_eq!(saved.owner_session_id.as_ref(), Some(&to.session_id));
        assert!(saved.delivery.is_none());
        assert!(TaskLogStore::recover_persisted_tasks(&src)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn bg_p1_review_log_progress_is_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let (child, parent) = pair();
        let (tree, from, to) = tree(&child, &parent);
        for r in [&child, &parent] {
            r.set_log_store(Arc::new(
                TaskLogStore::new_persistent(
                    dir.path().join(r.owner_session_id().unwrap()),
                    Default::default(),
                )
                .unwrap(),
            ));
        }
        let id = service(&child, 0);
        let reserve = || {
            tree.reserve_transfer(std::slice::from_ref(&id), &from, &to)
                .unwrap()
        };
        let old = reserve();
        old.prepare().await.unwrap();
        child.append_log_chunk(&id, b"heartbeat");
        let revision = child.versioned_records().0;
        assert_eq!(
            old.commit_at(&child, revision, || panic!("stale writer")),
            Err(TransferError::LogAdvanced)
        );
        drop(old);
        let next = reserve();
        next.prepare().await.unwrap();
        next.commit_at(&child, revision, || true).unwrap();
        assert_eq!(
            parent.read_task_log_page(&id, 0, 20).unwrap().content,
            "heartbeat"
        );
    }

    #[tokio::test]
    async fn bg_p1_review_recover_after_persistent_metadata_fault() {
        for receiver_failure in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let (child, parent) = pair();
            let (directory, from, to) = tree(&child, &parent);
            let src = root.path().join("child.jsonl");
            let dst = root.path().join("parent.jsonl");
            let store = |path: &std::path::Path| {
                Arc::new(TaskLogStore::new_persistent(path, Default::default()).unwrap())
            };
            child.set_log_store(store(&src));
            parent.set_log_store(store(&dst));
            let id = service(&child, 0);
            child.log_store().unwrap().sync_meta().await.unwrap();
            parent.log_store().unwrap().sync_meta().await.unwrap();
            let failed = if receiver_failure { &dst } else { &src };
            let meta = crate::tasks_meta_path_for(failed);
            let previous = std::fs::read(&meta).unwrap();
            std::fs::remove_file(&meta).unwrap();
            std::fs::create_dir(&meta).unwrap();
            let batch = directory
                .reserve_transfer(std::slice::from_ref(&id), &from, &to)
                .unwrap();
            batch.prepare().await.unwrap();
            batch
                .commit_at(&child, child.versioned_records().0, || true)
                .unwrap();
            child.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
            let receiver = parent.log_store().unwrap();
            let sender = child.log_store().unwrap();
            assert_eq!(receiver.sync_meta().await.is_err(), receiver_failure);
            assert_eq!(sender.sync_meta().await.is_err(), !receiver_failure);
            // Simulate reopening with the last successfully installed metadata.
            receiver.quiesce_for_delete().await;
            sender.quiesce_for_delete().await;
            std::fs::remove_dir(&meta).unwrap();
            std::fs::write(&meta, previous).unwrap();
            assert!(TaskLogStore::recover_persisted_tasks(&src)
                .unwrap()
                .is_empty());
            let restored = store(&dst);
            let recovered = restored.recovered_snapshots();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].termination, Some(TerminationReason::Exited(7)));
            assert!(restored.has_transfer(&recovered[0]));
        }
    }
    fn sample(registry: &TaskRegistry, name: &str) -> crate::ToolContext {
        let mut ctx = crate::ToolContext::new(Default::default(), Default::default());
        ctx.execution_owner.session_id = registry.owner_session_id().unwrap();
        ctx.sampling_request_id = Some(name.into());
        registry.bind_stop_request(name, &ctx.stall_view);
        ctx
    }
    async fn request(
        registry: &Arc<TaskRegistry>,
        ctx: &crate::ToolContext,
        id: &str,
    ) -> crate::ToolRunResult {
        use crate::tool::Tool;
        crate::implementations::kill_task::KillTaskTool {
            tasks: registry.clone(),
        }
        .run(
            ctx,
            serde_json::from_value(serde_json::json!({"task_id":id})).unwrap(),
        )
        .await
    }
    fn count_stops(registry: &Arc<TaskRegistry>, id: &str) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        let stops = count.clone();
        let notify = registry.stop_notify(id).unwrap();
        let src = registry.clone();
        let key = id.to_owned();
        registry.attach_waiter(
            id,
            tokio::spawn(async move {
                notify.notified().await;
                stops.fetch_add(1, Ordering::AcqRel);
                src.commit_terminal(&key, src.stop_reason(&key).unwrap(), false, false, None);
            }),
        );
        count
    }
    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_matrix() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        assert_eq!(directory.receiver(&id, &from), Some(to));
        let signals = count_stops(&child, &id);
        let old = sample(&parent, "early");
        let ancestor = OwnerKey {
            session_id: "ancestor".into(),
            generation: 1,
        };
        let unrelated = Arc::new(TaskRegistry::new());
        unrelated.set_owner_session_id("ancestor");
        directory.bind(ancestor.clone(), None, &unrelated);
        assert!(matches!(
            directory.reserve_transfer(std::slice::from_ref(&id), &from, &ancestor),
            Err(TransferError::Denied)
        ));
        type Args = crate::implementations::kill_task::KillTaskArgs;
        for args in [
            serde_json::json!({"task_ids":[id]}),
            serde_json::json!({"task_id":id,"authority":"rescue"}),
            serde_json::json!({"arguments":{"task_id":id}}),
        ] {
            assert!(serde_json::from_value::<Args>(args).is_err());
        }
        assert!(!request(&parent, &old, &id).await.ok);
        let sibling = Arc::new(TaskRegistry::new());
        sibling.set_owner_session_id("sibling");
        for registry in [&sibling, &unrelated, &parent] {
            let ctx = sample(registry, "other");
            assert!(!request(registry, &ctx, &id).await.ok);
            assert!(
                !request(registry, &ctx, &format!("/root/worker:{id}"))
                    .await
                    .ok
            );
        }
        let mut forged = sample(&child, "real");
        forged.sampling_request_id = Some("lost".into());
        assert!(!request(&child, &forged, &id).await.ok);
        forged.sampling_request_id = None;
        assert!(!request(&child, &forged, &id).await.ok);
        assert_eq!(
            child.kill_with_origin(&id, StopOrigin::Model).await,
            KillOutcome::Unconfirmed
        );
        assert_eq!(signals.load(Ordering::Acquire), 0);
        assert!(child.stop_reason(&id).is_none());
        let own = sample(&child, "diagnosed");
        child.bind_stop_call("diagnosed", &id);
        let (a, b) = tokio::join!(request(&child, &own, &id), request(&child, &own, &id));
        assert!(a.ok || b.ok);
        assert_eq!(signals.load(Ordering::Acquire), 1);
        assert_eq!(directory.lookup(&id), Some(from));
        assert!(parent.record_snapshot(&id).is_none());
        assert_eq!(
            child.record_snapshot(&id).unwrap().confirmed_termination(),
            Some(&TerminationReason::ModelStopped)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_wins_before_single_handoff_other_items_survive() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let ids = [service(&child, 0), service(&child, 0), service(&child, 0)];
        assert!(matches!(
            directory.reserve_transfer(&ids, &from, &to),
            Err(TransferError::Denied)
        ));
        assert!(matches!(
            directory.reserve_transfer(&[], &from, &to),
            Err(TransferError::Denied)
        ));
        let reserve = |id: &String| {
            directory
                .reserve_transfer(std::slice::from_ref(id), &from, &to)
                .unwrap()
        };
        let first = reserve(&ids[0]);
        let count = count_stops(&child, &ids[0]);
        assert!(request(&child, &sample(&child, "self"), &ids[0]).await.ok);
        assert_eq!(count.load(Ordering::Acquire), 1);
        assert!(first
            .commit_at(&child, child.versioned_records().0, || panic!(
                "already stopped"
            ))
            .is_err());
        let failed = reserve(&ids[1]);
        failed.decline();
        assert!(directory.storage_declined(&ids[1], &from));
        assert!(!directory.storage_declined(&ids[2], &from));
        assert!(failed
            .commit_at(&child, child.versioned_records().0, || panic!("declined"))
            .is_err());
        reserve(&ids[2])
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        assert_eq!(directory.lookup(&ids[0]), Some(from.clone()));
        assert_eq!(directory.lookup(&ids[1]), Some(from.clone()));
        assert_eq!(directory.lookup(&ids[2]), Some(to.clone()));
        assert!(child.try_pause_commands().is_none());
        let other_tree = Arc::new(TaskDirectory::default());
        other_tree.bind(from.clone(), Some(to.session_id.clone()), &child);
        other_tree.bind(to.clone(), None, &parent);
        assert!(other_tree.receiver(&ids[1], &from).is_none());
        assert!(other_tree.reserve_transfer(&ids[1..2], &from, &to).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_timeout_owner_joins_without_rearming() {
        let (child, parent) = pair();
        let id = service(&child, 0);
        let signal = child.stop_notify(&id).unwrap();
        let stale = sample(&child, "stale");
        child.bind_stop_call("stale", &id);
        child.append_log_chunk(&id, b"new output");
        tokio::time::sleep(QUIET_INTERVAL + Duration::from_secs(1)).await;
        let view = StallView::from([(id.clone(), child.stall(&id).unwrap().0)]);
        child.bind_stop_request("accepted", &view);
        let stop = || child.stop_for_request(&id, Some("accepted"), &view);
        assert_eq!(stop().await.unwrap(), KillOutcome::Unconfirmed);
        tokio::time::timeout(Duration::ZERO, signal.notified())
            .await
            .unwrap();
        assert_eq!(
            child.stop_reason(&id),
            Some(TerminationReason::ModelStopped)
        );
        assert!(!request(&child, &stale, &id).await.ok);
        assert!(child.stop_from_sample(&id, &view).await.is_err());
        assert!(child
            .stop_for_request(&id, Some("accepted"), &Default::default())
            .await
            .is_err());
        child.bind_stop_request("old-alert", &view);
        assert!(child
            .stop_for_request(&id, Some("old-alert"), &view)
            .await
            .is_err());
        assert!(!request(&child, &sample(&parent, "foreign"), &id).await.ok);
        let fresh = sample(&child, "fresh");
        let (replay, joined, ()) = tokio::join!(biased;
            stop(),
            request(&child, &fresh, &id),
            async {
                assert!(tokio::time::timeout(Duration::from_millis(1), signal.notified()).await.is_err());
                child.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
            }
        );
        assert_eq!(replay.unwrap(), KillOutcome::AlreadyExited);
        assert!(joined.ok && joined.prompt_text.contains("already_exited"));
        let record = child.record_snapshot(&id).unwrap();
        assert_eq!(record.termination, Some(TerminationReason::Exited(7)));
        assert!(record.delivery.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_no_alert_binds_at_receipt_and_cannot_rebase_on_retry() {
        let (child, _) = pair();
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);
        let pending = sample(&child, "first");
        child.append_log_chunk(&id, b"before call");
        child.bind_stop_call("first", &id);
        child.append_log_chunk(&id, b"while queued");
        for _ in 0..2 {
            child.bind_stop_request("first", &Default::default());
            child.bind_stop_call("first", &id);
            assert!(!request(&child, &pending, &id).await.ok);
            assert_eq!(signals.load(Ordering::Acquire), 0);
            assert!(child.stop_reason(&id).is_none());
        }
        let now = sample(&child, "fresh");
        child.append_log_chunk(&id, b"before call");
        assert!(request(&child, &now, &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_handoff() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);
        let stale = sample(&child, "child");
        child.bind_stop_call("child", &id);
        let early = sample(&parent, "early");
        let ticket = directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap();
        ticket
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        assert!(parent.received_service(&id) && parent.retainable(&id));
        assert!(!child.retainable(&id));
        assert!(!request(&child, &stale, &id).await.ok);
        parent.bind_stop_request("early", &Default::default());
        assert!(!request(&parent, &early, &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 0);
        let close = sample(&parent, "healthy");
        parent.mark_retained(std::slice::from_ref(&id));
        assert!(parent.is_retained(&id));
        assert!(request(&parent, &close, &id).await.ok);
        assert!(!parent.retainable(&id) && parent.is_retained(&id));
        assert_eq!(signals.load(Ordering::Acquire), 1);
        assert_eq!(
            parent.record_snapshot(&id).unwrap().confirmed_termination(),
            Some(&TerminationReason::ModelStopped)
        );
        let records = child.forwarded_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].owner_session_id.as_deref(), Some("root"));
        assert_eq!(
            records[0].provenance.as_ref().unwrap().origin_session_id,
            "child"
        );
    }

    struct Supervisor {
        directory: Arc<TaskDirectory>,
        from: OwnerKey,
        eligible: AtomicBool,
    }

    impl TaskSupervisor for Supervisor {
        fn fallback_context(&self) -> Option<(Arc<TaskDirectory>, OwnerKey)> {
            self.eligible
                .load(Ordering::Acquire)
                .then(|| (self.directory.clone(), self.from.clone()))
        }
        fn takeover_turn(&self, _: &OwnerKey) -> Option<(String, u64)> {
            panic!("use the inbox probe under the tree lock")
        }
        fn child_tasks(&self, _: &str) -> Option<Arc<TaskRegistry>> {
            None
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_cleanup_turn_only_matches_active_takeover() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let supervisor = Arc::new(Supervisor {
            directory: directory.clone(),
            from: from.clone(),
            eligible: AtomicBool::new(true),
        });
        child.set_supervisor(supervisor.clone());
        let idle = service(&child, 0);
        let active = service(&child, 0);
        let idle_signals = count_stops(&child, &idle);
        let active_signals = count_stops(&child, &active);
        let reserve = |id: &String| {
            directory
                .reserve_transfer(std::slice::from_ref(id), &from, &to)
                .unwrap()
        };
        let ticket = reserve(&idle);
        ticket.prepare().await.unwrap();
        ticket.set_takeover_turn_at_commit(Some(("active".into(), 2)));
        ticket.set_takeover_turn_at_commit(None);
        ticket
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        let ticket = reserve(&active);
        supervisor.eligible.store(false, Ordering::Release);
        assert_eq!(ticket.recheck_receiver(), Err(TransferError::Denied));
        ticket.set_takeover_turn_at_commit(Some(("active".into(), 2)));
        assert_eq!(
            ticket.commit_at(&child, child.versioned_records().0, || panic!("ineligible")),
            Err(TransferError::Denied)
        );
        supervisor.eligible.store(true, Ordering::Release);
        ticket.prepare().await.unwrap();
        ticket.set_takeover_turn_at_commit(Some(("stale".into(), 1)));
        assert!(ticket
            .commit_at(&child, child.versioned_records().0, || false)
            .is_err());
        ticket.set_takeover_turn_at_commit(Some(("active".into(), 2)));
        ticket
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        assert!(!child.belongs_to_turn(&active, "child", "launch", 1));
        assert!(!parent.belongs_to_turn(&idle, "root", "launch", 1));
        assert!(!parent.belongs_to_turn(&idle, "root", "active", 2));
        assert!(!parent.belongs_to_turn(&active, "root", "active", 3));
        assert!(!parent.belongs_to_turn(&active, "root", "stale", 1));
        assert!(parent.belongs_to_turn(&active, "root", "active", 2));
        parent.mark_retained(std::slice::from_ref(&idle));
        let _new = sample(&parent, "later");
        let report = parent
            .cleanup_turn("root", "active", 2, SHUTDOWN_BUDGET)
            .await;
        assert!(!report.timed_out && report.cleanup_unconfirmed_task_ids.is_empty());
        assert_eq!(idle_signals.load(Ordering::Acquire), 0);
        assert_eq!(active_signals.load(Ordering::Acquire), 1);
        assert_eq!(
            parent.record_snapshot(&active).unwrap().termination,
            Some(TerminationReason::SessionClosed)
        );
        assert!(parent.retainable(&idle));
        assert!(
            !parent
                .cleanup_owner("root", SHUTDOWN_BUDGET)
                .await
                .timed_out
        );
        assert_eq!(idle_signals.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_cancel_fences_pending_transfer_but_not_committed_owner() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let moved = service(&child, 0);
        let local = service(&child, 0);
        let moved_signals = count_stops(&child, &moved);
        let local_signals = count_stops(&child, &local);
        let reserve = |id: &String| {
            directory
                .reserve_transfer(std::slice::from_ref(id), &from, &to)
                .unwrap()
        };
        reserve(&moved)
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        let pending = reserve(&local);
        let rev = child.versioned_records().0;
        let pause = child.pause_for_cancel();
        assert!(child.reserve_capacity().is_err());
        assert!(pending
            .commit_at(&child, rev, || panic!("cancelled"))
            .is_err());
        let report = child.cleanup_owner("child", SHUTDOWN_BUDGET).await;
        assert!(!report.timed_out && report.cleanup_unconfirmed_task_ids.is_empty());
        drop(pause);
        assert!(child.reserve_capacity().is_ok());
        assert_eq!(local_signals.load(Ordering::Acquire), 1);
        assert_eq!(moved_signals.load(Ordering::Acquire), 0);
        assert_eq!(directory.lookup(&moved), Some(to.clone()));
        assert_eq!(directory.lookup(&local), Some(from.clone()));
        assert!(
            request(&parent, &sample(&parent, "finish"), &moved)
                .await
                .ok
        );
        assert_eq!(moved_signals.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_stall_round_survives_transfer_and_unknown_progress() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);
        let quiet = QUIET_INTERVAL + Duration::from_secs(1);
        tokio::time::sleep(quiet).await;
        let round = child.stall_round(&id).unwrap();
        assert!(child.confirm_stall(&child.stall(&id).unwrap().0));
        assert!(child.stall_wake_consumed(&id));
        assert!(child.mark_stall_reminded(&id, round));
        let notified = parent.stall_notify();
        let ready = notified.notified();
        tokio::pin!(ready);
        ready.as_mut().enable();
        let ticket = directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap();
        ticket
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        tokio::time::timeout(Duration::ZERO, ready).await.unwrap();
        assert_eq!(child.stall_round(&id), None);
        assert_eq!(parent.stall_round(&id), Some(round));
        assert!(parent.stall(&id).unwrap().2);
        assert!(parent.stall_reminded(&id) && !parent.stall_wake_consumed(&id));
        assert!(parent.consume_stall_wake(&id, round));
        let stale = sample(&parent, "before-gap");
        parent.bind_stop_call("before-gap", &id);
        {
            let mut inner = parent.inner.lock().unwrap();
            let activity = &mut inner.tasks.get_mut(&id).unwrap().activity;
            activity.update_sample(None);
            assert!(!activity.alert && !activity.known);
            activity.update_sample(Some(crate::CommandOutput::empty(
                crate::OutputView::Snapshot,
            )));
        }
        assert_eq!(parent.stall_round(&id), None);
        tokio::time::sleep(quiet).await;
        assert_eq!(parent.stall_round(&id), Some(round));
        assert!(!parent.consume_stall_wake(&id, round) && !parent.mark_stall_reminded(&id, round));
        assert!(!request(&parent, &stale, &id).await.ok);
        child.append_log_chunk(&id, b"alive");
        assert_eq!(parent.stall_round(&id), None);
        tokio::time::sleep(quiet).await;
        let next = parent.stall_round(&id).unwrap();
        assert_ne!(next, round);
        assert!(!parent.consume_stall_wake(&id, round));
        assert!(parent.consume_stall_wake(&id, next));
        assert!(parent.mark_stall_reminded(&id, next));
        assert_eq!(signals.load(Ordering::Acquire), 0);
        assert!(request(&parent, &sample(&parent, "new"), &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 1);
    }

    #[derive(Default)]
    struct SnapshotBackend {
        reads: AtomicUsize,
        bytes: AtomicUsize,
        unavailable: AtomicBool,
        signals: AtomicUsize,
        releases: AtomicUsize,
        pause_next: AtomicBool,
        sampled: Notify,
        publish: Notify,
    }

    #[async_trait::async_trait]
    impl CommandHandle for SnapshotBackend {
        fn output_monitoring(&self) -> OutputMonitoring {
            OutputMonitoring::Snapshot
        }

        async fn output(
            &self,
            _: Option<crate::OutputCursor>,
        ) -> crate::BackendResult<crate::CommandOutput> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let mut sample = crate::CommandOutput::empty(crate::OutputView::Snapshot);
            sample.truncated = self.unavailable.load(Ordering::SeqCst);
            sample.stdout_total = self.bytes.load(Ordering::SeqCst);
            sample.stdout = vec![b'x'; sample.stdout_total];
            if self.pause_next.swap(false, Ordering::SeqCst) {
                self.sampled.notify_one();
                self.publish.notified().await;
            }
            Ok(sample)
        }

        fn request_kill(&self) {
            self.signals.fetch_add(1, Ordering::SeqCst);
        }

        async fn kill(&self) -> crate::BackendResult<()> {
            self.request_kill();
            Ok(())
        }

        async fn wait(&self) -> crate::BackendResult<crate::CommandExit> {
            assert_eq!(self.signals.load(Ordering::SeqCst), 1);
            Ok(crate::CommandExit {
                code: None,
                signal: Some(15),
                timed_out: false,
                cancelled: true,
                shell: None,
            })
        }

        async fn release(&self) -> crate::BackendResult<()> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn snapshot_task(registry: &TaskRegistry) -> (String, Arc<SnapshotBackend>) {
        let handle = Arc::new(SnapshotBackend::default());
        let id = registry.register_external_reserved(
            registry
                .reserve_capacity()
                .unwrap()
                .with_origin(TaskOriginRef {
                    origin_session_id: registry.owner_session_id().unwrap(),
                    origin_agent_path: "/root/worker".into(),
                    started_turn_id: "launch".into(),
                    generation: 1,
                }),
            "snapshot".into(),
            handle.clone(),
            Default::default(),
            None,
            None,
            None,
            TaskRegistration::background(false),
        );
        (id, handle)
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_legacy_detached_requires_live_owner_and_stable_progress() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let (guard, pgid) = child.track_spawn().unwrap();
        pgid.store(42, Ordering::Release);
        let live = service(&child, 42);
        let pid_only = service(&child, 42);
        let (ending_guard, ending_pgid) = child.track_spawn().unwrap();
        ending_pgid.store(43, Ordering::Release);
        let ending = service(&child, 43);
        let (remote, handle) = snapshot_task(&child);
        {
            let mut inner = child.inner.lock().unwrap();
            for task in inner.tasks.values_mut() {
                task.registration.detached = true;
            }
        }
        let signals = count_stops(&child, &live);
        let mut missing = sample(&child, "missing-request");
        missing.sampling_request_id = None;
        for id in [&live, &remote, &pid_only] {
            assert!(!child.retainable(id));
            assert_eq!(directory.receiver(id, &from), None);
            assert!(directory
                .reserve_transfer(std::slice::from_ref(id), &from, &to)
                .is_err());
            assert!(!request(&parent, &sample(&parent, "parent"), id).await.ok);
            assert!(!request(&child, &missing, id).await.ok);
        }
        child.mark_retained(&[live.clone(), remote.clone()]);
        assert!(!child.is_retained(&live) && !child.is_retained(&remote));
        let stale = sample(&child, "legacy-close");
        child.bind_stop_call("legacy-close", &ending);
        drop(ending_guard);
        assert!(!request(&child, &stale, &ending).await.ok);
        assert!(child.stop_reason(&ending).is_none());
        child.bind_stop_call("legacy-close", &live);
        child.append_log_chunk(&live, b"alive");
        assert!(!request(&child, &stale, &live).await.ok);
        assert!(!request(&child, &stale, &pid_only).await.ok);
        assert!(child.stop_reason(&pid_only).is_none());
        handle.unavailable.store(true, Ordering::SeqCst);
        assert!(!request(&child, &stale, &remote).await.ok);
        handle.unavailable.store(false, Ordering::SeqCst);
        assert!(!request(&child, &stale, &remote).await.ok);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        let current = sample(&child, "fresh-close");
        assert!(request(&child, &current, &live).await.ok);
        assert!(request(&child, &current, &remote).await.ok);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
        for id in [&live, &remote] {
            assert_eq!(
                child.record_snapshot(id).unwrap().termination,
                Some(TerminationReason::ModelStopped)
            );
        }
        drop(guard);
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_shutdown_signals_once_and_waits_for_drain() {
        let (registry, _) = pair();
        let (id, handle) = snapshot_task(&registry);
        let (draining, exited) = snapshot_task(&registry);
        assert!(registry.transition_to_draining(&draining, TerminationReason::Exited(7)));
        let (report, ()) = tokio::join!(biased;
            registry.shutdown_all_bounded(SHUTDOWN_BUDGET),
            async {
                tokio::task::yield_now().await;
                registry.commit_terminal(&draining, TerminationReason::Exited(7), false, false, None);
            }
        );
        assert!(!report.timed_out && report.cleanup_unconfirmed_task_ids.is_empty());
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
        assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
        assert_eq!(exited.signals.load(Ordering::SeqCst), 0);
        assert_eq!(
            registry.record_snapshot(&id).unwrap().termination,
            Some(TerminationReason::SessionClosed)
        );
        assert_eq!(
            registry.record_snapshot(&draining).unwrap().termination,
            Some(TerminationReason::Exited(7))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_initial_race() {
        let (registry, _) = pair();
        let (id, handle) = snapshot_task(&registry);
        let progress = || {
            registry.inner.lock().unwrap().tasks[&id]
                .activity
                .snapshot()
        };
        let original = sample(&registry, "original");

        // Hold the monitor's first empty read before it publishes known V0.
        handle.pause_next.store(true, Ordering::SeqCst);
        tokio::time::timeout(
            SNAPSHOT_INTERVAL + Duration::from_secs(1),
            handle.sampled.notified(),
        )
        .await
        .expect("first periodic read");
        let received = progress();
        assert!(!received.progress_known);
        assert_eq!(received.progress_version, 0);
        registry.bind_stop_call("original", &id);

        // The stop refresh must queue behind the empty read. Pause it too,
        // so the first trustworthy snapshot is observable before V1 replaces it.
        handle.bytes.store(1, Ordering::SeqCst);
        handle.pause_next.store(true, Ordering::SeqCst);
        handle.publish.notify_one();
        tokio::time::timeout(Duration::from_secs(1), handle.sampled.notified())
            .await
            .expect("first stop refresh");
        let first = progress();
        assert!(first.progress_known);
        assert_eq!((first.progress_version, first.output_bytes), (0, 0));
        handle.publish.notify_one();
        registry.prepare_stop_call("original", &id).await;
        let refreshed = progress();
        assert!(refreshed.progress_known);
        assert_eq!((refreshed.progress_version, refreshed.output_bytes), (1, 1));

        let result = request(&registry, &original, &id).await;
        assert_eq!(handle.reads.load(Ordering::SeqCst), 3);
        assert_eq!(progress().progress_version, 1);
        assert_eq!(
            (result.ok, handle.signals.load(Ordering::SeqCst)),
            (false, 0)
        );
        assert!(registry.stop_reason(&id).is_none());
        assert!(!request(&registry, &original, &id).await.ok);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
        assert_eq!(handle.releases.load(Ordering::SeqCst), 0);
        let fresh = sample(&registry, "fresh");
        assert!(request(&registry, &fresh, &id).await.ok);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
        assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
        assert_eq!(
            registry
                .record_snapshot(&id)
                .unwrap()
                .confirmed_termination(),
            Some(&TerminationReason::ModelStopped)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_progress() {
        queued_snapshot_stop(QueuedSample::Output).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_gap_then_recovery() {
        queued_snapshot_stop(QueuedSample::Gap).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_stable() {
        queued_snapshot_stop(QueuedSample::Stable).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_old_alert_cannot_rebind() {
        queued_snapshot_stop(QueuedSample::Alert).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_first_trusted_read_can_establish_progress() {
        for bytes in [0, 3] {
            let (registry, _) = pair();
            let (id, handle) = snapshot_task(&registry);
            let ctx = sample(&registry, "initial");
            assert!(!registry.inner.lock().unwrap().tasks[&id].activity.known);
            handle.bytes.store(bytes, Ordering::SeqCst);
            registry.prepare_stop_call("initial", &id).await;
            let first = registry.inner.lock().unwrap().tasks[&id]
                .activity
                .snapshot();
            assert!(first.progress_known);
            assert_eq!(first.output_bytes, bytes as u64);
            assert_eq!(handle.reads.load(Ordering::SeqCst), 1);
            let result = request(&registry, &ctx, &id).await;
            assert!(result.ok, "{}", result.prompt_text);
            assert_eq!(handle.reads.load(Ordering::SeqCst), 2);
            assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
            assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
            assert_eq!(
                registry
                    .record_snapshot(&id)
                    .unwrap()
                    .confirmed_termination(),
                Some(&TerminationReason::ModelStopped)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_known_empty_is_already_a_baseline() {
        let (registry, _) = pair();
        let (id, handle) = snapshot_task(&registry);
        let weak = Arc::downgrade(&registry.inner);
        assert_eq!(TaskRegistry::sample_output(&weak, &id).await, Some(0));
        let ctx = sample(&registry, "empty");
        registry.bind_stop_call("empty", &id);
        // The first stop refresh is the observer of new bytes. A known empty
        // snapshot at receipt must still pin V0.
        handle.bytes.store(1, Ordering::SeqCst);
        registry.prepare_stop_call("empty", &id).await;
        assert_eq!(
            registry.inner.lock().unwrap().tasks[&id].activity.version,
            1
        );
        assert!(!request(&registry, &ctx, &id).await.ok);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
        assert!(registry.stop_reason(&id).is_none());
        assert!(
            request(&registry, &sample(&registry, "fresh"), &id)
                .await
                .ok
        );
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_review_snapshot_queued_unknown_at_receipt_after_loss_is_not_initial() {
        let (registry, _) = pair();
        let (id, handle) = snapshot_task(&registry);
        let weak = Arc::downgrade(&registry.inner);
        assert_eq!(TaskRegistry::sample_output(&weak, &id).await, Some(0));
        let ctx = sample(&registry, "lost");
        handle.unavailable.store(true, Ordering::SeqCst);
        assert_eq!(TaskRegistry::sample_output(&weak, &id).await, None);
        assert!(!registry.inner.lock().unwrap().tasks[&id].activity.known);
        registry.bind_stop_call("lost", &id);
        handle.unavailable.store(false, Ordering::SeqCst);
        registry.prepare_stop_call("lost", &id).await;
        assert!(registry.inner.lock().unwrap().tasks[&id].activity.known);
        for _ in 0..2 {
            assert!(!request(&registry, &ctx, &id).await.ok);
            assert!(registry.stop_reason(&id).is_none());
            assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
        }
        assert!(
            request(&registry, &sample(&registry, "fresh"), &id)
                .await
                .ok
        );
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QueuedSample {
        Output,
        Gap,
        Stable,
        Alert,
    }

    async fn queued_snapshot_stop(case: QueuedSample) {
        let (registry, _) = pair();
        let (id, handle) = snapshot_task(&registry);
        let weak = Arc::downgrade(&registry.inner);
        handle.bytes.store(1, Ordering::SeqCst);
        assert_eq!(TaskRegistry::sample_output(&weak, &id).await, Some(1));
        let original = if case == QueuedSample::Alert {
            tokio::time::sleep(QUIET_INTERVAL + Duration::from_secs(1)).await;
            let evidence = registry.stall(&id).unwrap().0;
            assert!(registry.confirm_stall(&evidence));
            let mut ctx = crate::ToolContext::new(Default::default(), Default::default());
            ctx.execution_owner.session_id = registry.owner_session_id().unwrap();
            ctx.sampling_request_id = Some("original".into());
            ctx.stall_view = Arc::new([(id.clone(), evidence)].into());
            registry.bind_stop_request("original", &ctx.stall_view);
            ctx
        } else {
            assert!(registry.stall(&id).is_none());
            sample(&registry, "original")
        };

        // The real monitor holds the sampling mutex but has not published its
        // result. The registry still knows V1 when the stop call arrives.
        let added = matches!(case, QueuedSample::Output | QueuedSample::Alert);
        handle
            .bytes
            .store(if added { 2 } else { 1 }, Ordering::SeqCst);
        handle
            .unavailable
            .store(case == QueuedSample::Gap, Ordering::SeqCst);
        handle.pause_next.store(true, Ordering::SeqCst);
        tokio::time::timeout(
            SNAPSHOT_INTERVAL + Duration::from_secs(1),
            handle.sampled.notified(),
        )
        .await
        .expect("periodic snapshot did not reach the barrier");
        handle.unavailable.store(false, Ordering::SeqCst);
        let progress = || {
            registry.inner.lock().unwrap().tasks[&id]
                .activity
                .snapshot()
        };
        let at_receipt = progress();
        assert!(at_receipt.progress_known);
        assert_eq!(
            (at_receipt.progress_version, at_receipt.output_bytes),
            (1, 1)
        );

        // Poll the independent observer first so it is ahead of the initial
        // stop refresh in Tokio's FIFO mutex. In the gap case it restores
        // observation with the same byte count before either stop refresh.
        let (observed, ()) = tokio::join!(biased;
            TaskRegistry::sample_output(&weak, &id),
            async {
                registry.bind_stop_call("original", &id);
                handle.publish.notify_one();
            }
        );
        let v = observed.expect("the independent observer must be reliable");
        assert_eq!(
            v,
            match case {
                QueuedSample::Stable => 1,
                QueuedSample::Gap => 3,
                QueuedSample::Output | QueuedSample::Alert => 2,
            }
        );
        registry.prepare_stop_call("original", &id).await;
        let after_refresh = progress();
        assert!(after_refresh.progress_known);
        assert_eq!(after_refresh.progress_version, v);
        assert_eq!(after_refresh.output_bytes, if added { 2 } else { 1 });
        let result = request(&registry, &original, &id).await;
        assert_eq!(progress().progress_version, v);
        if case == QueuedSample::Stable {
            assert!(result.ok, "{}", result.prompt_text);
        } else {
            assert_eq!(
                (result.ok, handle.signals.load(Ordering::SeqCst)),
                (false, 0)
            );
            assert_eq!(registry.stop_reason(&id), None);
            assert_eq!(handle.releases.load(Ordering::SeqCst), 0);
            let mut replay = original.clone().with_call_id("wrapped-retry");
            replay.stall_view = Arc::default();
            registry.bind_stop_request("original", &replay.stall_view);
            registry.bind_stop_call("original", &id);
            assert!(!request(&registry, &replay, &id).await.ok);
            assert!(!request(&registry, &original, &id).await.ok);
            assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
            assert_eq!(registry.stop_reason(&id), None);
            let fresh = sample(&registry, "fresh");
            assert!(request(&registry, &fresh, &id).await.ok);
        }
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
        assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
        assert_eq!(
            registry
                .record_snapshot(&id)
                .unwrap()
                .confirmed_termination(),
            Some(&TerminationReason::ModelStopped)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_snapshot_first_and_last_refresh() {
        for case in [
            "diagnosed",
            "healthy",
            "progress",
            "unknown",
            "initial-unknown",
        ] {
            let (child, parent) = pair();
            let (id, handle) = snapshot_task(&child);
            let registry = if case == "healthy" {
                let (directory, from, to) = tree(&child, &parent);
                let ticket = directory
                    .reserve_transfer(std::slice::from_ref(&id), &from, &to)
                    .unwrap();
                ticket
                    .commit_at(&child, child.versioned_records().0, || true)
                    .unwrap();
                assert!(parent.received_service(&id));
                parent
            } else {
                child
            };
            let ctx = sample(&registry, "close");
            handle.bytes.store(1, Ordering::SeqCst);
            handle
                .unavailable
                .store(case == "initial-unknown", Ordering::SeqCst);
            registry.bind_stop_call("close", &id);
            registry.prepare_stop_call("close", &id).await;
            assert_eq!(handle.reads.load(Ordering::SeqCst), 1);
            handle
                .unavailable
                .store(case == "unknown", Ordering::SeqCst);
            if case == "progress" {
                handle.bytes.store(2, Ordering::SeqCst);
            }
            let result = request(&registry, &ctx, &id).await;
            assert_eq!(handle.reads.load(Ordering::SeqCst), 2);
            if matches!(case, "progress" | "unknown" | "initial-unknown") {
                assert!(!result.ok, "{case}");
                handle.unavailable.store(false, Ordering::SeqCst);
                assert!(!request(&registry, &ctx, &id).await.ok);
                assert_eq!(registry.stop_reason(&id), None);
                assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
                assert!(
                    request(&registry, &sample(&registry, "retry"), &id)
                        .await
                        .ok
                );
            } else {
                assert!(result.ok, "{case}: {}", result.prompt_text);
            }
            assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
            assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
            assert_eq!(
                registry
                    .record_snapshot(&id)
                    .unwrap()
                    .confirmed_termination(),
                Some(&TerminationReason::ModelStopped)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_snapshot_alert_invalidated_by_gap_and_final_output() {
        let (registry, _) = pair();
        let (id, handle) = snapshot_task(&registry);
        let alert = |name: &str| {
            let evidence = registry.stall(&id).unwrap().0;
            assert!(registry.confirm_stall(&evidence));
            let mut ctx = crate::ToolContext::new(Default::default(), Default::default());
            ctx.execution_owner.session_id = "child".into();
            ctx.sampling_request_id = Some(name.into());
            ctx.stall_view = Arc::new([(id.clone(), evidence)].into());
            registry.bind_stop_request(name, &ctx.stall_view);
            ctx
        };
        let quiet = QUIET_INTERVAL + Duration::from_secs(1);
        tokio::time::sleep(quiet).await;
        let a = alert("A");
        let round = registry.stall_round(&id).unwrap();
        assert!(registry.stall_wake_consumed(&id));
        handle.unavailable.store(true, Ordering::SeqCst);
        assert!(!request(&registry, &a, &id).await.ok);
        assert_eq!(registry.stall_round(&id), None);
        handle.unavailable.store(false, Ordering::SeqCst);
        assert!(!request(&registry, &a, &id).await.ok);
        tokio::time::sleep(QUIET_INTERVAL - Duration::from_secs(1)).await;
        assert_eq!(registry.stall_round(&id), None);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(registry.stall_round(&id), Some(round));
        assert!(registry.stall_wake_consumed(&id));
        assert!(!request(&registry, &a, &id).await.ok);
        let b = alert("B");
        handle.bytes.store(4, Ordering::SeqCst);
        assert!(!request(&registry, &b, &id).await.ok);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 0);
        tokio::time::sleep(quiet + SNAPSHOT_INTERVAL).await;
        assert_ne!(registry.stall_round(&id).unwrap(), round);
        assert!(!registry.stall_wake_consumed(&id));
        assert!(request(&registry, &alert("C"), &id).await.ok);
        assert_eq!(handle.signals.load(Ordering::SeqCst), 1);
    }
}
