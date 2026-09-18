use std::collections::VecDeque;
use std::sync::Arc;

use agent::Agent;
use protocol::InvocationOutcome;
use skills::SkillCatalog;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::compact::{compact_chat, CompactFailKind, CompactOutcome, SessionOperationGuard};
use super::rewind_cmd::run_rewind;
use super::turn::{spawn_turn_supervisor, TurnFinished};
use super::{
    ExtensionOperationKind, ExtensionServerStatus, QueuedKind, QueuedPromptView, RewindReport,
    RunningTurn, SessionCommand, SessionEvent, SessionOperation, TurnCtx, TurnOutcome, TurnRequest,
};

const EXTENSION_BUSY: &str = "busy";

struct QueuedPrompt {
    prompt_id: String,
    request: TurnRequest,
    respond_to: oneshot::Sender<TurnOutcome>,
}

struct InFlightExtension {
    operation_id: String,
    epoch: u64,
    generation: u64,
    kind: ExtensionOperationKind,
    cancel: CancellationToken,
    join: JoinHandle<()>,
    respond_to: Option<oneshot::Sender<Result<(), String>>>,
}

struct InFlightSkillsReload {
    operation_id: String,
    epoch: u64,
    cancel: CancellationToken,
    #[allow(dead_code)]
    join: JoinHandle<()>,
    respond_to: oneshot::Sender<Result<(), String>>,
    pending_result: Option<Result<Arc<SkillCatalog>, String>>,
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
    // Sends commands back to this actor (extension completion).
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    // Sends notifications when a turn supervisor finishes.
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    // Receives turn completion notifications from supervisors.
    finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
    epoch: u64,
    extension_op: Option<InFlightExtension>,
    skills_reload: Option<InFlightSkillsReload>,
}

impl SessionActor {
    pub(crate) fn new(
        agent: Agent,
        turn_ctx: TurnCtx,
        mailbox: mpsc::UnboundedReceiver<SessionCommand>,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        finished_tx: mpsc::UnboundedSender<TurnFinished>,
        finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
    ) -> Self {
        let mut actor = Self {
            agent,
            turn_ctx,
            running: None,
            queued: VecDeque::new(),
            mailbox,
            cmd_tx,
            finished_tx,
            finished_rx,
            epoch: 1,
            extension_op: None,
            skills_reload: None,
        };
        actor.prime_initialize();
        actor
    }

    fn publish_queue_state(&self) {
        let _ = self.turn_ctx.events.send(SessionEvent::PromptQueueState {
            running_prompt_id: self.running.as_ref().map(|run| run.prompt_id.clone()),
            queued: self.queued.iter().map(queued_prompt_view).collect(),
        });
    }

    fn complete_queued(&mut self, queued: QueuedPrompt, outcome: TurnOutcome) {
        if let TurnRequest::Skill { .. } = &queued.request {
            let invocation = match &outcome {
                TurnOutcome::Cancelled => InvocationOutcome::Cancelled,
                _ => InvocationOutcome::Failed,
            };
            let _ = self
                .turn_ctx
                .events
                .send(SessionEvent::SkillInvocationUpdated {
                    prompt_id: queued.prompt_id.clone(),
                    phase: None,
                    outcome: Some(invocation),
                    display: None,
                    error: Some(match &outcome {
                        TurnOutcome::Cancelled => "cancelled".into(),
                        TurnOutcome::Error { message } => message.clone(),
                        _ => "failed".into(),
                    }),
                });
        }
        let _ = queued.respond_to.send(outcome);
    }

    fn fail_queue(&mut self, outcome: TurnOutcome) {
        let drained: Vec<_> = self.queued.drain(..).collect();
        for queued in drained {
            self.complete_queued(queued, outcome.clone());
        }
    }

    fn start_turn(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) {
        let cancel = CancellationToken::new();
        let (start_tx, start_rx) = oneshot::channel();
        let (supervisor_join, worker_abort) = spawn_turn_supervisor(
            prompt_id.clone(),
            request,
            cancel.clone(),
            self.finished_tx.clone(),
            self.turn_ctx.clone(),
            self.turn_ctx.rewind.clone(),
            start_rx,
        );
        self.running = Some(RunningTurn {
            prompt_id,
            prompt_reply: Some(respond_to),
            cancel,
            supervisor_join,
            worker_abort,
            cancel_acks: Vec::new(),
        });
        let _ = start_tx.send(());
    }

