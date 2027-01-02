//! The session actor is the single writer of wake admission. Task delivery
//! and admission have separate identities and separate retry budgets.

use super::super::{tasks::DEFAULT_MAX_NOTICE_BYTES, DeliveryState};
use super::{
    dispatch_task_notices, oneshot, NoticeFlush, SessionActor, SessionEvent, SubagentTurnOpts,
    TurnRequest, TurnStart,
};

pub(super) struct Batch {
    turn_id: String,
    anchor: Option<u64>,
    stalls: Vec<(String, u64)>,
    notices: Vec<String>,
    retried: bool,
}

impl Batch {
    pub(super) fn absorb_notices(&mut self) {
        self.notices.clear();
    }

    fn recheck(&mut self, actor: &SessionActor) {
        let registry = &actor.turn_ctx.bridge.tasks;
        let owner = registry.owner_session_id();
        if owner.as_ref() != Some(&actor.turn_ctx.executor_session_id) {
            self.stalls.clear();
            if owner.is_some() {
                self.notices.clear();
            }
        }
        self.stalls.retain(|(id, round)| {
            registry.stall_round(id) == Some(*round)
                && !registry.stall_wake_consumed(id)
                && registry.stall(id).is_some_and(|(_, _, pending)| pending)
                && registry.retainable(id)
        });
        let coordinator = actor.coordinator.lock().unwrap();
        self.notices.retain(|id| {
            coordinator.get_task(id).is_some_and(|task| {
                task.origin_branch_active
                    && matches!(&task.delivery, DeliveryState::Delivered { receipt }
                        if receipt.owner_session_id == owner
                            && receipt.task_id == *id
                            && matches!(receipt.kind, tools::DeliverySource::Notice { .. }))
            })
        });
    }
}

enum Admission {
    Accepted,
    Temporary,
    Rejected,
    Unknown,
}

impl SessionActor {
    fn can_wake(&self) -> bool {
        !self.sampler_gate_closed()
            && !self.waiting_user
            && self.queued.is_empty()
            && self.queue_edit_hold.is_none()
            && self.cancel_episode.is_none()
            && !self.exit_after_transition
            && !self.shutdown_finished
            && !self.local_teardown_done
            && self.shutdown_replies.is_empty()
            && self.shutdown_with_report_replies.is_empty()
            && !self.max_turns_exhausted()
            && !self.coordinator.lock().unwrap().auto_wake_suppressed()
    }

    pub(super) fn wake_ready(&self) -> bool {
        self.pending_wake.is_some() && self.mailbox.is_empty() && self.can_wake()
    }

    /// Transfer emits Started even for a previously delivered stall. Read
    /// the current registry, so that both Started and timer notifications
    /// coalesce and an old owner's alert cannot escape after a handoff.
    pub(super) async fn maybe_trigger_synthetic_wake(&mut self) {
        if !self.can_wake() {
            return;
        }
        self.drain_task_events();
        if let Some(pending) = self.pending_wake.take() {
            self.dispatch_wake(pending);
            if self.pending_wake.is_some() || !self.can_wake() {
                return;
            }
        }

        let registry = &self.turn_ctx.bridge.tasks;
        let pending = {
            let c = self.coordinator.lock().unwrap();
            if c.has_pending_for_wake() {
                c.pending_tasks()
            } else {
                Vec::new()
            }
        };
        let pending: Vec<_> = pending
            .into_iter()
            .filter(|id| {
                self.turn_ctx.background_task_auto_wake
                    || registry.is_retained(id)
                    || registry.received_service(id)
            })
            .collect();
        let stalls: Vec<_> = registry
            .running_snapshots()
            .into_iter()
            .filter_map(|task| {
                let round = registry.stall_round(&task.id)?;
                (!registry.stall_wake_consumed(&task.id)).then_some((task.id, round))
            })
            .collect();
        if pending.is_empty() && stalls.is_empty() {
            return;
        }
        let mut anchor = self
            .coordinator
            .lock()
            .unwrap()
            .last_committed_prompt_index();
        if anchor.is_none() {
            anchor = match self.turn_ctx.chat.items().await {
                Ok(items) => chat::rewind::indexed_prompt_indices(&items).last().copied(),
                Err(_) => chat::rewind::load_points(&self.turn_ctx.rewind.points_path())
                    .await
                    .ok()
                    .and_then(|pts| pts.last().map(|point| point.prompt_index)),
            };
            self.coordinator
                .lock()
                .unwrap()
                .set_last_committed_prompt_index(anchor);
        }
        let notices = self.deliver_wake_notices(pending).await;
        self.dispatch_wake(Batch {
            turn_id: format!("wake-{}", uuid::Uuid::now_v7()),
            anchor,
            stalls,
            notices,
            retried: false,
        });
    }

