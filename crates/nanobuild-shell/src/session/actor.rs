use std::collections::VecDeque;

use nanobuild_agent::Agent;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::compact::{compact_chat, CompactOutcome};
use super::turn::{spawn_turn_supervisor, TurnFinished};
use super::{RunningTurn, SessionCommand, SessionEvent, TurnCtx, TurnOutcome};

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
                            continue;
                        }
                        self.start_turn(prompt_id, text, respond_to);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::Compact { respond_to }) => {
                        if self.running.is_some() || !self.queued.is_empty() {
                            let _ = respond_to.send(Err(
                                "a turn or queued prompt is already pending".into(),
                            ));
                            continue;
                        }
                        let cancel = CancellationToken::new();
                        let result = compact_chat(&self.turn_ctx, &cancel)
                            .await
                            .map(|outcome| matches!(outcome, CompactOutcome::Compacted))
                            .map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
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
