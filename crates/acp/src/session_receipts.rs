//! Lifecycle-owned response obligations. Waiters hold weak service links only.
use super::*;
use crate::resources::TurnLease;
use crate::sdk_transport::{WriteReceipt, WriteTicket};
use crate::session::TurnGuard;
use crate::transport::RpcToken;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
pub(crate) struct ReceiptOwner {
    _turn: Option<TurnGuard>,
    _lease: Option<TurnLease>,
    _foreground: Option<crate::session::ForegroundOwner>,
    setup: Option<SessionSetup>,
}

impl ReceiptOwner {
    pub(crate) fn turn(turn: TurnGuard) -> Self {
        Self {
            _turn: Some(turn),
            ..Self::default()
        }
    }
    pub(crate) fn lease(lease: TurnLease) -> Self {
        Self {
            _lease: Some(lease),
            ..Self::default()
        }
    }
    pub(crate) fn foreground(owner: crate::session::ForegroundOwner) -> Self {
        Self {
            _foreground: Some(owner),
            ..Self::default()
        }
    }
    pub(crate) fn setup(setup: SessionSetup) -> Self {
        Self {
            setup: Some(setup),
            ..Self::default()
        }
    }
}

struct ReceiptState {
    owners: Vec<ReceiptOwner>,
    tickets: Option<Vec<WriteTicket>>,
    written: bool,
    closing: bool,
    operation_active: bool,
    close_authority: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
    close_report: Option<CleanupReport>,
    deferred_close: bool,
    batch: Option<agent_client_protocol::ResponseBatchId>,
}

