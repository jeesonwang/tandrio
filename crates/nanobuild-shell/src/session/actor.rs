use std::collections::VecDeque;

use nanobuild_agent::Agent;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::compact::{compact_chat, CompactOutcome, SessionOperationGuard};
use super::rewind_cmd::run_rewind;
use super::turn::{spawn_turn_supervisor, TurnFinished};
use super::{
    RewindReport, RunningTurn, SessionCommand, SessionEvent, SessionOperation, TurnCtx, TurnOutcome,
};

struct QueuedPrompt {
    prompt_id: String,
    text: String,
    respond_to: oneshot::Sender<TurnOutcome>,
}

pub(crate) struct SessionActor {
    #[allow(dead_code)]
    // Agent definition and tool configuration owned by this session.
    agent: Agent,
    // Shared context used to execute conversation turns.
    turn_ctx: TurnCtx,
    // The turn currently running, if any.
    running: Option<RunningTurn>,
    // Prompts submitted while a turn is already running.
    queued: VecDeque<QueuedPrompt>,
    // Receives commands sent to the session actor.
    mailbox: mpsc::UnboundedReceiver<SessionCommand>,
    // Sends notifications when a turn supervisor finishes.
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    // Receives turn completion notifications from supervisors.
    finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
}

impl SessionActor {
    pub(crate) fn new(
        agent: Agent,
        turn_ctx: TurnCtx,
        mailbox: mpsc::UnboundedReceiver<SessionCommand>,
        finished_tx: mpsc::UnboundedSender<TurnFinished>,
        finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
    ) -> Self {
        Self {
            agent,
            turn_ctx,
            running: None,
            queued: VecDeque::new(),
            mailbox,
            finished_tx,
            finished_rx,
        }
    }

    fn publish_queue_state(&self) {
        let _ = self.turn_ctx.events.send(SessionEvent::PromptQueueState {
            running_prompt_id: self.running.as_ref().map(|run| run.prompt_id.clone()),
            queued_count: self.queued.len(),
        });
    }

    fn fail_queue(&mut self, outcome: TurnOutcome) {
        for queued in self.queued.drain(..) {
            let _ = queued.respond_to.send(outcome.clone());
        }
    }

    fn start_turn(
        &mut self,
        prompt_id: String,
        text: String,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) {
        let cancel = CancellationToken::new();
        let (supervisor_join, worker_abort) = spawn_turn_supervisor(
            prompt_id.clone(),
            text,
            cancel.clone(),
            self.finished_tx.clone(),
            self.turn_ctx.clone(),
            self.turn_ctx.rewind.clone(),
        );
        self.running = Some(RunningTurn {
            prompt_id,
            prompt_reply: Some(respond_to),
            cancel,
            supervisor_join,
            worker_abort,
            cancel_acks: Vec::new(),
        });
    }

    fn start_next_queued(&mut self) {
        if let Some(next) = self.queued.pop_front() {
            self.start_turn(next.prompt_id, next.text, next.respond_to);
        }
    }

    fn enqueue_prompt(
        &mut self,
        prompt_id: String,
        text: String,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) {
        let preview = first_line_truncated(&text, 80);
        let _ = self.turn_ctx.events.send(SessionEvent::PromptQueued {
            prompt_id: prompt_id.clone(),
            preview,
        });
        self.queued.push_back(QueuedPrompt {
            prompt_id,
            text,
            respond_to,
        });
        self.publish_queue_state();
    }

    fn cancel_running(&mut self, respond_to: oneshot::Sender<()>) {
        let Some(run) = self.running.as_mut() else {
            let _ = respond_to.send(());
            return;
        };
        run.cancel.cancel();
        if let Some(id) = self.turn_ctx.current_request_id.lock().unwrap().clone() {
            self.turn_ctx.sampler.cancel(&id);
        }
        self.turn_ctx.bridge.kill_foreground_bash();
        run.cancel_acks.push(respond_to);
    }

