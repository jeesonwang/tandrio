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
    #[error("requires trusted retention permission and a durable workspace")]
    Denied,
    #[error("task is no longer a transferable running service")]
    Changed,
    #[error("receiver has insufficient background task capacity")]
    Capacity,
    #[error("cannot preserve the service log at the receiver")]
    Storage,
}

struct Resident {
    key: OwnerKey,
    parent: Option<String>,
    tasks: Weak<TaskRegistry>,
}

#[derive(Default)]
struct DirectoryState {
    declined: HashMap<String, OwnerKey>,
    live: HashMap<String, Resident>,
    // Bind to both runtime generations, never to reusable agent paths.
    grants: HashMap<String, (OwnerKey, OwnerKey, u64)>,
    serial: u64,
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
pub struct TaskDirectory(Mutex<DirectoryState>);

fn transferable(inner: &RegistryInner, id: &str, from: &OwnerKey) -> bool {
    inner.tasks.get(id).is_some_and(|task| {
        task.owner_session_id.as_ref() == Some(&from.session_id)
            && task.provenance.is_some()
            && task.registration == TaskRegistration::background(false)
            && task.origin_branch_active.load(Ordering::Acquire)
            && *task.phase.lock().unwrap() == TaskPhase::Running
            && *task.status.lock().unwrap() == TaskStatus::Running
            && !task.cleanup_unconfirmed.load(Ordering::Acquire)
            && task.stop_intent.lock().unwrap().is_none()
            && inner.unobserved.contains(id)
    })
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

// These capabilities are captured before submission. They are never
// serialized into the conversation or accepted as tool arguments.
#[derive(Clone)]
pub(super) struct Supervision {
    owner: Weak<TaskRegistry>,
    version: u64,
    active: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(super) enum StopAuthority {
    Service(String),
    Rescue(Supervision),
}

#[derive(Default)]
pub(super) struct Management {
    services: HashMap<String, Option<String>>,
    children: HashMap<String, Supervision>,
    grants: HashMap<String, Supervision>,
    samples: std::collections::VecDeque<(String, HashMap<String, StopAuthority>)>,
}

impl Management {
    fn revoke(&mut self, id: &str) {
        if let Some(ticket) = self.grants.remove(id) {
            ticket.active.store(false, Ordering::Release);
        }
    }

    fn retire(&mut self) {
        for ticket in self.grants.values().chain(self.children.values()) {
            ticket.active.store(false, Ordering::Release);
        }
        self.samples.clear();
        for value in self.services.values_mut() {
            *value = None;
        }
    }

    pub(super) fn finished(&mut self, id: &str) {
        self.revoke(id);
        self.services.remove(id);
    }

    // Called inside the same registry critical section as stop_intent.
    pub(super) fn authorize_stop(
        &self,
        id: &str,
        authority: Option<&StopAuthority>,
        task: &BackgroundTask,
    ) -> bool {
        match authority {
            Some(StopAuthority::Rescue(grant)) => {
                task.activity.known
                    && task.activity.version == grant.version
                    && self
                        .grants
                        .get(id)
                        .is_some_and(|g| Arc::ptr_eq(&g.active, &grant.active))
                    && grant
                        .active
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
            }
            Some(StopAuthority::Service(commit)) => {
                self.services.get(id).and_then(Option::as_ref) == Some(commit)
            }
            None => !self.services.contains_key(id),
        }
    }
}

impl TaskRegistry {
    pub fn resume_self_management(&self) {
        let mut inner = self.inner.lock().unwrap();
        for (_, grant) in inner.management.grants.drain() {
            grant.active.store(false, Ordering::Release);
        }
    }

    pub fn bind_stop_authority(&self, request: &str) {
        let mut inner = self.inner.lock().unwrap();
        if request.is_empty() || inner.shutting_down {
            return;
        }
        let m = &mut inner.management;
        m.children.retain(|_, g| g.active.load(Ordering::Acquire));
        let mut eligible = HashMap::new();
        for (id, key) in &m.services {
            if let Some(key) = key {
                eligible.insert(id.clone(), StopAuthority::Service(key.clone()));
            }
        }
        for (id, grant) in &m.children {
            eligible.insert(id.clone(), StopAuthority::Rescue(grant.clone()));
        }
        if !eligible.is_empty() {
            m.samples.push_back((request.to_owned(), eligible));
            while m.samples.len() > MAX_UNDELIVERED_TASKS {
                m.samples.pop_front();
            }
        }
    }

    pub(crate) async fn stop_for_request(
        &self,
        id: &str,
        request: Option<&str>,
        view: &StallView,
    ) -> (bool, Result<KillOutcome, TaskProgress>) {
        let auth = request.and_then(|request| {
            let inner = self.inner.lock().unwrap();
            if inner.shutting_down {
                return None;
            }
            inner
                .management
                .samples
                .iter()
                .find(|(r, _)| r == request)?
                .1
                .get(id)
                .cloned()
        });
        if let Some(StopAuthority::Rescue(grant)) = &auth {
            let Some(owner) = grant.owner.upgrade() else {
                return (true, Ok(KillOutcome::NotFound));
            };
            if !grant.active.load(Ordering::Acquire) || view.contains_key(id) {
                return (true, Ok(KillOutcome::NotFound));
            }
            Self::sample_output(&Arc::downgrade(&owner.inner), id).await;
            return (
                true,
                owner
                    .kill_inner(id, StopOrigin::Model, None, false, auth.as_ref())
                    .await,
            );
        }
        (
            false,
            self.kill_inner(id, StopOrigin::Model, view.get(id), false, auth.as_ref())
                .await,
        )
    }
}

impl TaskDirectory {
    pub fn authorize_supervision(
        &self,
        id: &str,
        from: &OwnerKey,
        to: &OwnerKey,
    ) -> Result<(), TransferError> {
        let state = self.0.lock().unwrap();
        let (src, dst) = state.pair(from, to)?;
        let mut a = src.inner.lock().unwrap();
        let mut b = dst.inner.lock().unwrap();
        if !available(&a, from) || !available(&b, to) || !transferable(&a, id, from) {
            return Err(TransferError::Denied);
        }
        let task = &a.tasks[id];
        if !task.activity.known {
            return Err(TransferError::Changed);
        }
        let grant = Supervision {
            owner: Arc::downgrade(&src),
            version: task.activity.version,
            active: Arc::new(AtomicBool::new(true)),
        };
        a.management.revoke(id);
        a.management.grants.insert(id.into(), grant.clone());
        b.management.children.insert(id.into(), grant);
        Ok(())
    }
    pub fn revoke_supervision(&self, id: &str) {
        let state = self.0.lock().unwrap();
        for resident in state.live.values() {
            if let Some(src) = resident.tasks.upgrade() {
                src.inner.lock().unwrap().management.revoke(id);
            }
        }
    }
    pub fn bind(&self, key: OwnerKey, parent: Option<String>, tasks: &Arc<TaskRegistry>) {
        let mut state = self.0.lock().unwrap();
        if let Some(old) = state
            .live
            .get(&key.session_id)
            .and_then(|r| r.tasks.upgrade())
        {
            old.inner.lock().unwrap().management.retire();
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

    /// Called only by the trusted session host after resolving explicit
    /// retention intent, workspace lifetime and the receiving role.
    pub fn authorize_service(
        &self,
        id: &str,
        from: &OwnerKey,
        to: &OwnerKey,
        can_manage: bool,
        durable_workspace: bool,
    ) -> Result<(), TransferError> {
        if !can_manage || !durable_workspace {
            return Err(TransferError::Denied);
        }
        let mut state = self.0.lock().unwrap();
        let (src, dst) = state.pair(from, to)?;
        let mut inner = src.inner.lock().unwrap();
        if !available(&inner, from) || !available(&dst.inner.lock().unwrap(), to) {
            return Err(TransferError::Unavailable);
        }
        if !transferable(&inner, id, from) {
            return Err(TransferError::Changed);
        }
        state.declined.remove(id);
        state.serial += 1;
        let serial = state.serial;
        state
            .grants
            .insert(id.into(), (from.clone(), to.clone(), serial));
        inner.revision = inner.revision.wrapping_add(1);
        Ok(())
    }

    pub fn revoke_service(&self, id: &str) {
        let mut state = self.0.lock().unwrap();
        state.grants.remove(id);
        for resident in state.live.values() {
            if let Some(registry) = resident.tasks.upgrade() {
                if let Some(key) = registry
                    .inner
                    .lock()
                    .unwrap()
                    .management
                    .services
                    .get_mut(id)
                {
                    *key = None;
                }
            }
        }
    }

    pub fn storage_declined(&self, id: &str, from: &OwnerKey) -> bool {
        self.0.lock().unwrap().declined.get(id) == Some(from)
    }

    pub fn receiver(&self, id: &str, from: &OwnerKey) -> Option<OwnerKey> {
        let state = self.0.lock().unwrap();
        let (owner, to, _) = state.grants.get(id)?;
        (owner == from).then(|| to.clone())
    }

    pub fn reserve_transfer(
        self: &Arc<Self>,
        ids: &[String],
        from: &OwnerKey,
        to: &OwnerKey,
    ) -> Result<TransferReservation, TransferError> {
        let state = self.0.lock().unwrap();
        let (src, dst) = state.pair(from, to)?;
        let a = src.inner.lock().unwrap();
        let mut b = dst.inner.lock().unwrap();
        if !available(&a, from) || !available(&b, to) {
            return Err(TransferError::Unavailable);
        }
        if ids.is_empty() || ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len()
        {
            return Err(TransferError::Denied);
        }
        let mut serials = Vec::new();
        for id in ids {
            let (_, _, serial) = state
                .grants
                .get(id)
                .filter(|(x, y, _)| x == from && y == to)
                .ok_or(TransferError::Denied)?;
            if !transferable(&a, id, from) || b.tasks.contains_key(id) {
                return Err(TransferError::Changed);
            }
            serials.push(*serial);
        }
        if a.log_store.is_some() != b.log_store.is_some() {
            return Err(TransferError::Storage);
        }
        if b.active_count + b.incoming + ids.len() > MAX_ACTIVE_TASKS
            || b.undelivered_count + b.incoming + ids.len() > MAX_UNDELIVERED_TASKS
        {
            return Err(TransferError::Capacity);
        }
        b.incoming += ids.len();
        Ok(TransferReservation {
            commit_id: uuid::Uuid::now_v7().to_string(),
            directory: self.clone(),
            from: from.clone(),
            to: to.clone(),
            src: src.clone(),
            dst: dst.clone(),
            ids: ids.to_vec(),
            serials,
            logs: a.log_store.clone().zip(b.log_store.clone()),
            prepared: Mutex::new(None),
            committed: AtomicBool::new(false),
        })
    }
}

pub struct TransferReservation {
    pub commit_id: String,
    directory: Arc<TaskDirectory>,
    pub from: OwnerKey,
    pub to: OwnerKey,
    src: Arc<TaskRegistry>,
    dst: Arc<TaskRegistry>,
    ids: Vec<String>,
    serials: Vec<u64>,
    logs: Option<(Arc<TaskLogStore>, Arc<TaskLogStore>)>,
    prepared: Mutex<Option<PreparedLogs>>,
    committed: AtomicBool,
}

impl Drop for TransferReservation {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::Acquire) {
            self.dst.inner.lock().unwrap().incoming -= self.ids.len();
        }
    }
}

impl TransferReservation {
    pub fn decline(&self) {
        let mut state = self.directory.0.lock().unwrap();
        for (id, serial) in self.ids.iter().zip(&self.serials) {
            if state.grants.get(id).is_some_and(|(_, _, s)| s == serial) {
                state.declined.insert(id.clone(), self.from.clone());
                state.grants.remove(id);
            }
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
                .prepare_transfer(dst, &self.ids, &self.commit_id, &self.to.session_id)
                .await
                .map_err(|_| TransferError::Storage)?;
            *self.prepared.lock().unwrap() = Some(logs);
        }
        Ok(())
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
        let mut state = self.directory.0.lock().unwrap();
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
            || !available(&a, &self.from)
            || !available(&b, &self.to)
            || self.committed.load(Ordering::Acquire)
        {
            return Err(TransferError::Changed);
        }
        for (id, serial) in self.ids.iter().zip(&self.serials) {
            if !transferable(&a, id, &self.from)
                || b.tasks.contains_key(id)
                || state.grants.get(id).is_none_or(|(_, _, s)| s != serial)
            {
                return Err(TransferError::Changed);
            }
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
        for id in &self.ids {
            let mut task = a.tasks.remove(id).unwrap();
            task.owner_session_id = Some(self.to.session_id.clone());
            if task.pgid > 1 {
                a.native_reaps.retain(|r| {
                    if r.pgid.load(Ordering::Acquire) == task.pgid && !r.token.is_cancelled() {
                        b.native_reaps.push(r.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            a.forwarded.insert(id.clone(), (*dst).clone());
            a.unobserved.remove(id);
            a.management.finished(id);
            b.management
                .services
                .insert(id.clone(), Some(self.commit_id.clone()));
            b.unobserved.insert(id.clone());
            a.received.remove(id);
            b.received.insert(id.clone());
            state.grants.remove(id);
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
            b.tasks.insert(id.clone(), task);
        }
        a.active_count -= self.ids.len();
        a.undelivered_count -= self.ids.len();
        b.incoming -= self.ids.len();
        b.active_count += self.ids.len();
        b.undelivered_count += self.ids.len();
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
        assert!(matches!(reserve(), Err(TransferError::Denied)));
        for (role, durable) in [(false, true), (true, false)] {
            assert_eq!(
                dir.authorize_service(&id, &from, &to, role, durable),
                Err(TransferError::Denied)
            );
        }
        dir.authorize_service(&id, &from, &to, true, true).unwrap();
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
        directory
            .authorize_service(&id, &from, &to, true, true)
            .unwrap();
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
        directory
            .authorize_service(&id, &from, &to, true, true)
            .unwrap();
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
        assert!(saved.observed.is_none());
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
        tree.authorize_service(&id, &from, &to, true, true).unwrap();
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
            Err(TransferError::Changed)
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
            directory
                .authorize_service(&id, &from, &to, true, true)
                .unwrap();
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
        registry.bind_stop_authority(name);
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
                src.commit_terminal(&key, TerminationReason::ModelStopped, false, false, None);
            }),
        );
        count
    }
    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_matrix() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);
        let old = sample(&parent, "early");
        let ancestor = OwnerKey {
            session_id: "ancestor".into(),
            generation: 1,
        };
        let unrelated = Arc::new(TaskRegistry::new());
        unrelated.set_owner_session_id("ancestor");
        directory.bind(ancestor.clone(), None, &unrelated);
        assert_eq!(
            directory.authorize_supervision(&id, &from, &ancestor),
            Err(TransferError::Denied)
        );
        type Args = crate::implementations::kill_task::KillTaskArgs;
        for args in [
            serde_json::json!({"task_ids":[id]}),
            serde_json::json!({"task_id":id,"authority":"rescue"}),
            serde_json::json!({"arguments":{"task_id":id}}),
        ] {
            assert!(serde_json::from_value::<Args>(args).is_err());
        }
        assert!(!request(&parent, &old, &id).await.ok);
        directory.authorize_supervision(&id, &from, &to).unwrap();
        let granted = sample(&parent, "granted");
        let sibling = Arc::new(TaskRegistry::new());
        sibling.set_owner_session_id("sibling");
        assert!(!request(&sibling, &granted, &id).await.ok);
        assert!(
            !request(&parent, &granted, &format!("/root/worker:{id}"))
                .await
                .ok
        );
        assert!(!request(&parent, &old, &id).await.ok);
        directory.revoke_supervision(&id);
        assert!(!request(&parent, &granted, &id).await.ok);
        directory.authorize_supervision(&id, &from, &to).unwrap();
        let stale = sample(&parent, "stale");
        child.append_log_chunk(&id, b"progress");
        let refusal = request(&parent, &stale, &id).await;
        assert!(!refusal.ok && refusal.prompt_text.contains("恢复进展"));
        assert_eq!(signals.load(Ordering::Acquire), 0);
        directory.authorize_supervision(&id, &from, &to).unwrap();
        let now = sample(&parent, "new");
        let (a, b) = tokio::join!(request(&parent, &now, &id), request(&parent, &now, &id));
        assert!(a.ok || b.ok);
        assert_eq!(signals.load(Ordering::Acquire), 1);
        assert_eq!(directory.lookup(&id), Some(from));
        assert!(parent.record_snapshot(&id).is_none());
        assert!(child.record_snapshot(&id).unwrap().observed.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_wins_before_batch_and_invalidates_all_grants() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let ids = [service(&child, 0), service(&child, 0)];
        let first = &ids[0];
        let count = count_stops(&child, first);
        for id in &ids {
            directory
                .authorize_service(id, &from, &to, true, true)
                .unwrap();
        }
        let reservation = directory.reserve_transfer(&ids, &from, &to).unwrap();
        let rev = child.versioned_records().0;
        directory.authorize_supervision(first, &from, &to).unwrap();
        let obsolete = sample(&parent, "obsolete");
        child.resume_self_management();
        assert!(!request(&parent, &obsolete, first).await.ok);
        assert!(child.try_pause_commands().is_none());
        assert_eq!(count.load(Ordering::Acquire), 0);
        assert!(request(&child, &sample(&child, "self"), first).await.ok);
        assert!(reservation
            .commit_at(&child, rev, || panic!("stale close"))
            .is_err());
        assert!(parent.record_snapshots().is_empty());
        assert_eq!(count.load(Ordering::Acquire), 1);
        assert_eq!(directory.lookup(&ids[1]), Some(from.clone()));
        directory
            .authorize_supervision(&ids[1], &from, &to)
            .unwrap();
        let pending = sample(&parent, "old-generation");
        let replacement = Arc::new(TaskRegistry::new());
        replacement.set_owner_session_id("root");
        directory.bind(
            OwnerKey {
                generation: 2,
                ..to
            },
            None,
            &replacement,
        );
        assert!(!request(&parent, &pending, &ids[1]).await.ok);
        assert!(!request(&replacement, &pending, &ids[1]).await.ok);
        assert!(child.stop_reason(&ids[1]).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_service_revocation_preserves_owner_but_denies_both_samples() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);
        directory
            .authorize_service(&id, &from, &to, true, true)
            .unwrap();
        let reservation = directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap();
        directory.revoke_service(&id);
        assert!(reservation
            .commit_at(&child, child.versioned_records().0, || true)
            .is_err());
        assert!(child.record_snapshot(&id).is_some());
        assert!(parent.record_snapshot(&id).is_none());
        directory
            .authorize_service(&id, &from, &to, true, true)
            .unwrap();
        directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap()
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        let before = sample(&parent, "before-revoke");
        directory.revoke_service(&id);
        for ctx in [before, sample(&parent, "after-revoke")] {
            let denied = request(&parent, &ctx, &id).await;
            assert!(!denied.ok);
            assert!(
                denied.prompt_text.contains("service authorization"),
                "{}",
                denied.prompt_text
            );
        }
        assert!(!request(&child, &sample(&child, "old-owner"), &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 0);
        let task = parent.record_snapshot(&id).unwrap();
        assert_eq!(task.owner_session_id.as_ref(), Some(&to.session_id));
        assert!(task.observed.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_stop_handoff() {
        let (child, parent) = pair();
        let (directory, from, to) = tree(&child, &parent);
        let id = service(&child, 0);
        let signals = count_stops(&child, &id);
        tokio::time::sleep(Duration::from_secs(121)).await;
        let mut stale = sample(&child, "alert");
        let evidence = child.stall(&id).unwrap().0;
        assert!(child.confirm_stall(&evidence));
        stale.stall_view = Arc::new([(id.clone(), evidence)].into());
        child.append_log_chunk(&id, b"alive");
        let early = sample(&parent, "before");
        directory
            .authorize_service(&id, &from, &to, true, true)
            .unwrap();
        let batch = directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap();
        batch
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        assert!(!request(&child, &stale, &id).await.ok);
        assert!(!request(&parent, &early, &id).await.ok);
        let mut replay = sample(&parent, "replay");
        replay.stall_view = stale.stall_view;
        assert!(!request(&parent, &replay, &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 0);
        assert!(request(&parent, &sample(&parent, "close"), &id).await.ok);
        assert_eq!(signals.load(Ordering::Acquire), 1);
    }
}
