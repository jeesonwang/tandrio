//! Receiver-side publication. A handoff is already committed when Started
//! arrives. Neither a notice nor the current owner list is terminal evidence.

use std::fmt::Write;

use super::{SessionActor, SessionEvent, TurnCtx};

impl SessionActor {
    pub(super) fn drain_handoff_notices(&self) {
        let ctx = &self.turn_ctx;
        let tasks = &ctx.bridge.tasks;
        for receipt in tasks.pending_handoff_notices(&ctx.executor_session_id) {
            let text = format!(
                "Task handoff committed · {} · from {:?} to {:?} · commit {} · verification pending · /tasks",
                receipt.task.task_id, receipt.previous_session_id, receipt.owner_session_id, receipt.commit_id,
            );
            // Preparing reliable delivery can enter the session tree. Claim
            // the attempt *after* preparation, rechecking the exact owner and
            // commit before each send. There is no retry for an accepted send.
            for _ in 0..2 {
                let mut failure = None;
                let prepared = ctx
                    .events
                    .prepare_event(SessionEvent::Notice { text: text.clone() }, &mut failure);
                if !tasks.try_handoff_notice(&receipt, || {
                    prepared.and_then(|event| event.send(&mut failure)).is_ok()
                }) {
                    break;
                }
            }
        }
    }
}

