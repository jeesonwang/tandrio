use std::time::{Duration, Instant};

use shell::SessionEvent;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::ui::{RailTaskLoadState, RailTaskSnapshot, SessionView};

/// A metadata reply is meaningful only for the binding and invalidation version it queried.
pub(crate) struct RailTaskReceipt {
    pub(crate) session_id: String,
    pub(crate) binding_generation: u64,
    pub(crate) refresh_version: u64,
    pub(crate) result: Result<Vec<tools::TaskRecordSnapshot>, String>,
}

/// Own-session history refresh, independent of the model and input futures.
pub(crate) struct RailTaskRefresh {
    session_id: String,
    binding_generation: u64,
    refresh_version: u64,
    records: Option<Vec<tools::TaskRecordSnapshot>>,
    running: Vec<tools::RunningTaskSnapshot>,
    invalidated: bool,
    demanded: bool,
    failed: bool,
    one_shot: bool,
    restored_demand: bool,
    retry_after: Option<Instant>,
    loading: bool,
    query_timeout: Duration,
    in_flight: Option<(u64, JoinHandle<()>)>,
    tx: mpsc::Sender<RailTaskReceipt>,
    rx: mpsc::Receiver<RailTaskReceipt>,
    #[cfg(test)]
    clock: Option<std::sync::Arc<dyn Fn() -> Instant + Send + Sync>>,
}

impl Default for RailTaskRefresh {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            session_id: String::new(),
            binding_generation: 0,
            refresh_version: 0,
            records: None,
            running: Vec::new(),
            invalidated: false,
            demanded: false,
            failed: false,
            one_shot: false,
            restored_demand: false,
            retry_after: None,
            loading: false,
            query_timeout: Duration::from_secs(5),
            in_flight: None,
            tx,
            rx,
            #[cfg(test)]
            clock: None,
        }
    }
}