    /// Use the same delivery guard, receipt lookup and reservation as tool
    /// results. Only a committed notice can fund an idle wake. A winning
    /// tool result belongs to the already active turn.
    async fn deliver_wake_notices(&self, mut pending: Vec<String>) -> Vec<String> {
        let mut delivered = Vec::new();
        while !pending.is_empty() {
            let before = pending.len();
            let result =
                dispatch_task_notices(&self.turn_ctx, pending, DEFAULT_MAX_NOTICE_BYTES, true)
                    .await;
            delivered.extend(result.committed);
            pending = result.undelivered;
            if pending.is_empty() {
                break;
            }
            match result.stop {
                NoticeFlush::WriteFailed {
                    task_ids, error, ..
                } => {
                    let _ = self.turn_ctx.events.send(SessionEvent::Error {
                        message: format!(
                            "Background task delivery failed for {}: {error}",
                            task_ids.join(", ")
                        ),
                    });
                    pending.retain(|id| !task_ids.contains(id));
                }
                NoticeFlush::BudgetBlocked => {
                    let _ = self.turn_ctx.events.send(SessionEvent::Error {
                        message: "Background task notice budget exhausted".into(),
                    });
                    break;
                }
                _ => {}
            }
            if pending.len() == before {
                break;
            }
        }
        delivered
    }

    fn dispatch_wake(&mut self, mut batch: Batch) {
        batch.recheck(self);
        if batch.stalls.is_empty() && batch.notices.is_empty() {
            return;
        }
        // Give input and cancellation arriving during a durable write priority.
        if !self.mailbox.is_empty() || !self.deferred.is_empty() {
            self.pending_wake = Some(batch);
            return;
        }
        let admission = self.admit_wake(&batch);
        self.settle_wake(batch, admission);
    }

    fn settle_wake(&mut self, mut batch: Batch, admission: Admission) {
        match admission {
            Admission::Temporary if !batch.retried => {
                batch.retried = true;
                self.pending_wake = Some(batch);
                return;
            }
            Admission::Unknown => {
                // Never infer rejection from a lost acknowledgement. The
                // worker slot is the local authority for this exact turn ID.
                if self
                    .running
                    .as_ref()
                    .is_none_or(|run| run.prompt_id != batch.turn_id)
                {
                    tracing::warn!(turn_id = %batch.turn_id, "background wake admission unconfirmed");
                }
            }
            Admission::Accepted | Admission::Rejected | Admission::Temporary => {}
        }
        // Close automatic scheduling only. A rejected/failed wake leaves the
        // alert pending for a later user input, without granting another try
        // at the next 120 s boundary. Terminal rows are already durable.
        for (id, round) in batch.stalls {
            self.turn_ctx.bridge.tasks.consume_stall_wake(&id, round);
        }
    }