pub(super) struct ReceiptEntry {
    id: RpcToken,
    session: String,
    state: Mutex<ReceiptState>,
    changed: Arc<tokio::sync::Notify>,
    close: Arc<tokio::sync::Mutex<()>>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct ReceiptTasks {
    active: AtomicUsize,
    changed: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-support"))]
struct ReceiptTask(Arc<ReceiptTasks>);

#[cfg(any(test, feature = "test-support"))]
impl ReceiptTasks {
    fn start(self: &Arc<Self>) -> ReceiptTask {
        self.active.fetch_add(1, Ordering::SeqCst);
        ReceiptTask(self.clone())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ReceiptTask {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.changed.notify_waiters();
        }
    }
}

#[derive(Default)]
pub(super) struct PendingReceipts {
    entries: Mutex<HashMap<u64, Arc<ReceiptEntry>>>,
    stop: tokio_util::sync::CancellationToken,
    #[cfg(any(test, feature = "test-support"))]
    tasks: Arc<ReceiptTasks>,
}

#[cfg(any(test, feature = "test-support"))]
impl PendingReceipts {
    fn start_task(&self) -> ReceiptTask {
        self.tasks.start()
    }
}

#[cfg(not(any(test, feature = "test-support")))]
struct ReceiptTask;

#[cfg(not(any(test, feature = "test-support")))]
impl PendingReceipts {
    #[inline(always)]
    fn start_task(&self) -> ReceiptTask {
        ReceiptTask
    }
}

/// Request scope carries only identity and a weak operation-completion handle.
/// Its Drop never confirms the terminal write or removes the retained setup.
pub(crate) struct SetupResponse {
    rpc: RpcToken,
    batch: Option<agent_client_protocol::ResponseBatchId>,
    _operation: ReceiptOperation,
}

impl SetupResponse {
    pub(crate) fn rpc(&self) -> RpcToken {
        self.rpc
    }
}

pub(crate) struct ReceiptOperation {
    service: ServiceLink,
    id: RpcToken,
}

impl Drop for ReceiptOperation {
    fn drop(&mut self) {
        if let Some(service) = self.service.upgrade() {
            service.finish_receipt_operation(self.id);
        }
    }
}

impl Drop for PendingReceipts {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl SessionLifecycleService {
    pub(crate) fn setup_response(
        &self,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) -> SetupResponse {
        let rpc = RpcToken::fresh();
        SetupResponse {
            rpc,
            batch,
            _operation: self.receipt_operation(rpc),
        }
    }

    pub(crate) fn retain_setup(
        &self,
        mut setup: SessionSetup,
        response: &SetupResponse,
    ) -> AcpResult<SessionSetup> {
        let id = setup.session.handle.session_id();
        if setup.lifecycle_guard.is_none() {
            setup.lifecycle_guard = Some(Arc::new(self.operation(&id).try_lock_owned().map_err(
                |_| ProtocolError::invalid_request("session lifecycle operation in progress"),
            )?));
        }
        setup.receipt = Some(response.rpc);
        self.retain_receipt(response.rpc, &id, ReceiptOwner::setup(setup.clone()));
        self.bind_receipt_batch(response.rpc, response.batch);
        Ok(setup)
    }

    pub(crate) fn receipt_operation(&self, id: RpcToken) -> ReceiptOperation {
        ReceiptOperation {
            service: self.link(),
            id,
        }
    }

    /// Register real ownership before the first cancellation point.
    pub(crate) fn retain_receipt(&self, id: RpcToken, session: &str, owner: ReceiptOwner) {
        let operation_active =
            owner._foreground.is_some() || owner._turn.is_some() || owner.setup.is_some();
        let mut entries = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts");
        if let Some(entry) = entries.get(&id.raw()) {
            entry.state.lock().expect("receipt").owners.push(owner);
            return;
        }
        let changed = Arc::new(tokio::sync::Notify::new());
        let close = entries
            .values()
            .find(|entry| entry.session == session)
            .map(|entry| entry.close.clone())
            .unwrap_or_default();
        entries.insert(
            id.raw(),
            Arc::new(ReceiptEntry {
                id,
                session: session.into(),
                state: Mutex::new(ReceiptState {
                    owners: vec![owner],
                    tickets: None,
                    written: false,
                    closing: false,
                    operation_active,
                    close_authority: None,
                    close_report: None,
                    deferred_close: false,
                    batch: None,
                }),
                changed: changed.clone(),
                close,
            }),
        );
        // Count the real waiter before publishing the unlocked receipt map.
        // Its guard outlives the inner future, including all cleanup it owns.
        let task = self.inner.receipts.start_task();
        drop(entries);
        let service = self.link();
        let control = self.inner.links.outbox.control();
        let stop = self.inner.receipts.stop.clone();
        tokio::spawn(async move {
            let _task = task;
            async move {
                loop {
                    let changed = changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    let Some((tickets, written)) = service
                        .upgrade()
                        .and_then(|service| service.receipt_progress(id))
                    else {
                        return;
                    };
                    if written {
                        tokio::select! {
                            _ = stop.cancelled() => return,
                            _ = &mut changed => continue,
                            _ = control.wait_termination() => {
                                if let Some(service) = service.upgrade() {
                                    if let Some(cell) = service.receipt_cell(id) {
                                        if !matches!(tokio::time::timeout(service.inner.limits.cleanup_hard, cell.seal_transport_ended()).await, Ok(Ok(()))) { return; }
                                    }
                                    service.receipt_terminated(id);
                                }
                                return;
                            }
                        }
                    }
                    let completion = async {
                        if let Some(tickets) = tickets {
                            for ticket in tickets {
                                if let WriteReceipt::TransportEnded(reason) =
                                    control.wait_receipt(ticket).await
                                {
                                    return WriteReceipt::TransportEnded(reason);
                                }
                            }
                            WriteReceipt::Written
                        } else {
                            WriteReceipt::TransportEnded(control.wait_termination().await)
                        }
                    };
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = &mut changed => continue,
                        receipt = completion => {
                            if let Some(service) = service.upgrade() {
                                match receipt {
                                    WriteReceipt::Written => service.receipt_written(id),
                                    WriteReceipt::TransportEnded(_) => {
                                        // Admission and actor execution must be stopped before
                                        // dropping a turn lease can send ReleaseTurn.
                                        if let Some(cell) = service.receipt_cell(id) {
                                            if !matches!(tokio::time::timeout(service.inner.limits.cleanup_hard, cell.seal_transport_ended()).await, Ok(Ok(()))) { return; }
                                        }
                                        service.receipt_terminated(id);
                                        return;
                                    }
                                }
                            } else {
                                return;
                            }
                            continue;
                        }
                    }
                }
            }
            .await;
        });
    }

    /// Wait for the actual receipt waiters and their cleanup futures to exit.
    /// Call after request admission has stopped; otherwise a new waiter can start.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn wait_receipt_tasks_for_test(&self) {
        let tasks = &self.inner.receipts.tasks;
        loop {
            let changed = tasks.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if tasks.active.load(Ordering::SeqCst) == 0 {
                return;
            }
            changed.await;
        }
    }

    // A test may call this only after input admission has stopped.
    #[cfg(all(test, feature = "test-local-accepted"))]
    pub(crate) fn receipt_count_for_test(&self) -> usize {
        self.inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .len()
    }

    #[cfg(all(test, feature = "test-local-accepted"))]
    pub(crate) fn local_receipt_snapshot(
        &self,
        id: RpcToken,
    ) -> Option<(bool, Option<usize>, bool)> {
        let entries = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts");
        let state = entries.get(&id.raw())?.state.lock().expect("receipt");
        Some((
            state.operation_active,
            state.tickets.as_ref().map(Vec::len),
            state.owners.iter().any(|owner| owner._turn.is_some()),
        ))
    }

    fn receipt_progress(&self, id: RpcToken) -> Option<(Option<Vec<WriteTicket>>, bool)> {
        let entries = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts");
        let state = entries.get(&id.raw())?.state.lock().expect("receipt");
        Some((state.tickets.clone(), state.written))
    }

    fn receipt_cell(&self, id: RpcToken) -> Option<SessionCell> {
        let session = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .get(&id.raw())?
            .session
            .clone();
        self.session(&session)
    }

    pub(crate) fn submit_receipt(&self, id: RpcToken, tickets: Vec<WriteTicket>) {
        if let Some(entry) = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .get(&id.raw())
        {
            let mut state = entry.state.lock().expect("receipt");
            let existing = state.tickets.get_or_insert_with(Vec::new);
            for ticket in tickets {
                if !existing.contains(&ticket) {
                    existing.push(ticket);
                }
            }
            state.written = false;
            drop(state);
            entry.changed.notify_waiters();
        }
    }

    pub(crate) fn bind_receipt_batch(
        &self,
        id: RpcToken,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) {
        if let Some(entry) = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .get(&id.raw())
        {
            entry.state.lock().expect("receipt").batch = batch;
        }
    }

    pub(crate) fn finish_unstarted_receipt(&self, id: RpcToken) {
        let removed = {
            let mut entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            let removable = entries.get(&id.raw()).is_some_and(|entry| {
                let mut state = entry.state.lock().expect("receipt");
                if !state.closing && state.tickets.is_none() {
                    release_admission_guards(&mut state);
                    true
                } else {
                    false
                }
            });
            if removable {
                entries.remove(&id.raw())
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.changed.notify_waiters();
        }
    }

    pub(crate) fn finish_ready_receipt(&self, id: RpcToken) {
        match self.receipt_progress(id) {
            Some((Some(tickets), _))
                if tickets.iter().all(|ticket| {
                    self.inner
                        .links
                        .outbox
                        .control()
                        .ticket_flush(*ticket)
                        .is_some()
                }) =>
            {
                self.receipt_written(id)
            }
            Some((None, _)) => self.finish_unstarted_receipt(id),
            _ => {}
        }
    }

    /// A peer may send its next request after flush but before the weak watcher runs.
    /// Admission only settles exact Written entries whose operation has ended.
    pub(crate) fn settle_written_receipts(&self, session: &str) {
        let control = self.inner.links.outbox.control();
        let ready = {
            let entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            entries
                .values()
                .filter_map(|entry| {
                    let state = entry.state.lock().expect("receipt");
                    (entry.session == session
                        && !state.operation_active
                        && !state.closing
                        && state.tickets.as_ref().is_some_and(|tickets| {
                            tickets
                                .iter()
                                .all(|ticket| control.ticket_flush(*ticket).is_some())
                        }))
                    .then_some(entry.id)
                })
                .collect::<Vec<_>>()
        };
        for id in ready {
            self.receipt_written(id);
        }
    }

    pub(crate) fn finish_receipt_operation(&self, id: RpcToken) {
        {
            let entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            let Some(entry) = entries.get(&id.raw()) else {
                return;
            };
            entry.state.lock().expect("receipt").operation_active = false;
            entry.changed.notify_waiters();
        }
        if let Some((Some(tickets), _)) = self.receipt_progress(id) {
            if tickets.iter().all(|ticket| {
                self.inner
                    .links
                    .outbox
                    .control()
                    .ticket_flush(*ticket)
                    .is_some()
            }) {
                self.receipt_written(id);
            }
        }
    }

    fn receipt_written(&self, id: RpcToken) {
        let control = self.inner.links.outbox.control();
        let (session, activate) = {
            let entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            let Some(entry) = entries.get(&id.raw()) else {
                return;
            };
            let mut state = entry.state.lock().expect("receipt");
            if !state.tickets.as_ref().is_some_and(|tickets| {
                tickets
                    .iter()
                    .all(|ticket| control.ticket_flush(*ticket).is_some())
            }) {
                return;
            }
            state.written = true;
            if state.closing || state.operation_active {
                return;
            }
            let activate = state.owners.iter().any(|owner| owner.setup.is_some());
            if !activate {
                release_admission_guards(&mut state);
                drop(state);
                let mut entries = entries;
                let removed = entries.remove(&id.raw());
                drop(entries);
                drop(removed);
                return;
            }
            (entry.session.clone(), true)
        };
        if activate {
            if let Some(cell) = self.session(&session) {
                cell.activate_live();
            }
        }
        let removed = {
            let mut entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            let removable = entries.get(&id.raw()).is_some_and(|entry| {
                let mut state = entry.state.lock().expect("receipt");
                if state.closing || state.operation_active {
                    return false;
                }
                // Release admission and setup guards before removing the receipt entry so a
                // concurrent caller never sees the entry gone while turn/lifecycle state is held.
                release_admission_guards(&mut state);
                true
            });
            if removable {
                entries.remove(&id.raw())
            } else {
                None
            }
        };
        drop(removed);
    }

    fn receipt_terminated(&self, id: RpcToken) {
        let removed = {
            let mut entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            // A close waiter may have been cancelled after confirmed quiescence.
            // Keep its authority and completed phase available for the next close.
            let removable = entries.get(&id.raw()).is_some_and(|entry| {
                let mut state = entry.state.lock().expect("receipt");
                if state.close_authority.is_some() && !state.deferred_close {
                    false
                } else {
                    release_admission_guards(&mut state);
                    true
                }
            });
            if removable {
                entries.remove(&id.raw())
            } else {
                None
            }
        };
        drop(removed);
    }

    pub(super) fn receipt_close_report(&self, session: &str) -> Option<CleanupReport> {
        self.inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .values()
            .filter(|entry| entry.session == session)
            .find_map(|entry| entry.state.lock().expect("receipt").close_report.clone())
    }

    pub(super) fn confirm_receipt_quiescence(&self, session: &str, report: &CleanupReport) {
        let entries = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts");
        for entry in entries.values().filter(|entry| entry.session == session) {
            entry.state.lock().expect("receipt").close_report = Some(report.clone());
        }
    }

    pub(super) fn pending_close_entry(&self, session: &str) -> Option<Arc<ReceiptEntry>> {
        self.inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .iter()
            .filter(|(_, entry)| entry.session == session)
            .min_by_key(|(key, _)| **key)
            .map(|(_, entry)| entry.clone())
    }

    pub(super) fn begin_receipt_close(
        &self,
        session: &str,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) -> AcpResult<Option<Arc<tokio::sync::OwnedMutexGuard<()>>>> {
        let entries = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts");
        let control = self.inner.links.outbox.control();
        let mut authority = None;
        for entry in entries.values().filter(|entry| entry.session == session) {
            let retained = entry.begin_close(&control, batch)?;
            authority = authority.or(retained);
        }
        Ok(authority)
    }

    pub(super) fn retain_close_authority(
        &self,
        session: &str,
        authority: Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) {
        let entries = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts");
        for entry in entries.values().filter(|entry| entry.session == session) {
            let mut state = entry.state.lock().expect("receipt");
            state.closing = true;
            state.close_authority = Some(authority.clone());
        }
    }

    /// Called only after actor/consumer quiescence. Their shutdown does not
    /// confirm terminal responses already queued in the physical writer.
    pub(super) async fn wait_close_receipts(
        &self,
        session: &str,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) {
        let entries: Vec<_> = self
            .inner
            .receipts
            .entries
            .lock()
            .expect("pending receipts")
            .values()
            .filter(|entry| entry.session == session)
            .cloned()
            .collect();
        let control = self.inner.links.outbox.control();
        for entry in entries {
            loop {
                let changed = entry.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let (tickets, active, same_batch) = {
                    let state = entry.state.lock().expect("receipt");
                    (
                        state.tickets.clone(),
                        state.operation_active,
                        batch.is_some() && batch == state.batch,
                    )
                };
                // The batch cannot be written until this close reply is submitted.
                if same_batch {
                    break;
                }
                if control.termination().is_some() {
                    return;
                }
                if let Some(tickets) = tickets {
                    for ticket in tickets {
                        if matches!(
                            control.wait_receipt(ticket).await,
                            WriteReceipt::TransportEnded(_)
                        ) {
                            return;
                        }
                    }
                    break;
                }
                if !active {
                    // No response was submitted. Explicit close has already
                    // confirmed actor/consumer shutdown, unlike future Drop.
                    break;
                }
                tokio::select! {
                    _ = &mut changed => {},
                    _ = control.wait_termination() => return,
                }
            }
        }
    }

    pub(super) fn finish_receipt_cleanup(
        &self,
        session: &str,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) {
        let (removed, deferred) = {
            let mut entries = self
                .inner
                .receipts
                .entries
                .lock()
                .expect("pending receipts");
            let keys: Vec<_> = entries
                .iter()
                .filter(|(_, entry)| entry.session == session)
                .map(|(key, _)| *key)
                .collect();
            let mut removed = Vec::new();
            let mut deferred = Vec::new();
            for key in keys {
                let entry = entries.get(&key).expect("indexed receipt");
                let mut state = entry.state.lock().expect("receipt");
                if batch.is_some() && batch == state.batch {
                    // Actor and consumer are quiescent, but the same-batch
                    // response has not necessarily reached the physical writer.
                    state.closing = false;
                    state.deferred_close = true;
                    deferred.push(entry.id);
                    drop(state);
                    entry.changed.notify_waiters();
                } else {
                    drop(state);
                    removed.push(entries.remove(&key).expect("indexed receipt"));
                }
            }
            (removed, deferred)
        };
        for entry in &removed {
            entry.changed.notify_waiters();
        }
        drop(removed);
        for id in deferred {
            self.receipt_written(id);
        }
    }
}

fn release_admission_guards(state: &mut ReceiptState) {
    for owner in &mut state.owners {
        owner._turn = None;
        owner._foreground = None;
        if let Some(setup) = &mut owner.setup {
            setup.lifecycle_guard = None;
        }
    }
}

impl ReceiptEntry {
    pub(super) fn close_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.close.clone()
    }

    pub(super) fn begin_close(
        &self,
        control: &crate::SdkTransportControl,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) -> AcpResult<Option<Arc<tokio::sync::OwnedMutexGuard<()>>>> {
        let mut state = self.state.lock().expect("receipt");
        state.closing = true;
        let same_batch = batch.is_some() && batch == state.batch;
        let setup_pending = state.owners.iter().any(|owner| owner.setup.is_some());
        let unconfirmed = match &state.tickets {
            Some(tickets) => {
                setup_pending
                    && !same_batch
                    && tickets
                        .iter()
                        .any(|ticket| control.ticket_flush(*ticket).is_none())
            }
            None => setup_pending && !same_batch && state.operation_active,
        };
        if control.termination().is_none() && unconfirmed {
            return Err(ProtocolError::internal(
                "response write unconfirmed; retry close",
            ));
        }
        Ok(state.close_authority.clone().or_else(|| {
            state.owners.iter().find_map(|owner| {
                owner
                    .setup
                    .as_ref()
                    .and_then(|setup| setup.lifecycle_guard.clone())
            })
        }))
    }
}