    async fn shutdown_running(&mut self) {
        let Some(mut run) = self.running.take() else {
            return;
        };
        run.cancel.cancel();
        if let Ok(guard) = self.turn_ctx.current_request_id.lock() {
            if let Some(request_id) = guard.as_ref() {
                self.turn_ctx.sampler.cancel(request_id);
            }
        }
        self.turn_ctx.bridge.kill_foreground_bash();
        run.worker_abort.abort();
        run.supervisor_join.abort();
        let _ = run.supervisor_join.await;
        let outcome = TurnOutcome::Error {
            message: "session shut down".into(),
        };
        self.turn_ctx.emit_usage().await;
        let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
            prompt_id: run.prompt_id,
            outcome: outcome.clone(),
        });
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome);
        }
        for ack in run.cancel_acks.drain(..) {
            let _ = ack.send(());
        }
    }

    async fn shutdown_session(&mut self) {
        self.fail_queue(TurnOutcome::Cancelled);
        self.publish_queue_state();
        self.shutdown_running().await;
        self.publish_queue_state();
        self.turn_ctx.bridge.kill_all_background().await;
    }

    async fn run_manual_compact(
        &mut self,
        focus: Option<String>,
        respond_to: oneshot::Sender<Result<bool, String>>,
    ) -> bool {
        let cancel = CancellationToken::new();
        let ctx = self.turn_ctx.clone();
        let work = compact_chat(&ctx, &cancel, focus.as_deref());
        tokio::pin!(work);
        let mut cancel_acks = Vec::new();
        let mut shutting_down = false;
        let mut delete_reply = None;

        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                cmd = self.mailbox.recv(), if !shutting_down => match cmd {
                    None | Some(SessionCommand::Shutdown) => {
                        shutting_down = true;
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                    Some(SessionCommand::Cancel { respond_to }) => {
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                        cancel_acks.push(respond_to);
                    }
                    Some(SessionCommand::Prompt { prompt_id, text, respond_to }) => {
                        self.enqueue_prompt(prompt_id, text, respond_to);
                    }
                    Some(SessionCommand::Compact { focus: _, respond_to }) => {
                        let _ = respond_to.send(Err("compact is already running".into()));
                    }
                    Some(SessionCommand::Rewind { respond_to, .. }) => {
                        let _ = respond_to.send(RewindReport::error("compact is already running"));
                    }
                    Some(SessionCommand::GetItems { respond_to }) => {
                        let result = self.turn_ctx.chat.items().await.map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
                    }
                    Some(SessionCommand::Delete { respond_to }) => {
                        shutting_down = true;
                        delete_reply = Some(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                },
            }
        };

        let command_result = match result {
            Ok(CompactOutcome::Compacted { .. }) => Ok(true),
            Ok(CompactOutcome::NothingToCompact) => Ok(false),
            Ok(CompactOutcome::Cancelled) => Err("compact cancelled".into()),
            Ok(CompactOutcome::Failed { message }) => Err(message),
            Err(error) => Err(error.to_string()),
        };
        let _ = respond_to.send(command_result);
        for ack in cancel_acks {
            let _ = ack.send(());
        }

        if shutting_down {
            self.turn_ctx.bridge.kill_all_background().await;
            if let Some(reply) = delete_reply {
                let result = self
                    .turn_ctx
                    .chat
                    .delete()
                    .await
                    .map_err(|err| err.to_string());
                let _ = reply.send(result);
            }
            return true;
        }
        self.start_next_queued();
        self.publish_queue_state();
        false
    }

    pub(crate) async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.mailbox.recv() => match cmd {
                    None => {
                        self.shutdown_session().await;
                        break;
                    }
                    Some(SessionCommand::Prompt {
                        prompt_id,
                        text,
                        respond_to,
                    }) => {
                        if self.running.is_some() {
                            self.enqueue_prompt(prompt_id, text, respond_to);
                            continue;
                        }
                        self.start_turn(prompt_id, text, respond_to);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::Compact { focus, respond_to }) => {
                        if self.running.is_some() || !self.queued.is_empty() {
                            let _ = respond_to.send(Err(
                                "a turn or queued prompt is already pending".into(),
                            ));
                            continue;
                        }
                        if self.run_manual_compact(focus, respond_to).await {
                            break;
                        }
                    }
                    Some(SessionCommand::Rewind { target, respond_to }) => {
                        if self.running.is_some() || !self.queued.is_empty() {
                            let _ = respond_to.send(RewindReport::error(
                                "a turn or queued prompt is already pending",
                            ));
                            continue;
                        }
                        let guard = SessionOperationGuard::start(
                            self.turn_ctx.events.clone(),
                            SessionOperation::Rewinding,
                        );
                        let report = run_rewind(&self.turn_ctx, target).await;
                        if report.message == "rewound" {
                            self.turn_ctx.emit_usage().await;
                        }
                        drop(guard);
                        let _ = respond_to.send(report);
                    }
                    Some(SessionCommand::GetItems { respond_to }) => {
                        let result = self.turn_ctx.chat.items().await.map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
                    }
                    Some(SessionCommand::Delete { respond_to }) => {
                        self.shutdown_session().await;
                        let result = self
                            .turn_ctx
                            .chat
                            .delete()
                            .await
                            .map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
                        break;
                    }
                    Some(SessionCommand::Cancel { respond_to }) => {
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        self.cancel_running(respond_to);
                    }
                    Some(SessionCommand::Shutdown) => {
                        self.shutdown_session().await;
                        break;
                    }
                },
                fin = self.finished_rx.recv() => {
                    let Some(TurnFinished { prompt_id, outcome }) = fin else {
                        self.shutdown_session().await;
                        break;
                    };
                    if let Some(mut run) = self.running.take() {
                        if run.prompt_id != prompt_id {
                            self.running = Some(run);
                            continue;
                        }
                        self.turn_ctx.emit_usage().await;
                        let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
                            prompt_id,
                            outcome: outcome.clone(),
                        });
                        if let Some(reply) = run.prompt_reply.take() {
                            let _ = reply.send(outcome);
                        }
                        for ack in run.cancel_acks.drain(..) {
                            let _ = ack.send(());
                        }
                        self.start_next_queued();
                        self.publish_queue_state();
                    }
                }
            }
        }
    }
}

fn first_line_truncated(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.chars().take(max_chars).collect()
}