    fn admit_wake(&mut self, batch: &Batch) -> Admission {
        let request = TurnRequest::BackgroundWake;
        let turn_id = &batch.turn_id;
        if self.turn_ctx.events.is_closed()
            || self.turn_ctx.sampling_blocked
            || self
                .unavailable_providers()
                .contains(&self.turn_ctx.route_name)
        {
            return Admission::Rejected;
        }
        let Ok(queue) = self.prepare_queue_change(Some((turn_id, &request, false, false)), false)
        else {
            return Admission::Temporary;
        };
        let Ok(completion) = self.turn_ctx.events.prepare_completion(turn_id) else {
            return Admission::Temporary;
        };
        let generation = self.allocate_turn_generation();
        let event = SessionEvent::BackgroundWakeStarted {
            turn_id: turn_id.clone(),
            task_ids: batch
                .notices
                .iter()
                .chain(batch.stalls.iter().map(|(id, _)| id))
                .cloned()
                .collect(),
        };
        let start = match self
            .turn_ctx
            .events
            .prepare_turn_start(turn_id, generation, event, &mut None)
        {
            Ok(start) if start.can_bind_start(turn_id, generation) => start,
            Err(error) if error.is_budget() => return Admission::Temporary,
            _ => return Admission::Rejected,
        };
        let execution_permit = match &self.turn_ctx.inbox_drainer {
            Some(drainer) => match drainer.claim_background_wake(turn_id) {
                Ok(permit) => permit,
                Err(std::io::ErrorKind::WouldBlock) => return Admission::Temporary,
                Err(_) => return Admission::Rejected,
            },
            None => None,
        };
        self.commit_queue_change(queue);
        let (dummy_tx, _) = oneshot::channel();
        let started = self.start_turn_input_with_wake_opts(
            turn_id.clone(),
            TurnStart {
                request,
                persisted_prompt_index: batch.anchor,
            },
            dummy_tx,
            Some((generation, start)),
            SubagentTurnOpts {
                execution_permit,
                skill: None,
            },
        );
        if started {
            completion.commit();
        }
        self.publish_queue_state();
        if started {
            Admission::Accepted
        } else {
            Admission::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{build_actor_for_test, close_bg_actor};
    use super::*;
    use crate::session::{
        AgentInboxDrainer, NextAgentTurn, SessionCommand, SessionEventReceiver, TurnOutcome,
    };
    use std::collections::VecDeque;
    use std::io::ErrorKind;
    use std::sync::{Arc, Mutex};
    use tokio::time::{self, Duration};
    use tools::{OwnerKey, TaskDirectory, TaskRegistry, TerminationReason::Exited};

    #[derive(Default)]
    struct Gate {
        failures: Mutex<VecDeque<ErrorKind>>,
        claims: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl AgentInboxDrainer for Gate {
        fn claim_background_wake(
            &self,
            id: &str,
        ) -> Result<Option<Arc<dyn std::any::Any + Send + Sync>>, ErrorKind> {
            self.claims.lock().unwrap().push(id.into());
            match self.failures.lock().unwrap().pop_front() {
                Some(error) => Err(error),
                None => Ok(None),
            }
        }
        async fn drain_ready(&self, _: bool, _: bool, _: &str) -> Result<usize, String> {
            Ok(0)
        }
        fn on_sampling_submitted(&self, _: &[String]) {}
        fn on_turn_finished_and_claim_next(
            &self,
            _: &str,
            _: &TurnOutcome,
            _: bool,
            _: bool,
        ) -> Option<NextAgentTurn> {
            None
        }
    }

    async fn fixture(
        dir: &tempfile::TempDir,
        failures: &[ErrorKind],
    ) -> (
        SessionActor,
        Arc<TaskRegistry>,
        Arc<Gate>,
        SessionEventReceiver,
        sampler::ScriptedProbe,
    ) {
        let cwd = dir.path().to_owned();
        let (mut actor, _, _, probe, events) = tokio::task::spawn_blocking(move || {
            build_actor_for_test(
                cwd.join("wake.jsonl"),
                cwd,
                vec![],
                "test",
                Default::default(),
                Default::default(),
                Default::default(),
                (0..2)
                    .map(|_| {
                        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Error {
                            request_id: String::new(),
                            error: sampler::SamplingError::Transport {
                                message: "test failure".into(),
                            },
                        }])
                    })
                    .collect(),
            )
        })
        .await
        .unwrap();
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        tasks.set_owner_session_id(actor.turn_ctx.executor_session_id.clone());
        let (sink, rx) = tools::TaskEventSink::channel();
        tasks.set_event_sink(sink);
        actor.task_event_rx = rx;
        actor.turn_ctx.background_task_auto_wake = false;
        let gate = Arc::new(Gate::default());
        gate.failures.lock().unwrap().extend(failures);
        actor.turn_ctx.inbox_drainer = Some(gate.clone());
        (actor, tasks, gate, events, probe)
    }

    fn register(tasks: &TaskRegistry) -> String {
        tasks.register_reserved(
            tasks
                .reserve_capacity()
                .unwrap()
                .with_origin(tools::TaskOriginRef {
                    origin_session_id: tasks.owner_session_id().unwrap(),
                    origin_agent_path: "/root/worker".into(),
                    started_turn_id: "launch".into(),
                    generation: 1,
                }),
            "service".into(),
            0,
            Default::default(),
            None,
        )
    }

    async fn advance(seconds: u64) {
        time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
    }

    async fn alert_after(tasks: &TaskRegistry, seconds: u64) {
        let alerts = tasks.stall_notify();
        let next = alerts.notified();
        advance(seconds).await;
        // Wait for publication, allowing the timer wheel's 1 ms rounding.
        time::timeout(Duration::from_millis(2), next).await.unwrap();
    }

    fn wakes(events: &mut SessionEventReceiver) -> Vec<Vec<String>> {
        let mut started = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::BackgroundWakeStarted { task_ids, .. } = event {
                started.push(task_ids);
            }
        }
        started
    }

