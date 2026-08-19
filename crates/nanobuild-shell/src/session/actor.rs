use nanobuild_agent::Agent;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::compact::compact_chat;
use super::turn::{spawn_turn_supervisor, TurnFinished};
use super::{RunningTurn, SessionCommand, SessionEvent, TurnCtx, TurnOutcome};

pub(crate) struct SessionActor {
    #[allow(dead_code)]
    // Agent definition and tool configuration owned by this session.
    agent: Agent,
    // Shared context used to execute conversation turns.
    turn_ctx: TurnCtx,
    // The turn currently running, if any.
    running: Option<RunningTurn>,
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
            mailbox,
            finished_tx,
            finished_rx,
        }
    }

    pub(crate) async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.mailbox.recv() => match cmd {
                    None => {
                        shutdown_session(&mut self.running, &self.turn_ctx).await;
                        break;
                    }
                    Some(SessionCommand::Prompt {
                        prompt_id,
                        text,
                        respond_to,
                    }) => {
                        if self.running.is_some() {
                            let _ = respond_to.send(TurnOutcome::Error {
                                message: "a turn is already running".into(),
                            });
                            continue;
                        }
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
                    Some(SessionCommand::Compact { respond_to }) => {
                        if self.running.is_some() {
                            let _ = respond_to.send(Err(
                                "a turn or queued prompt is already pending".into(),
                            ));
                            continue;
                        }
                        let cancel = CancellationToken::new();
                        let result = compact_chat(&self.turn_ctx, &cancel)
                            .await
                            .map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
                    }
                    Some(SessionCommand::Cancel { respond_to }) => {
                        if let Some(run) = &mut self.running {
                            run.cancel.cancel();
                            if let Some(id) = self
                                .turn_ctx
                                .current_request_id
                                .lock()
                                .unwrap()
                                .clone()
                            {
                                self.turn_ctx.sampler.cancel(&id);
                            }
                            self.turn_ctx.bridge.kill_foreground_bash();
                            run.cancel_acks.push(respond_to);
                        } else {
                            let _ = respond_to.send(());
                        }
                    }
                    Some(SessionCommand::Shutdown) => {
                        shutdown_session(&mut self.running, &self.turn_ctx).await;
                        break;
                    }
                },
                fin = self.finished_rx.recv() => {
                    let Some(TurnFinished { prompt_id, outcome }) = fin else {
                        shutdown_session(&mut self.running, &self.turn_ctx).await;
                        break;
                    };
                    if let Some(mut run) = self.running.take() {
                        if run.prompt_id != prompt_id {
                            self.running = Some(run);
                            continue;
                        }
                        let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
                            outcome: outcome.clone(),
                        });
                        if let Some(reply) = run.prompt_reply.take() {
                            let _ = reply.send(outcome);
                        }
                        for ack in run.cancel_acks.drain(..) {
                            let _ = ack.send(());
                        }
                    }
                }
            }
        }
    }
}

async fn shutdown_session(running: &mut Option<RunningTurn>, turn_ctx: &TurnCtx) {
    shutdown_running(running, turn_ctx).await;
    turn_ctx.bridge.kill_all_background().await;
}

async fn shutdown_running(running: &mut Option<RunningTurn>, turn_ctx: &TurnCtx) {
    let Some(mut run) = running.take() else {
        return;
    };
    run.cancel.cancel();
    if let Ok(guard) = turn_ctx.current_request_id.lock() {
        if let Some(request_id) = guard.as_ref() {
            turn_ctx.sampler.cancel(request_id);
        }
    }
    turn_ctx.bridge.kill_foreground_bash();
    run.worker_abort.abort();
    run.supervisor_join.abort();
    let _ = run.supervisor_join.await;
    let outcome = TurnOutcome::Error {
        message: "session shut down".into(),
    };
    let _ = turn_ctx.events.send(SessionEvent::TurnEnded {
        outcome: outcome.clone(),
    });
    if let Some(reply) = run.prompt_reply.take() {
        let _ = reply.send(outcome);
    }
    for ack in run.cancel_acks.drain(..) {
        let _ = ack.send(());
    }
}