impl RailTaskRefresh {
    #[cfg(test)]
    fn with_clock(
        timeout: Duration,
        clock: std::sync::Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        let mut refresh = Self::default();
        refresh.query_timeout = timeout;
        refresh.clock = Some(clock);
        refresh
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock();
        }
        Instant::now()
    }

    pub(crate) fn bind(&mut self, session_id: &str) -> u64 {
        self.cancel();
        self.binding_generation = self.binding_generation.wrapping_add(1);
        self.session_id.clear();
        self.session_id.push_str(session_id);
        self.refresh_version = 0;
        self.records = None;
        self.running.clear();
        self.invalidated = true;
        self.demanded = false;
        self.failed = false;
        self.one_shot = true;
        self.restored_demand = false;
        self.retry_after = None;
        self.loading = false;
        self.binding_generation
    }

    pub(crate) fn set_demand(&mut self, demanded: bool) {
        if demanded && !self.demanded && (self.invalidated || self.failed) {
            self.restored_demand = true;
        }
        self.demanded = demanded;
    }

    pub(crate) fn invalidate(&mut self) {
        self.refresh_version = self.refresh_version.wrapping_add(1);
        self.invalidated = true;
        self.one_shot = true;
    }

    pub(crate) fn observe_task_event(&mut self, event: &SessionEvent) {
        if let SessionEvent::TaskCompleted {
            task_id,
            duration_ms,
            termination,
            output_drain_incomplete,
            cleanup_unconfirmed,
            log_availability,
            ..
        } = event
        {
            if let Some(record) = self
                .records
                .iter_mut()
                .flatten()
                .find(|record| &record.id == task_id)
            {
                record.phase = tools::TaskPhase::Terminal;
                record.finished_at_ms = Some(record.started_at_ms.saturating_add(*duration_ms));
                record.termination = Some(termination.clone());
                record.output_drain_incomplete = *output_drain_incomplete;
                record.cleanup_unconfirmed = *cleanup_unconfirmed;
                record.log_availability = log_availability.clone();
                // Publish the known terminal state even while an older query is in flight.
                self.loading = true;
            }
        }
        self.invalidate();
    }

    /// The lightweight set detects lifecycle changes, not log growth or animation ticks.
    pub(crate) fn observe_running(&mut self, running: &[tools::RunningTaskSnapshot]) {
        if self.running.len() == running.len()
            && self
                .running
                .iter()
                .zip(running)
                .all(|(a, b)| a.id == b.id && a.command == b.command)
        {
            return;
        }
        self.running.clear();
        self.running.extend_from_slice(running);
        self.invalidate();
    }

    fn has_active(&self) -> bool {
        let records = self.records.as_deref().unwrap_or_default();
        records
            .iter()
            .any(|record| record.phase != tools::TaskPhase::Terminal)
            || self
                .running
                .iter()
                .any(|running| !records.iter().any(|record| record.id == running.id))
    }

    pub(crate) fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// No frame-clock polling is needed for retries; the loop sleeps to this deadline.
    pub(crate) fn retry_deadline(&self) -> Option<Instant> {
        if self.in_flight()
            || !self.demanded
            || !(self.restored_demand || (self.failed && self.has_active()))
        {
            None
        } else {
            Some(self.retry_after.unwrap_or_else(|| self.now()))
        }
    }

    pub(crate) fn request(&mut self, handle: &shell::SessionHandle) {
        if self.in_flight() || self.session_id != handle.session_id() {
            return;
        }
        let retry_due = self
            .retry_deadline()
            .is_some_and(|deadline| self.now() >= deadline);
        if !self.one_shot && !retry_due {
            return;
        }
        self.one_shot = false;
        self.restored_demand = false;
        self.loading = true;
        let query = handle.list_tasks_query();
        let tx = self.tx.clone();
        let session_id = self.session_id.clone();
        let binding_generation = self.binding_generation;
        let refresh_version = self.refresh_version;
        let deadline = self.query_timeout;
        let job = tokio::spawn(async move {
            let result = match tokio::time::timeout(deadline, query).await {
                Ok(result) => result,
                Err(_) => Err("background task metadata query timed out".into()),
            };
            let _ = tx
                .send(RailTaskReceipt {
                    session_id,
                    binding_generation,
                    refresh_version,
                    result,
                })
                .await;
        });
        self.in_flight = Some((refresh_version, job));
    }

    /// Tokio's bounded receiver retains the reply if select cancels this wait.
    pub(crate) async fn recv(&mut self) -> Option<RailTaskReceipt> {
        self.rx.recv().await
    }

    pub(crate) fn accept(&mut self, receipt: RailTaskReceipt) -> Option<RailTaskSnapshot> {
        if receipt.session_id != self.session_id
            || receipt.binding_generation != self.binding_generation
        {
            return None;
        }
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(version, _)| *version == receipt.refresh_version)
        {
            self.in_flight.take();
        }
        if receipt.refresh_version != self.refresh_version {
            return None;
        }
        self.loading = false;
        let state = match receipt.result {
            Ok(records) => {
                self.records = Some(records);
                self.invalidated = false;
                self.failed = false;
                self.restored_demand = false;
                self.retry_after = None;
                RailTaskLoadState::Ready
            }
            Err(_) => {
                self.invalidated = true;
                self.failed = true;
                self.retry_after = Some(self.now() + Duration::from_secs(1));
                RailTaskLoadState::Failed
            }
        };
        Some(self.snapshot(state))
    }

    fn snapshot(&self, state: RailTaskLoadState) -> RailTaskSnapshot {
        RailTaskSnapshot {
            session_id: self.session_id.clone(),
            binding_generation: self.binding_generation,
            refresh_version: self.refresh_version,
            state,
            records: self.records.clone(),
        }
    }

    pub(crate) fn publish_loading(&mut self, view: &mut dyn SessionView) {
        if std::mem::take(&mut self.loading) {
            view.set_rail_task_snapshot(&self.snapshot(RailTaskLoadState::Loading));
        }
    }

    pub(crate) fn bind_view(&mut self, handle: &shell::SessionHandle, view: &mut dyn SessionView) {
        let generation = self.bind(&handle.session_id());
        view.bind_rail_tasks(&self.session_id, generation);
        if view.hosts_overlays() {
            view.seed_child_tasks(handle.running_descendant_task_ids());
        }
        let running = handle.running_tasks();
        self.observe_running(&running);
        view.set_running_tasks(&running);
        self.request(handle);
        self.publish_loading(view);
    }

    pub(crate) fn cancel(&mut self) {
        if let Some((_, job)) = self.in_flight.take() {
            job.abort();
        }
        while self.rx.try_recv().is_ok() {}
    }
}