    // A pending chat or log write must not let Tokio jump to the next
    // 120-second alert while another thread services the request.
    async fn at_current_time<T>(op: impl std::future::Future<Output = T>) -> T {
        let started = std::time::Instant::now();
        tokio::pin!(op);
        loop {
            tokio::select! {
                biased;
                value = &mut op => return value,
                _ = tokio::task::yield_now() => {
                    assert!(started.elapsed() < Duration::from_secs(5), "wake operation stalled");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_b02_wake_transfer_preserves_timeline_and_rearms_only_new_owner() {
        for early in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, parent, gate, mut events, _) = fixture(&dir, &[]).await;
            let child = Arc::new(TaskRegistry::new());
            let from = OwnerKey {
                session_id: "child".into(),
                generation: 1,
            };
            let to = OwnerKey {
                session_id: parent.owner_session_id().unwrap(),
                generation: 1,
            };
            child.set_owner_session_id(from.session_id.clone());
            let directory = Arc::new(TaskDirectory::default());
            directory.bind(from.clone(), Some(to.session_id.clone()), &child);
            directory.bind(to.clone(), None, &parent);
            let id = register(&child);
            advance(90).await;
            if !early {
                alert_after(&child, 30).await;
                let (e, _, true) = child.stall(&id).unwrap() else {
                    panic!()
                };
                assert!(child.confirm_stall(&e));
                assert!(child.stall_wake_consumed(&id));
                assert!(child.mark_stall_reminded(&id, child.stall_round(&id).unwrap()));
                advance(5).await;
            }
            let transfer = directory
                .reserve_transfer(std::slice::from_ref(&id), &from, &to)
                .unwrap();
            at_current_time(transfer.prepare()).await.unwrap();
            transfer
                .commit_at(&child, child.versioned_records().0, || true)
                .unwrap();
            assert!(child.stall(&id).is_none());
            assert!(parent.received_service(&id));
            assert!(!parent.stall_wake_consumed(&id));
            let event = actor.task_event_rx.try_recv().unwrap();
            at_current_time(actor.handle_task_event(event.clone())).await;
            if early {
                assert!(actor.running.is_none());
                advance(29).await;
                assert!(parent.stall(&id).is_none());
                alert_after(&parent, 1).await;
                at_current_time(actor.maybe_trigger_synthetic_wake()).await;
            }
            let (e, p, pending) = parent.stall(&id).unwrap();
            assert_eq!(e.owner_session_id, to.session_id);
            let expected = if early { 120_000 } else { 125_000 };
            assert!((expected..=expected + 1).contains(&p.idle_ms), "{p:?}");
            assert_eq!(e.stall_count, 1);
            assert!(pending, "admission does not deliver the alert");
            assert!(parent.stall_wake_consumed(&id));
            assert_eq!(parent.stall_reminded(&id), !early);
            at_current_time(actor.handle_task_event(event)).await;
            assert_eq!(wakes(&mut events), vec![vec![id.clone()]]);
            assert_eq!(gate.claims.lock().unwrap().len(), 1);
            assert!(parent.confirm_stall(&e));
            parent
                .commit_terminal(&id, Exited(0), false, false, None)
                .unwrap();
            close_bg_actor(actor).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_wake_retries_once_or_stops_on_permanent_refusal_and_new_progress() {
        use ErrorKind::{PermissionDenied, WouldBlock};
        for (failures, expected, recovered) in [
            (vec![WouldBlock], 2, false),
            (vec![WouldBlock, WouldBlock], 2, false),
            (vec![PermissionDenied], 1, false),
            (vec![WouldBlock], 1, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, tasks, gate, mut events, _) = fixture(&dir, &failures).await;
            let id = register(&tasks);
            alert_after(&tasks, 120).await;
            at_current_time(actor.maybe_trigger_synthetic_wake()).await;
            assert_eq!(gate.claims.lock().unwrap().len(), 1);
            if failures[0] == WouldBlock {
                assert!(actor.wake_ready());
                assert!(!tasks.stall_wake_consumed(&id));
            }
            if recovered {
                tasks.append_log_chunk(&id, b"output");
            }
            at_current_time(actor.maybe_trigger_synthetic_wake()).await;
            assert!(!actor.wake_ready());
            let admitted = expected > failures.len();
            assert_eq!(actor.running.is_some(), admitted);
            assert_eq!(wakes(&mut events).len(), usize::from(admitted));
            if !admitted && !recovered {
                assert!(tasks.stall(&id).unwrap().2);
                alert_after(&tasks, 120).await;
                at_current_time(actor.maybe_trigger_synthetic_wake()).await;
                assert_eq!(tasks.stall(&id).unwrap().0.stall_count, 2);
            }
            let ids = gate.claims.lock().unwrap().clone();
            assert_eq!(ids.len(), expected);
            assert!(ids.iter().all(|id| *id == ids[0]));
            tasks
                .commit_terminal(&id, Exited(0), false, false, None)
                .unwrap();
            close_bg_actor(actor).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_wake_interrupted_waits_for_real_input_and_busy_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, tasks, gate, mut events, probe) = fixture(&dir, &[]).await;
        let id = register(&tasks);
        alert_after(&tasks, 120).await;
        actor
            .coordinator
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(true);
        actor.maybe_trigger_synthetic_wake().await;
        assert!(!tasks.stall_wake_consumed(&id));
        assert!(tasks.stall(&id).unwrap().2);
        let tx = actor.cmd_tx.clone();
        let (respond_to, result) = oneshot::channel();
        tx.send(SessionCommand::Prompt {
            prompt_id: "user".into(),
            text: "continue".into(),
            image_spans: vec![],
            route: crate::session::FollowUpRoute::Queue,
            respond_to,
            accepted_to: None,
            client_submission: None,
        })
        .unwrap();
        assert!(!tasks.stall_wake_consumed(&id));
        time::resume();
        let runner = tokio::spawn(actor.run());
        time::timeout(Duration::from_secs(5), result)
            .await
            .unwrap()
            .unwrap();
        let samples = probe.captured_requests();
        assert_eq!(samples.len(), 1);
        assert!(samples[0].items.iter().any(|item| matches!(item,
            protocol::ConversationItem::SystemReminder(r)
            if r.content.contains(&id) && r.content.contains("suspected_stall")
        )));
        assert!(!tasks.stall(&id).unwrap().2);
        assert!(tasks.stall_wake_consumed(&id));
        assert!(gate.claims.lock().unwrap().is_empty());
        assert!(wakes(&mut events).is_empty());
        tasks
            .commit_terminal(&id, Exited(0), false, false, None)
            .unwrap();
        let (respond_to, done) = oneshot::channel();
        tx.send(SessionCommand::ConfirmShutdown { respond_to })
            .unwrap();
        done.await.unwrap().unwrap();
        runner.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_wake_unknown_receipt_never_resends() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, tasks, gate, _events, _) = fixture(&dir, &[]).await;
        let id = register(&tasks);
        alert_after(&tasks, 120).await;
        actor.settle_wake(
            Batch {
                turn_id: "lost".into(),
                anchor: None,
                stalls: vec![(id.clone(), tasks.stall_round(&id).unwrap())],
                notices: vec![],
                retried: false,
            },
            Admission::Unknown,
        );
        alert_after(&tasks, 120).await;
        actor.maybe_trigger_synthetic_wake().await;
        assert!(gate.claims.lock().unwrap().is_empty());
        assert!(tasks.stall(&id).unwrap().2);
        tasks
            .commit_terminal(&id, Exited(0), false, false, None)
            .unwrap();
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_wake_terminal_receipt_precedes_admission_and_retry_never_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, tasks, gate, mut events, _) = fixture(&dir, &[ErrorKind::WouldBlock]).await;
        let id = register(&tasks);
        let ordinary = register(&tasks);
        tasks.mark_retained(std::slice::from_ref(&id));
        let snap = tasks
            .commit_terminal(&id, Exited(7), false, false, None)
            .unwrap();
        tasks
            .commit_terminal(&ordinary, Exited(0), false, false, None)
            .unwrap();
        actor.maybe_trigger_synthetic_wake().await;
        assert!(actor.wake_ready());
        assert!(wakes(&mut events).is_empty());
        let receipt = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
        assert_eq!(receipt.task_id, id);
        assert_eq!(receipt.owner_session_id, tasks.owner_session_id());
        assert!(matches!(receipt.kind, tools::DeliverySource::Notice { .. }));
        assert!(tasks.record_snapshot(&ordinary).unwrap().delivery.is_none());
        actor
            .handle_task_event(tools::TaskLifecycleEvent::Completed(Box::new(
                tools::TaskCompleteEvent {
                    id: id.clone(),
                    snapshot: snap,
                },
            )))
            .await;
        assert_eq!(wakes(&mut events), vec![vec![id.clone()]]);
        let ids = gate.claims.lock().unwrap().clone();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
        assert_eq!(tasks.record_snapshot(&id).unwrap().delivery, Some(receipt));
        let history = actor.turn_ctx.chat.items().await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|item| matches!(item,
                    protocol::ConversationItem::BackgroundTaskNotice(n)
                    if n.entries.iter().any(|e| e.task_id == id && e.exit_code == Some(7))
                ))
                .count(),
            1
        );
        close_bg_actor(actor).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p1_wake_merges_stalls_with_transferred_terminal_and_skips_tool_winner() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, parent, gate, mut events, _) = fixture(&dir, &[]).await;
        let child = Arc::new(TaskRegistry::new());
        let from = OwnerKey {
            session_id: "child".into(),
            generation: 1,
        };
        let to = OwnerKey {
            session_id: parent.owner_session_id().unwrap(),
            generation: 1,
        };
        child.set_owner_session_id(from.session_id.clone());
        let directory = Arc::new(TaskDirectory::default());
        directory.bind(from.clone(), Some(to.session_id.clone()), &child);
        directory.bind(to.clone(), None, &parent);
        let transferred = register(&child);
        let transfer = directory
            .reserve_transfer(std::slice::from_ref(&transferred), &from, &to)
            .unwrap();
        transfer.prepare().await.unwrap();
        transfer
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        let tool = register(&parent);
        let quiet = register(&parent);
        parent.mark_retained(std::slice::from_ref(&tool));
        alert_after(&parent, 120).await;
        assert!(parent.stall(&transferred).is_some());
        child
            .commit_terminal(&transferred, Exited(7), false, false, None)
            .unwrap();
        parent
            .commit_terminal(&tool, Exited(0), false, false, None)
            .unwrap();
        actor.drain_task_events();
        actor
            .coordinator
            .lock()
            .unwrap()
            .on_terminal_tool_result_persisted(
                std::slice::from_ref(&tool),
                "get-task",
                None,
                &parent,
            );
        time::resume();
        actor.maybe_trigger_synthetic_wake().await;
        assert_eq!(gate.claims.lock().unwrap().len(), 1);
        assert_eq!(
            wakes(&mut events),
            vec![vec![transferred.clone(), quiet.clone()]]
        );
        let record = parent.record_snapshot(&transferred).unwrap();
        assert_eq!(record.termination, Some(Exited(7)));
        assert_eq!(
            record.delivery.unwrap().owner_session_id,
            Some(to.session_id)
        );
        assert!(parent.stall(&transferred).is_none());
        assert!(parent.stall_wake_consumed(&quiet));
        assert!(parent.stall(&quiet).unwrap().2);
        assert_eq!(actor.coordinator.lock().unwrap().delivered_count(), 2);
        parent
            .commit_terminal(&quiet, Exited(0), false, false, None)
            .unwrap();
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_wake_sampling_error_120_240_360_then_output_and_new_round() {
        let dir = tempfile::tempdir().unwrap();
        let (actor, tasks, gate, mut events, probe) = fixture(&dir, &[]).await;
        let tx = actor.cmd_tx.clone();
        let runner = tokio::spawn(actor.run());
        let barrier = || async {
            let (respond_to, rx) = oneshot::channel();
            tx.send(SessionCommand::ListTasks { respond_to }).unwrap();
            rx.await.unwrap().unwrap();
        };
        barrier().await;
        time::pause();
        let id = register(&tasks);
        tasks.mark_retained(std::slice::from_ref(&id));
        let mut first_round = None;
        for n in 1..=4 {
            if n == 4 {
                tasks.append_log_chunk(&id, b"resumed");
                assert!(tasks.stall(&id).is_none());
            }
            alert_after(&tasks, 120).await;
            time::resume();
            let round = tasks.stall_round(&id).unwrap();
            assert_eq!(tasks.stall(&id).unwrap().0.stall_count, n);
            if n == 1 || n == 4 {
                if n == 1 {
                    first_round = Some(round);
                } else {
                    assert_ne!(first_round, Some(round));
                }
                time::timeout(Duration::from_secs(5), async {
                    let mut started = false;
                    loop {
                        match events.recv().await.unwrap() {
                            SessionEvent::BackgroundWakeStarted { task_ids, .. } => {
                                assert!(!started);
                                assert_eq!(task_ids, vec![id.clone()]);
                                started = true;
                            }
                            SessionEvent::TurnEnded { outcome, .. } => {
                                assert!(started);
                                assert!(matches!(outcome, TurnOutcome::Error { .. }));
                                break;
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .unwrap();
                assert!(!tasks.stall(&id).unwrap().2);
            } else {
                assert_eq!(first_round, Some(round));
                assert!(tasks.stall(&id).unwrap().2);
            }
            barrier().await;
            assert_eq!(
                gate.claims.lock().unwrap().len(),
                if n == 4 { 2 } else { 1 }
            );
            assert!(tasks.stall_wake_consumed(&id));
            time::pause();
        }
        time::resume();
        let samples = probe.captured_requests();
        assert_eq!(samples.len(), 2);
        for sample in samples {
            assert!(sample.items.iter().any(|item| matches!(item,
                protocol::ConversationItem::SystemReminder(r)
                if r.content.contains(&id) && r.content.contains("suspected_stall")
                    && r.content.contains("idle_ms:") && r.content.contains("output_tail:")
            )));
        }
        tasks
            .commit_terminal(&id, Exited(0), false, false, None)
            .unwrap();
        let (respond_to, done) = oneshot::channel();
        tx.send(SessionCommand::ConfirmShutdown { respond_to })
            .unwrap();
        done.await.unwrap().unwrap();
        runner.await.unwrap();
    }
}