    fn start_next_queued(&mut self) {
        if let Some(next) = self.queued.pop_front() {
            self.start_turn(next.prompt_id, next.request, next.respond_to);
        }
    }

    fn enqueue_prompt(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) {
        let preview = match &request {
            TurnRequest::Prompt { text } => first_line_truncated(text, 80),
            TurnRequest::Skill { original_input, .. } => first_line_truncated(original_input, 80),
        };
        let _ = self.turn_ctx.events.send(SessionEvent::PromptQueued {
            prompt_id: prompt_id.clone(),
            preview,
        });
        self.queued.push_back(QueuedPrompt {
            prompt_id,
            request,
            respond_to,
        });
        self.publish_queue_state();
    }

    fn take_queued(&mut self, prompt_id: &str) -> Option<QueuedPrompt> {
        let idx = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)?;
        self.queued.remove(idx)
    }

    fn queue_remove(&mut self, prompt_id: String) {
        if let Some(queued) = self.take_queued(&prompt_id) {
            self.complete_queued(queued, TurnOutcome::Cancelled);
            self.publish_queue_state();
        }
    }

    fn queue_take(&mut self, prompt_id: String, respond_to: oneshot::Sender<Option<String>>) {
        if let Some(queued) = self.take_queued(&prompt_id) {
            let text = queued_text(&queued);
            self.complete_queued(queued, TurnOutcome::Cancelled);
            self.publish_queue_state();
            let _ = respond_to.send(Some(text));
        } else {
            let _ = respond_to.send(None);
        }
    }

    fn queue_reorder(&mut self, prompt_id: String, delta: i32) {
        let Some(idx) = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)
        else {
            return;
        };
        let step = delta.clamp(-1, 1);
        if step == 0 {
            return;
        }
        let target = idx as i32 + step;
        if target < 0 || target >= self.queued.len() as i32 {
            return;
        }
        self.queued.swap(idx, target as usize);
        self.publish_queue_state();
    }

    fn move_queued_to_front(&mut self, prompt_id: &str) -> bool {
        let Some(idx) = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)
        else {
            return false;
        };
        if idx != 0 {
            if let Some(item) = self.queued.remove(idx) {
                self.queued.push_front(item);
            }
        }
        true
    }

    fn queue_send_now(&mut self, prompt_id: String, start_if_idle: bool) {
        if !self.move_queued_to_front(&prompt_id) {
            return;
        }
        self.publish_queue_state();
        if self.running.is_some() {
            let (tx, _rx) = oneshot::channel();
            self.cancel_running(tx);
        } else if start_if_idle {
            self.start_next_queued();
            self.publish_queue_state();
        }
    }

    fn cancel_running(&mut self, respond_to: oneshot::Sender<()>) {
        if let Some(run) = self.running.as_mut() {
            run.cancel.cancel();
            if let Some(id) = self.turn_ctx.current_request_id.lock().unwrap().clone() {
                self.turn_ctx.sampler.cancel(&id);
            }
            self.turn_ctx.bridge.kill_foreground_bash();
            run.cancel_acks.push(respond_to);
        } else {
            self.cancel_extension_op();
            self.cancel_skills_reload();
            let _ = respond_to.send(());
            return;
        }
        self.cancel_skills_reload();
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
        self.cancel_skills_reload();
        if let Some(op) = self.skills_reload.take() {
            let _ = op.respond_to.send(Err("cancelled".into()));
        }
        self.shutdown_extension_op().await;
        self.shutdown_running().await;
        self.publish_queue_state();
        self.turn_ctx.bridge.kill_all_background().await;
    }

    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.turn_ctx.extensions.set_epoch(self.epoch);
    }

    fn prime_initialize(&mut self) {
        if !self.turn_ctx.extensions.has_enabled_mcp_servers() {
            return;
        }
        self.start_extension_op(ExtensionOperationKind::Initialize, None, None, None);
    }

    fn publish_mcp_status(&self, operation_id: &str, generation: u64) {
        let _ = self.turn_ctx.events.send(SessionEvent::McpServersUpdated {
            epoch: self.epoch,
            operation_id: operation_id.to_string(),
            generation,
            servers: self.turn_ctx.extensions.mcp_status(),
        });
    }

    fn start_extension_op(
        &mut self,
        kind: ExtensionOperationKind,
        operation_id: Option<String>,
        respond_to: Option<oneshot::Sender<Result<(), String>>>,
        server: Option<String>,
    ) {
        let operation_id = operation_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let epoch = self.epoch;
        let generation = self.turn_ctx.extensions.generation();
        let cancel = CancellationToken::new();
        let connecting = matches!(
            kind,
            ExtensionOperationKind::Initialize | ExtensionOperationKind::Reconnect
        );
        self.turn_ctx.extensions.begin_operation(
            &operation_id,
            kind,
            connecting,
            server.as_deref(),
        );
        let _ = self
            .turn_ctx
            .events
            .send(SessionEvent::ExtensionOperationUpdated {
                operation_id: operation_id.clone(),
                epoch,
                generation,
                kind,
                in_flight: true,
                error: None,
            });
        self.publish_mcp_status(&operation_id, generation);
        let ops = self.turn_ctx.extensions.clone();
        let cmd_tx = self.cmd_tx.clone();
        let worker_cancel = cancel.clone();
        let worker_id = operation_id.clone();
        let worker_server = server;
        let join = tokio::spawn(async move {
            let result = match kind {
                ExtensionOperationKind::Initialize => ops.run_initialize(&worker_cancel).await,
                ExtensionOperationKind::Reconnect | ExtensionOperationKind::Reload => {
                    ops.run_reconnect_or_reload(kind, &worker_cancel, worker_server.as_deref())
                        .await
                }
            };
            let status = ops.status_from_runtime().unwrap_or(match (kind, &result) {
                (_, Ok(())) => ExtensionServerStatus::Ready,
                (ExtensionOperationKind::Initialize, Err(_)) => ExtensionServerStatus::Stopped,
                (_, Err(_)) => ExtensionServerStatus::Stopped,
            });
            let next_generation = ops.generation();
            let next_generation = if result.is_ok() && next_generation == generation {
                generation.saturating_add(1)
            } else {
                next_generation
            };
            let _ = cmd_tx.send(SessionCommand::ExtensionCompleted {
                operation_id: worker_id,
                epoch,
                generation,
                kind,
                result,
                status,
                next_generation,
            });
        });
        self.extension_op = Some(InFlightExtension {
            operation_id,
            epoch,
            generation,
            kind,
            cancel,
            join,
            respond_to,
        });
    }

    fn cancel_extension_op(&mut self) {
        let Some(op) = self.extension_op.as_ref() else {
            return;
        };
        op.cancel.cancel();
    }

    async fn shutdown_extension_op(&mut self) {
        self.bump_epoch();
        let Some(op) = self.extension_op.take() else {
            self.turn_ctx.extensions.shutdown_runtime().await;
            return;
        };
        op.cancel.cancel();
        self.turn_ctx.extensions.shutdown_runtime().await;
        op.join.abort();
        let _ = op.join.await;
        if let Some(tx) = op.respond_to {
            let _ = tx.send(Err("cancelled".into()));
        }
        let _ = self
            .turn_ctx
            .events
            .send(SessionEvent::ExtensionOperationUpdated {
                operation_id: op.operation_id,
                epoch: op.epoch,
                generation: op.generation,
                kind: op.kind,
                in_flight: false,
                error: Some("cancelled".into()),
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_extension_completed(
        &mut self,
        operation_id: String,
        epoch: u64,
        generation: u64,
        kind: ExtensionOperationKind,
        result: Result<(), String>,
        status: ExtensionServerStatus,
        next_generation: u64,
    ) {
        let matches = self.extension_op.as_ref().is_some_and(|op| {
            op.operation_id == operation_id
                && op.epoch == epoch
                && op.kind == kind
                && op.generation == generation
        });
        if !matches {
            return;
        }
        let op = self.extension_op.take().expect("matched in-flight op");
        self.turn_ctx
            .extensions
            .apply_mcp_tools(&self.turn_ctx.bridge);
        self.turn_ctx
            .extensions
            .commit_completion(status, next_generation);
        let result = result.map_err(|error| mcp::redact_status_error(&error));
        let error = result.as_ref().err().cloned();
        if let Some(tx) = op.respond_to {
            let _ = tx.send(result);
        }
        let _ = self
            .turn_ctx
            .events
            .send(SessionEvent::ExtensionOperationUpdated {
                operation_id: operation_id.clone(),
                epoch,
                generation: next_generation,
                kind,
                in_flight: false,
                error,
            });
        self.publish_mcp_status(&operation_id, next_generation);
    }

    fn apply_set_model(
        &mut self,
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if self.running.is_some() || !self.queued.is_empty() || self.skills_reload.is_some() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        self.turn_ctx.provider_scope.model = model.clone();
        self.turn_ctx
            .sampler
            .update_model(model, context_window, max_completion_tokens);
        self.turn_ctx.compact.clear_sticky();
        let _ = respond_to.send(Ok(()));
    }

    fn submit_idle_extension_op(
        &mut self,
        kind: ExtensionOperationKind,
        operation_id: String,
        respond_to: oneshot::Sender<Result<(), String>>,
        server: Option<String>,
    ) {
        if self.running.is_some() || self.extension_op.is_some() || self.skills_reload.is_some() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        if !self.turn_ctx.extensions.has_enabled_mcp_servers() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        self.start_extension_op(kind, Some(operation_id), Some(respond_to), server);
    }

    fn run_skills_reload(&mut self, respond_to: oneshot::Sender<Result<(), String>>) {
        if self.running.is_some() || self.extension_op.is_some() || self.skills_reload.is_some() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        let operation_id = uuid::Uuid::now_v7().to_string();
        let epoch = self.epoch;
        let cancel = CancellationToken::new();
        let ops = self.turn_ctx.extensions.clone();
        let cmd_tx = self.cmd_tx.clone();
        let worker_id = operation_id.clone();
        let join = tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || ops.reload_skills())
                .await
                .unwrap_or_else(|err| Err(format!("skills reload failed: {err}")));
            let _ = cmd_tx.send(SessionCommand::SkillsReloadCompleted {
                operation_id: worker_id,
                epoch,
                result,
            });
        });
        self.skills_reload = Some(InFlightSkillsReload {
            operation_id,
            epoch,
            cancel,
            join,
            respond_to,
            pending_result: None,
        });
    }

    fn cancel_skills_reload(&mut self) {
        let Some(op) = self.skills_reload.as_mut() else {
            return;
        };
        op.cancel.cancel();
        if op.pending_result.is_some() {
            let op = self.skills_reload.take().expect("pending skills reload");
            let _ = op.respond_to.send(Err("cancelled".into()));
        }
    }

    fn apply_skills_reload_completed(
        &mut self,
        operation_id: String,
        epoch: u64,
        result: Result<Arc<SkillCatalog>, String>,
    ) {
        let matches = self
            .skills_reload
            .as_ref()
            .is_some_and(|op| op.operation_id == operation_id);
        if !matches {
            return;
        }
        if self.skills_reload.as_ref().is_some_and(|op| {
            op.epoch != epoch || op.epoch != self.epoch || op.cancel.is_cancelled()
        }) {
            let op = self.skills_reload.take().expect("matched skills reload");
            let _ = op.respond_to.send(Err("cancelled".into()));
            return;
        }
        if self.running.is_some() {
            if let Some(op) = self.skills_reload.as_mut() {
                op.pending_result = Some(result);
            }
            return;
        }
        let op = self.skills_reload.take().expect("matched skills reload");
        self.finish_skills_reload(op, result);
    }

    fn flush_pending_skills_reload(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(result) = self
            .skills_reload
            .as_mut()
            .and_then(|op| op.pending_result.take())
        else {
            return;
        };
        let op = self.skills_reload.take().expect("pending skills reload");
        self.finish_skills_reload(op, result);
    }

    fn finish_skills_reload(
        &mut self,
        op: InFlightSkillsReload,
        result: Result<Arc<SkillCatalog>, String>,
    ) {
        if op.epoch != self.epoch || op.cancel.is_cancelled() {
            let _ = op.respond_to.send(Err("cancelled".into()));
            return;
        }
        match result {
            Ok(catalog) => {
                self.turn_ctx.extensions.replace_skills(catalog);
                self.turn_ctx
                    .extensions
                    .publish_skills(&self.turn_ctx.bridge);
                let _ = op.respond_to.send(Ok(()));
            }
            Err(error) => {
                let _ = op.respond_to.send(Err(error));
            }
        }
    }

    async fn run_manual_compact(
        &mut self,
        focus: Option<String>,
        respond_to: oneshot::Sender<Result<bool, String>>,
    ) -> bool {
        let cancel = CancellationToken::new();
        let ctx = self.turn_ctx.clone();
        let snapshot = ctx.extensions.turn_snapshot(&ctx.bridge);
        let work = compact_chat(
            &ctx,
            &cancel,
            focus.as_deref(),
            &snapshot.tools,
            &snapshot.extension_context,
        );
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
                    Some(SessionCommand::Cancel { drop_queue, respond_to }) => {
                        if drop_queue {
                            self.fail_queue(TurnOutcome::Cancelled);
                            self.publish_queue_state();
                        }
                        self.cancel_extension_op();
                        cancel.cancel();
                        cancel_acks.push(respond_to);
                    }
                    Some(SessionCommand::QueueRemove { prompt_id }) => {
                        self.queue_remove(prompt_id);
                    }
                    Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                        self.queue_reorder(prompt_id, delta);
                    }
                    Some(SessionCommand::QueueTake { prompt_id, respond_to }) => {
                        self.queue_take(prompt_id, respond_to);
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, false);
                    }
                    Some(SessionCommand::Prompt { prompt_id, text, respond_to }) => {
                        self.enqueue_prompt(prompt_id, TurnRequest::Prompt { text }, respond_to);
                    }
                    Some(SessionCommand::SkillPrompt {
                        prompt_id,
                        name,
                        args,
                        original_input,
                        respond_to,
                    }) => {
                        self.enqueue_prompt(
                            prompt_id,
                            TurnRequest::Skill {
                                name,
                                args,
                                original_input,
                            },
                            respond_to,
                        );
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
                    Some(SessionCommand::Reconnect { respond_to, .. })
                    | Some(SessionCommand::Reload { respond_to, .. })
                    | Some(SessionCommand::SkillsReload { respond_to, .. })
                    | Some(SessionCommand::SetSkillEnabled { respond_to, .. })
                    | Some(SessionCommand::SetModel { respond_to, .. }) => {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                    }
                    Some(SessionCommand::SkillsReloadCompleted { .. }) => {}
                    Some(SessionCommand::ExtensionCompleted {
                        operation_id,
                        epoch,
                        generation,
                        kind,
                        result,
                        status,
                        next_generation,
                    }) => {
                        self.apply_extension_completed(
                            operation_id,
                            epoch,
                            generation,
                            kind,
                            result,
                            status,
                            next_generation,
                        );
                    }
                },
            }
        };

        match &result {
            Ok(CompactOutcome::Compacted { request_tokens, .. }) => {
                self.turn_ctx.compact.clear_sticky();
                if *request_tokens > self.turn_ctx.sampler.context_window() {
                    self.turn_ctx.compact.suppress_sticky();
                }
            }
            Ok(CompactOutcome::Failed {
                kind: CompactFailKind::Size,
                ..
            }) => {
                self.turn_ctx.compact.suppress_sticky();
            }
            _ => {}
        }
        let command_result = match result {
            Ok(CompactOutcome::Compacted { .. }) => Ok(true),
            Ok(CompactOutcome::NothingToCompact) => Ok(false),
            Ok(CompactOutcome::Cancelled) => Err("compact cancelled".into()),
            Ok(CompactOutcome::Failed { message, .. }) => Err(message),
            Err(error) => Err(error.to_string()),
        };
        let _ = respond_to.send(command_result);
        for ack in cancel_acks {
            let _ = ack.send(());
        }

        if shutting_down {
            self.shutdown_extension_op().await;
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
        // Resume restores the ledger from sidecar; header/status only paint after Usage.
        self.turn_ctx.emit_usage().await;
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
                        let request = TurnRequest::Prompt { text };
                        if self.running.is_some() {
                            self.enqueue_prompt(prompt_id, request, respond_to);
                            continue;
                        }
                        self.start_turn(prompt_id, request, respond_to);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::SkillPrompt {
                        prompt_id,
                        name,
                        args,
                        original_input,
                        respond_to,
                    }) => {
                        let request = TurnRequest::Skill {
                            name,
                            args,
                            original_input,
                        };
                        if self.running.is_some() {
                            self.enqueue_prompt(prompt_id, request, respond_to);
                            continue;
                        }
                        self.start_turn(prompt_id, request, respond_to);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::Compact { focus, respond_to }) => {
                        if self.extension_op.is_some() || self.skills_reload.is_some() {
                            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                            continue;
                        }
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
                        if self.extension_op.is_some() || self.skills_reload.is_some() {
                            let _ = respond_to.send(RewindReport::error(EXTENSION_BUSY));
                            continue;
                        }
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
                            self.turn_ctx.compact.clear_sticky();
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
                    Some(SessionCommand::Cancel { drop_queue, respond_to }) => {
                        if drop_queue {
                            self.fail_queue(TurnOutcome::Cancelled);
                            self.publish_queue_state();
                        }
                        self.cancel_running(respond_to);
                    }
                    Some(SessionCommand::QueueRemove { prompt_id }) => {
                        self.queue_remove(prompt_id);
                    }
                    Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                        self.queue_reorder(prompt_id, delta);
                    }
                    Some(SessionCommand::QueueTake { prompt_id, respond_to }) => {
                        self.queue_take(prompt_id, respond_to);
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, true);
                    }
                    Some(SessionCommand::Reconnect {
                        operation_id,
                        server,
                        respond_to,
                    }) => {
                        self.submit_idle_extension_op(
                            ExtensionOperationKind::Reconnect,
                            operation_id,
                            respond_to,
                            server,
                        );
                    }
                    Some(SessionCommand::Reload {
                        operation_id,
                        respond_to,
                    }) => {
                        self.submit_idle_extension_op(
                            ExtensionOperationKind::Reload,
                            operation_id,
                            respond_to,
                            None,
                        );
                    }
                    Some(SessionCommand::SkillsReload {
                        respond_to,
                        ..
                    }) => {
                        self.run_skills_reload(respond_to);
                    }
                    Some(SessionCommand::SetSkillEnabled {
                        name,
                        enabled,
                        respond_to,
                    }) => {
                        if self.running.is_some() || self.skills_reload.is_some() {
                            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                            continue;
                        }
                        self.turn_ctx.extensions.set_skill_enabled(&name, enabled);
                        self.turn_ctx
                            .extensions
                            .publish_skills(&self.turn_ctx.bridge);
                        let _ = respond_to.send(Ok(()));
                    }
                    Some(SessionCommand::SetModel {
                        model,
                        context_window,
                        max_completion_tokens,
                        respond_to,
                    }) => {
                        self.apply_set_model(
                            model,
                            context_window,
                            max_completion_tokens,
                            respond_to,
                        );
                    }
                    Some(SessionCommand::SkillsReloadCompleted {
                        operation_id,
                        epoch,
                        result,
                    }) => {
                        self.apply_skills_reload_completed(operation_id, epoch, result);
                    }
                    Some(SessionCommand::ExtensionCompleted {
                        operation_id,
                        epoch,
                        generation,
                        kind,
                        result,
                        status,
                        next_generation,
                    }) => {
                        self.apply_extension_completed(
                            operation_id,
                            epoch,
                            generation,
                            kind,
                            result,
                            status,
                            next_generation,
                        );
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
                        self.flush_pending_skills_reload();
                        self.start_next_queued();
                        self.publish_queue_state();
                    }
                }
            }
        }
    }
}