/// A live projection, separate from both the one-shot session notice and the
/// sender's eventual report. Never append this list to history or bind a stop
/// request to its text. A later transfer or terminal supersedes it.
pub(in crate::session) fn owner_list(ctx: &TurnCtx) -> Option<String> {
    let tasks = &ctx.bridge.tasks;
    let report = tasks.incoming_handoffs(&ctx.executor_session_id);
    let mut text = String::new();
    for receipt in report.handoffs {
        let Some(status) = tasks.handoff_notice_status(&receipt) else {
            continue;
        };
        if text.is_empty() {
            text.push_str("Unresolved tasks received by this session (query with get_task_output). Verify terminal results before reporting completion.");
        }
        let _ = write!(
            text,
            "\n{} · {} · from {:?} · commit {} · handoff notice {status}",
            receipt.task.task_id,
            receipt
                .task
                .command_summary
                .as_deref()
                .unwrap_or("[redacted]"),
            receipt.previous_session_id,
            receipt.commit_id,
        );
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::tests::{build_actor_for_test, close_bg_actor};
    use super::super::{task_cut, FollowUpRoute, SessionCommand, TurnOutcome};
    use super::*;
    use protocol::{ConversationItem, TransferReceipt};
    use tokio::sync::oneshot;
    use tools::{OwnerKey, TaskDirectory, TaskRegistry, TerminationReason::Exited};

    fn key(id: &str) -> OwnerKey {
        OwnerKey {
            session_id: id.to_owned(),
            generation: 1,
        }
    }

    fn registry(id: &str) -> Arc<TaskRegistry> {
        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id(id);
        tasks
    }

    fn register(child: &TaskRegistry) -> String {
        child.register_reserved(
            child
                .reserve_capacity()
                .unwrap()
                .with_origin(tools::TaskOriginRef {
                    origin_session_id: "child".into(),
                    origin_agent_path: "/root/parent/child".into(),
                    started_turn_id: "launch".into(),
                    generation: 1,
                }),
            "python3 -m service --private-option".into(),
            0,
            Default::default(),
            None,
        )
    }

    async fn transfer(
        directory: &Arc<TaskDirectory>,
        from: &TaskRegistry,
        target: &TaskRegistry,
        id: &str,
    ) -> TransferReceipt {
        let sender = key(&from.owner_session_id().unwrap());
        let receiver = key(&target.owner_session_id().unwrap());
        let ticket = directory
            .reserve_transfer(&[id.to_owned()], &sender, &receiver)
            .unwrap();
        ticket.prepare().await.unwrap();
        ticket
            .commit_at(from, from.versioned_records().0, || true)
            .unwrap();
        // No sender answer, Started handling or receiver sampling yet.
        let report = target.incoming_handoffs(&receiver.session_id);
        assert_eq!(report.handoffs.len(), 1);
        let receipt = report.handoffs.into_iter().next().unwrap();
        assert_eq!(receipt.task.task_id, id);
        assert_eq!(receipt.commit_id, ticket.commit_id);
        assert_eq!(receipt.previous_session_id, sender.session_id);
        assert_eq!(receipt.owner_session_id, receiver.session_id);
        assert_eq!(receipt.task.origin_session_id.as_deref(), Some("child"));
        assert_eq!(report.unresolved, [receipt.task.clone()]);
        assert_eq!(target.handoff_notice_status(&receipt), Some("pending"));
        assert!(target
            .incoming_handoffs(&sender.session_id)
            .handoffs
            .is_empty());
        assert!(target.record_snapshot(id).unwrap().needs_model_delivery);
        assert!(from.record_snapshot(id).is_none());
        receipt
    }

    fn bind_parent(
        actor: &mut SessionActor,
    ) -> (Arc<TaskDirectory>, Arc<TaskRegistry>, Arc<TaskRegistry>) {
        let parent = actor.turn_ctx.bridge.tasks.clone();
        let owner = &actor.turn_ctx.executor_session_id;
        parent.set_owner_session_id(owner);
        let (sink, rx) = tools::TaskEventSink::channel();
        parent.set_event_sink(sink);
        actor.task_event_rx = rx;
        let child = registry("child");
        let directory = Arc::new(TaskDirectory::default());
        directory.bind(key("child"), Some(owner.clone()), &child);
        directory.bind(key(owner), None, &parent);
        (directory, child, parent)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_p1_b04_handoff_notice_retry_once_before_sender_report() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, tx, _, probe, mut events) = build_actor_for_test(
            dir.path().join("receiver.jsonl"),
            dir.path().to_owned(),
            vec![],
            "test",
            Default::default(),
            Default::default(),
            Default::default(),
            vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Error {
                    request_id: String::new(),
                    error: sampler::SamplingError::Transport {
                        message: "script finished".into(),
                    },
                },
            ])],
        );
        let (directory, child, parent) = bind_parent(&mut actor);
        let id = register(&child);
        let receipt = transfer(&directory, &child, &parent, &id).await;
        assert_eq!(
            task_cut(&actor.turn_ctx).1.report.unresolved,
            [receipt.task.clone()]
        );
        let revision = parent.versioned_records().0;
        for field in 0..3 {
            let mut wrong = receipt.clone();
            match field {
                0 => wrong.commit_id.push('x'),
                1 => wrong.task.task_id.push('x'),
                _ => wrong.owner_session_id.push('x'),
            }
            assert!(!parent.try_handoff_notice(&wrong, || panic!("wrong receipt")));
        }
        // Simulate an explicitly rejected first send. A duplicate concurrent
        // claim and a second Started must not multiply the remaining budget.
        assert!(parent.try_handoff_notice(&receipt, || {
            assert!(!parent.try_handoff_notice(&receipt, || panic!("duplicate claim")));
            false
        }));
        assert_eq!(
            parent.handoff_notice_status(&receipt),
            Some("retry pending")
        );
        let started = actor.task_event_rx.try_recv().unwrap();
        actor.handle_task_event_sync(started.clone());
        actor.handle_task_event_sync(started);
        actor.drain_task_events();
        assert_eq!(parent.handoff_notice_status(&receipt), Some("delivered"));
        assert!(!parent.try_handoff_notice(&receipt, || panic!("already sent")));
        let mut notices = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                SessionEvent::Notice { text } if text.contains(&receipt.commit_id) => {
                    notices.push(text)
                }
                SessionEvent::BackgroundWakeStarted { .. } => panic!("handoff woke the parent"),
                _ => {}
            }
        }
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains(&id) && notices[0].contains(&receipt.owner_session_id));
        assert_eq!(parent.versioned_records().0, revision);
        assert_eq!(actor.coordinator.lock().unwrap().delivered_count(), 0);
        assert!(parent.record_snapshot(&id).unwrap().delivery.is_none());
        assert!(probe.captured_requests().is_empty());

        let runner = tokio::spawn(actor.run());
        let (respond_to, reply) = oneshot::channel();
        tx.send(SessionCommand::Prompt {
            prompt_id: "verify".into(),
            text: "Check the received task.".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to,
            accepted_to: None,
            client_submission: None,
        })
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), reply)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, TurnOutcome::Error { .. }));
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 1);
        let mut rows = requests[0].items.iter().filter_map(|item| match item {
            ConversationItem::SystemReminder(row) if row.content.contains(&receipt.commit_id) => {
                Some(&row.content)
            }
            _ => None,
        });
        let row = rows.next().unwrap();
        assert!(row.contains(&id) && row.contains("handoff notice delivered"));
        assert!(!row.contains("--private-option") && !row.contains("suspected_stall"));
        assert!(rows.next().is_none());
        child
            .commit_terminal(&id, Exited(7), false, false, None)
            .unwrap();
        let (respond_to, done) = oneshot::channel();
        tx.send(SessionCommand::ConfirmShutdown { respond_to })
            .unwrap();
        done.await.unwrap().unwrap();
        runner.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_p1_b04_handoff_notice_exhausted_stays_unresolved_and_queryable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, _, _, _, events) = build_actor_for_test(
            dir.path().join("receiver.jsonl"),
            dir.path().to_owned(),
            vec![],
            "test",
            Default::default(),
            Default::default(),
            Default::default(),
            vec![],
        );
        let (directory, child, parent) = bind_parent(&mut actor);
        let id = register(&child);
        let receipt = transfer(&directory, &child, &parent, &id).await;
        // Lose the scheduling hint, then reject both sends at the real event sink.
        let _lost = actor.task_event_rx.try_recv().unwrap();
        drop(events);
        actor.drain_task_events();
        actor.drain_task_events();
        assert_eq!(
            parent.handoff_notice_status(&receipt),
            Some("delivery failed")
        );
        assert!(!parent.try_handoff_notice(&receipt, || panic!("third attempt")));
        let list = owner_list(&actor.turn_ctx).unwrap();
        assert!(list.contains(&id) && list.contains(&receipt.commit_id));
        assert!(
            list.contains("handoff notice delivery failed") && list.contains("get_task_output")
        );
        let panel = parent.record_snapshots();
        assert!(panel[0]
            .description
            .as_deref()
            .unwrap()
            .contains("Handoff notice failed"));
        assert!(panel[0].needs_model_delivery && panel[0].delivery.is_none());
        assert_eq!(
            directory.lookup(&id).unwrap().session_id,
            receipt.owner_session_id
        );
        assert!(parent.retainable(&id));
        assert!(child.snapshot(&id).is_none());
        assert_eq!(
            parent.snapshot(&id).unwrap().status,
            tools::TaskStatus::Running
        );
        assert_eq!(
            task_cut(&actor.turn_ctx).1.report.unresolved,
            [receipt.task.clone()]
        );
        child
            .commit_terminal(&id, Exited(7), false, false, None)
            .unwrap();
        actor.drain_task_events();
        assert!(owner_list(&actor.turn_ctx).is_none());
        let result = parent.record_snapshot(&id).unwrap();
        assert_eq!(result.termination, Some(Exited(7)));
        assert!(result.delivery.is_none() && result.description.is_none());
        assert_eq!(actor.coordinator.lock().unwrap().delivered_count(), 0);
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_b04_handoff_notice_withdrawn_before_retry() {
        for race in [
            "next owner",
            "terminal",
            "late receipt",
            "retired",
            "shutdown",
        ] {
            let directory = Arc::new(TaskDirectory::default());
            let child = registry("child");
            let parent = registry("parent");
            let root = registry("root");
            directory.bind(key("child"), Some("parent".into()), &child);
            directory.bind(key("parent"), Some("root".into()), &parent);
            directory.bind(key("root"), None, &root);
            let id = register(&child);
            let receipt = transfer(&directory, &child, &parent, &id).await;
            assert!(parent.try_handoff_notice(&receipt, || false));
            assert_eq!(parent.pending_handoff_notices("parent"), [receipt.clone()]);
            match race {
                "next owner" => {
                    let next = transfer(&directory, &parent, &root, &id).await;
                    assert_ne!(receipt.commit_id, next.commit_id);
                    assert_eq!(directory.lookup(&id), Some(key("root")));
                    assert!(!root.try_handoff_notice(&receipt, || panic!("stale commit")));
                    assert!(!root.try_handoff_notice(&next, || true));
                    assert_eq!(root.handoff_notice_status(&next), Some("delivered"));
                }
                "terminal" => {
                    child
                        .commit_terminal(&id, Exited(7), false, false, None)
                        .unwrap();
                    assert_eq!(
                        parent.record_snapshot(&id).unwrap().termination,
                        Some(Exited(7))
                    );
                }
                "late receipt" => {
                    assert!(!parent.try_handoff_notice(&receipt, || {
                        child
                            .commit_terminal(&id, Exited(7), false, false, None)
                            .unwrap();
                        true
                    }));
                    let record = parent.record_snapshot(&id).unwrap();
                    assert_eq!(record.termination, Some(Exited(7)));
                    assert!(record.delivery.is_none() && record.needs_model_delivery);
                }
                "retired" => {
                    let replacement = registry("parent");
                    directory.bind(
                        OwnerKey {
                            generation: 2,
                            ..key("parent")
                        },
                        Some("root".into()),
                        &replacement,
                    );
                    assert!(replacement.incoming_handoffs("parent").handoffs.is_empty());
                }
                "shutdown" => parent.close_admissions(),
                _ => unreachable!(),
            }
            assert!(
                parent.pending_handoff_notices("parent").is_empty(),
                "{race}"
            );
            assert!(parent.handoff_notice_status(&receipt).is_none(), "{race}");
            assert!(!parent.try_handoff_notice(&receipt, || panic!("stale retry: {race}")));
            if !matches!(race, "terminal" | "late receipt") {
                child
                    .commit_terminal(&id, Exited(0), false, false, None)
                    .unwrap();
            }
        }
    }
}