impl Drop for RailTaskRefresh {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shell::{session_event_channel, SessionCommand};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    fn task(id: &str, phase: tools::TaskPhase) -> tools::TaskRecordSnapshot {
        tools::TaskRecordSnapshot {
            provenance: None,
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: id.into(),
            tool_call_id: None,
            owner_session_id: Some("A".into()),
            owner_agent_path: None,
            command: format!("command {id}"),
            description: None,
            cwd: None,
            started_at_ms: 1,
            finished_at_ms: None,
            phase,
            termination: None,
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: tools::LogAvailability::Unavailable,
            output_bytes: 0,
            tail_preview: String::new(),
            delivery: None,
            needs_model_delivery: false,
            origin_branch_active: true,
        }
    }

    fn handle() -> (
        shell::SessionHandle,
        mpsc::UnboundedReceiver<SessionCommand>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (_, events) = session_event_channel();
        (
            shell::SessionHandle::from_parts(
                tx,
                events,
                "A".into(),
                PathBuf::from("/tmp"),
                PathBuf::from("/tmp/rail-history.jsonl"),
                Arc::new(tools::AtomicPermission::deny_by_default()),
            ),
            rx,
        )
    }

    async fn query(
        rx: &mut mpsc::UnboundedReceiver<SessionCommand>,
    ) -> tokio::sync::oneshot::Sender<Result<Vec<tools::TaskRecordSnapshot>, String>> {
        match tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SessionCommand::ListTasks { respond_to } => respond_to,
            _ => panic!("rail history must only query own-session metadata"),
        }
    }

    async fn receive(refresh: &mut RailTaskRefresh) -> Option<RailTaskSnapshot> {
        let receipt = tokio::time::timeout(Duration::from_secs(1), refresh.recv())
            .await
            .unwrap()
            .unwrap();
        refresh.accept(receipt)
    }

    fn controlled() -> (RailTaskRefresh, Arc<Mutex<Instant>>) {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clock = now.clone();
        (
            RailTaskRefresh::with_clock(
                Duration::from_millis(20),
                Arc::new(move || *clock.lock().unwrap()),
            ),
            now,
        )
    }

    #[test]
    fn rail_task_history_rejects_old_a_after_a_b_a() {
        let mut refresh = RailTaskRefresh::default();
        let old_a = refresh.bind("A");
        refresh.bind("B");
        let new_a = refresh.bind("A");
        assert_ne!(old_a, new_a);
        assert!(refresh
            .accept(RailTaskReceipt {
                session_id: "A".into(),
                binding_generation: old_a,
                refresh_version: 0,
                result: Ok(vec![])
            })
            .is_none());
    }

    #[tokio::test]
    async fn rail_task_history_returns_all_retained_records_and_draining_stays_active() {
        let (handle, mut commands) = handle();
        let mut refresh = RailTaskRefresh::default();
        refresh.bind("A");
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Ok(vec![
                task("old1", tools::TaskPhase::Terminal),
                task("old2", tools::TaskPhase::Terminal),
                task("live", tools::TaskPhase::Draining),
            ]))
            .unwrap();
        let snapshot = receive(&mut refresh).await.unwrap();
        assert_eq!(snapshot.state, RailTaskLoadState::Ready);
        assert_eq!(snapshot.records.unwrap().len(), 3);
        assert!(refresh.has_active());
        refresh.invalidate();
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Ok(vec![task("live", tools::TaskPhase::Terminal)]))
            .unwrap();
        receive(&mut refresh).await.unwrap();
        assert!(!refresh.has_active());
    }

    #[tokio::test]
    async fn rail_task_history_rejects_old_version_and_coalesces_invalidations() {
        let (handle, mut commands) = handle();
        let mut refresh = RailTaskRefresh::default();
        refresh.bind("A");
        refresh.request(&handle);
        let first = query(&mut commands).await;
        for _ in 0..5 {
            refresh.invalidate();
            refresh.request(&handle);
        }
        assert!(commands.try_recv().is_err());
        first
            .send(Ok(vec![task("stale", tools::TaskPhase::Running)]))
            .unwrap();
        assert!(receive(&mut refresh).await.is_none());
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Ok(vec![task("done", tools::TaskPhase::Terminal)]))
            .unwrap();
        let snapshot = receive(&mut refresh).await.unwrap();
        assert_eq!(snapshot.records.unwrap()[0].id, "done");
        refresh.request(&handle);
        assert!(commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn rail_task_history_timeout_is_failed_unknown_not_empty() {
        let (handle, mut commands) = handle();
        let (mut refresh, _) = controlled();
        refresh.bind("A");
        refresh.observe_running(&[tools::RunningTaskSnapshot {
            id: "live".into(),
            command: "sleep".into(),
            started_at_ms: 0,
        }]);
        refresh.request(&handle);
        let pending = query(&mut commands).await;
        let failed = receive(&mut refresh).await.unwrap();
        assert_eq!(failed.state, RailTaskLoadState::Failed);
        assert!(failed.records.is_none());
        assert!(refresh.has_active());
        assert!(pending.is_closed());
        refresh.request(&handle);
        assert!(!refresh.in_flight());
    }

    #[tokio::test]
    async fn rail_task_history_failed_cache_retries_only_with_visible_demand_and_deadline() {
        let (handle, mut commands) = handle();
        let (mut refresh, clock) = controlled();
        refresh.bind("A");
        refresh.set_demand(true);
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Ok(vec![task("live", tools::TaskPhase::Draining)]))
            .unwrap();
        receive(&mut refresh).await.unwrap();
        refresh.invalidate();
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Err("unavailable".into()))
            .unwrap();
        let failed = receive(&mut refresh).await.unwrap();
        assert_eq!(failed.state, RailTaskLoadState::Failed);
        assert_eq!(failed.records.unwrap()[0].id, "live");
        let failed_at = *clock.lock().unwrap();
        *clock.lock().unwrap() = failed_at + Duration::from_millis(999);
        refresh.request(&handle);
        assert!(!refresh.in_flight());
        assert!(refresh.retry_deadline().is_some());
        let version = refresh.refresh_version;
        refresh.set_demand(false);
        refresh.set_demand(true);
        refresh.request(&handle);
        assert!(
            !refresh.in_flight(),
            "restoring demand must respect the failure deadline"
        );
        assert_eq!(refresh.refresh_version, version);
        // Narrow layout, manual collapse and covering overlay all withdraw the same demand.
        for _hidden_reason in ["narrow", "collapsed", "overlay"] {
            refresh.set_demand(false);
            *clock.lock().unwrap() += Duration::from_secs(4);
            for _ in 0..4 {
                refresh.request(&handle);
            }
            assert!(!refresh.in_flight());
            assert!(refresh.retry_deadline().is_none());
            assert!(refresh.invalidated);
            assert_eq!(refresh.records.as_ref().unwrap()[0].id, "live");
            for _ in 0..4 {
                refresh.set_demand(true);
                refresh.request(&handle);
            }
            query(&mut commands)
                .await
                .send(Err("still unavailable".into()))
                .unwrap();
            receive(&mut refresh).await.unwrap();
            assert!(commands.try_recv().is_err());
            refresh.request(&handle);
            assert!(!refresh.in_flight());
        }
        *clock.lock().unwrap() += Duration::from_secs(1);
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Ok(vec![task("done", tools::TaskPhase::Terminal)]))
            .unwrap();
        receive(&mut refresh).await.unwrap();
        refresh.set_demand(false);
        refresh.set_demand(true);
        refresh.request(&handle);
        assert!(
            !refresh.in_flight(),
            "valid cache must survive visibility changes"
        );
    }

    #[tokio::test]
    async fn rail_task_history_historical_failure_has_no_automatic_retry() {
        let (handle, mut commands) = handle();
        let (mut refresh, clock) = controlled();
        refresh.bind("A");
        refresh.set_demand(true);
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Err("history unavailable".into()))
            .unwrap();
        receive(&mut refresh).await.unwrap();
        *clock.lock().unwrap() += Duration::from_secs(10);
        refresh.request(&handle);
        assert!(!refresh.in_flight());
        assert!(refresh.retry_deadline().is_none());
        refresh.set_demand(false);
        refresh.set_demand(true);
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Err("still unavailable".into()))
            .unwrap();
        receive(&mut refresh).await.unwrap();
        *clock.lock().unwrap() += Duration::from_secs(10);
        refresh.request(&handle);
        assert!(!refresh.in_flight());
    }

    #[tokio::test]
    async fn rail_task_history_hidden_inflight_finishes_without_self_renewal() {
        let (handle, mut commands) = handle();
        let (mut refresh, clock) = controlled();
        refresh.bind("A");
        refresh.set_demand(true);
        refresh.observe_running(&[tools::RunningTaskSnapshot {
            id: "live".into(),
            command: "sleep".into(),
            started_at_ms: 0,
        }]);
        refresh.request(&handle);
        let reply = query(&mut commands).await;
        refresh.set_demand(false);
        reply.send(Err("failed".into())).unwrap();
        receive(&mut refresh).await.unwrap();
        *clock.lock().unwrap() += Duration::from_secs(10);
        refresh.request(&handle);
        assert!(!refresh.in_flight());
    }

    #[tokio::test]
    async fn rail_task_history_recv_is_cancel_safe_and_rebind_and_drop_abort_query() {
        let (handle, mut commands) = handle();
        let mut refresh = RailTaskRefresh::default();
        refresh.bind("A");
        refresh.request(&handle);
        let reply = query(&mut commands).await;
        tokio::select! { biased; _ = std::future::ready(()) => {}, _ = refresh.recv() => panic!("pending") }
        reply.send(Ok(vec![])).unwrap();
        assert_eq!(
            receive(&mut refresh).await.unwrap().state,
            RailTaskLoadState::Ready
        );
        refresh.invalidate();
        refresh.request(&handle);
        let reply = query(&mut commands).await;
        refresh.bind("B");
        tokio::task::yield_now().await;
        assert!(reply.is_closed());
        refresh.bind("A");
        refresh.request(&handle);
        let reply = query(&mut commands).await;
        drop(refresh);
        tokio::task::yield_now().await;
        assert!(reply.is_closed());
    }

    #[tokio::test]
    async fn rail_task_history_honors_earlier_handle_receipt_deadline() {
        let (handle, mut commands) = handle();
        let handle = handle.with_receipt_timeout(Duration::from_millis(10));
        let mut refresh = RailTaskRefresh::default();
        refresh.bind("A");
        refresh.request(&handle);
        let pending = query(&mut commands).await;
        let failed = receive(&mut refresh).await.unwrap();
        assert_eq!(failed.state, RailTaskLoadState::Failed);
        assert!(failed.records.is_none());
        assert!(pending.is_closed());
    }

    #[tokio::test]
    async fn rail_task_history_restored_demand_during_pending_failure_queues_one_catch_up() {
        let (handle, mut commands) = handle();
        let (mut refresh, clock) = controlled();
        refresh.bind("A");
        refresh.set_demand(true);
        refresh.request(&handle);
        let pending = query(&mut commands).await;
        let version = refresh.refresh_version;
        refresh.set_demand(false);
        refresh.set_demand(true);
        refresh.set_demand(true);
        refresh.request(&handle);
        assert!(commands.try_recv().is_err());
        assert_eq!(refresh.refresh_version, version);
        pending.send(Err("history unavailable".into())).unwrap();
        let snapshot = receive(&mut refresh).await.unwrap();
        assert_eq!(snapshot.state, RailTaskLoadState::Failed);
        assert!(snapshot.records.is_none());
        assert!(!refresh.has_active());
        let failed_at = *clock.lock().unwrap();
        assert_eq!(
            refresh.retry_deadline(),
            Some(failed_at + Duration::from_secs(1))
        );
        *clock.lock().unwrap() = failed_at + Duration::from_millis(999);
        refresh.request(&handle);
        assert!(!refresh.in_flight());
        refresh.set_demand(false);
        *clock.lock().unwrap() = failed_at + Duration::from_secs(4);
        refresh.request(&handle);
        assert!(!refresh.in_flight());
        assert!(refresh.retry_deadline().is_none());
        assert!(
            refresh.restored_demand,
            "hiding must preserve queued catch-up intent"
        );
        refresh.set_demand(true);
        for _ in 0..4 {
            refresh.request(&handle);
        }
        query(&mut commands)
            .await
            .send(Err("still unavailable".into()))
            .unwrap();
        assert!(commands.try_recv().is_err());
        receive(&mut refresh).await.unwrap();
        *clock.lock().unwrap() += Duration::from_secs(10);
        for _ in 0..4 {
            refresh.set_demand(true);
            refresh.request(&handle);
        }
        assert!(
            !refresh.in_flight(),
            "history catch-up failure must not auto-loop"
        );
        assert!(refresh.retry_deadline().is_none());
    }

    #[tokio::test]
    async fn rail_task_history_restored_demand_during_pending_success_needs_no_catch_up() {
        let (handle, mut commands) = handle();
        let (mut refresh, clock) = controlled();
        refresh.bind("A");
        refresh.set_demand(true);
        refresh.request(&handle);
        let pending = query(&mut commands).await;
        let version = refresh.refresh_version;
        refresh.set_demand(false);
        refresh.set_demand(true);
        pending
            .send(Ok(vec![task("history", tools::TaskPhase::Terminal)]))
            .unwrap();
        let snapshot = receive(&mut refresh).await.unwrap();
        assert_eq!(snapshot.state, RailTaskLoadState::Ready);
        assert_eq!(snapshot.records.unwrap()[0].id, "history");
        assert_eq!(refresh.refresh_version, version);
        assert!(!refresh.restored_demand);
        *clock.lock().unwrap() += Duration::from_secs(10);
        refresh.request(&handle);
        assert!(
            !refresh.in_flight(),
            "successful in-flight history satisfies restored demand"
        );
        assert!(refresh.retry_deadline().is_none());
        assert!(commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn rail_task_history_cached_active_record_keeps_retry_deadline_when_completion_refresh_fails(
    ) {
        let (handle, mut commands) = handle();
        let (mut refresh, clock) = controlled();
        let gen = refresh.bind("A");
        refresh.set_demand(true);
        let running = [tools::RunningTaskSnapshot {
            id: "t1".into(),
            command: "cargo test".into(),
            started_at_ms: 0,
        }];
        refresh.observe_running(&running);
        let ready = refresh
            .accept(RailTaskReceipt {
                session_id: "A".into(),
                binding_generation: gen,
                refresh_version: refresh.refresh_version,
                result: Ok(vec![task("t1", tools::TaskPhase::Running)]),
            })
            .unwrap();
        assert_eq!(ready.state, RailTaskLoadState::Ready);

        // Task exits in lightweight snapshot while metadata refresh subsequently fails.
        refresh.observe_running(&[]);
        refresh.request(&handle);
        query(&mut commands)
            .await
            .send(Err("metadata unavailable".into()))
            .unwrap();
        let failed = receive(&mut refresh).await.unwrap();
        assert_eq!(failed.state, RailTaskLoadState::Failed);
        assert!(failed
            .records
            .as_ref()
            .unwrap()
            .iter()
            .any(|r| r.phase != tools::TaskPhase::Terminal));
        let failed_at = *clock.lock().unwrap();
        assert_eq!(
            refresh.retry_deadline(),
            Some(failed_at + Duration::from_secs(1))
        );

        *clock.lock().unwrap() = failed_at + Duration::from_secs(1);
        refresh.request(&handle);
        let mut terminal = task("t1", tools::TaskPhase::Terminal);
        terminal.termination = Some(tools::TerminationReason::Exited(0));
        query(&mut commands).await.send(Ok(vec![terminal])).unwrap();
        let recovered = receive(&mut refresh).await.unwrap();
        assert_eq!(recovered.state, RailTaskLoadState::Ready);
        assert!(refresh.retry_deadline().is_none());
    }
}