fn queued_text(prompt: &QueuedPrompt) -> String {
    match &prompt.request {
        TurnRequest::Prompt { text } => text.clone(),
        TurnRequest::Skill { original_input, .. } => original_input.clone(),
    }
}

fn queued_prompt_view(prompt: &QueuedPrompt) -> QueuedPromptView {
    let text = queued_text(prompt);
    let kind = match &prompt.request {
        TurnRequest::Prompt { .. } => QueuedKind::Prompt,
        TurnRequest::Skill { .. } => QueuedKind::Skill,
    };
    QueuedPromptView {
        prompt_id: prompt.prompt_id.clone(),
        preview: first_line_truncated(&text, 80),
        text,
        kind,
    }
}

fn first_line_truncated(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_queue_state_after_enqueue_includes_text_and_fifo_order() {
        let (b_tx, _) = oneshot::channel();
        let (c_tx, _) = oneshot::channel();
        let long = format!("{}\nignored", "x".repeat(90));
        let queued = VecDeque::from([
            QueuedPrompt {
                prompt_id: "B".into(),
                request: TurnRequest::Prompt { text: long.clone() },
                respond_to: b_tx,
            },
            QueuedPrompt {
                prompt_id: "C".into(),
                request: TurnRequest::Skill {
                    name: "review".into(),
                    args: "src".into(),
                    original_input: "/skill review src".into(),
                },
                respond_to: c_tx,
            },
        ]);
        let views: Vec<_> = queued.iter().map(queued_prompt_view).collect();
        assert_eq!(
            views,
            vec![
                QueuedPromptView {
                    prompt_id: "B".into(),
                    preview: "x".repeat(80),
                    text: long,
                    kind: QueuedKind::Prompt,
                },
                QueuedPromptView {
                    prompt_id: "C".into(),
                    preview: "/skill review src".into(),
                    text: "/skill review src".into(),
                    kind: QueuedKind::Skill,
                },
            ]
        );
    }
}
