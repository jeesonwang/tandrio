#[cfg(any(test, feature = "test-support"))]
use std::sync::Arc;

use protocol::{ConversationItem, UserItem};
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::Notify;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::commands::{SessionCommand, SteerResolveReason, TurnKey};
use super::mentions::{attach_for_turn, emit_attach_skip_notices, AttachResult, MentionInput};
use super::turn::persistence_outcome;
use super::{TurnCtx, TurnOutcome};

pub const INTERJECTION_NOTE: &str = "The user sent a message while you were working:";
pub const SUBAGENT_FOLLOWUP_NOTE: &str =
    "The parent agent sent a follow-up while you were working:";
pub const UNFINISHED_TASKS_REMINDER: &str =
    "Continue unfinished work only if it is still requested. Follow the latest change of scope or cancellation.";

pub fn interjection_reminder() -> String {
    steer_reminder(INTERJECTION_NOTE)
}

pub fn steer_reminder(note: &str) -> String {
    format!("{note}\n\n{UNFINISHED_TASKS_REMINDER}")
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Default)]
pub struct InjectTestPause {
    pub after_lease: Option<Arc<Notify>>,
    pub after_persist: Option<Arc<Notify>>,
    pub after_empty_lease: Option<Arc<Notify>>,
    pub after_usage: Option<Arc<Notify>>,
    pub after_config_commit: Option<Arc<Notify>>,
    pub resume: Arc<Notify>,
}

#[derive(Clone, Copy)]
pub(crate) enum InjectPausePoint {
    EmptyLease,
    Lease,
    Persist,
    Usage,
    #[cfg(any(test, feature = "test-support"))]
    ConfigCommit,
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn has_inject_pause(
    slot: &std::sync::Mutex<Option<InjectTestPause>>,
    point: InjectPausePoint,
) -> bool {
    let guard = slot.lock().expect("inject pause");
    guard.as_ref().is_some_and(|pause| match point {
        InjectPausePoint::EmptyLease => pause.after_empty_lease.is_some(),
        InjectPausePoint::Lease => pause.after_lease.is_some(),
        InjectPausePoint::Persist => pause.after_persist.is_some(),
        InjectPausePoint::Usage => pause.after_usage.is_some(),
        InjectPausePoint::ConfigCommit => pause.after_config_commit.is_some(),
    })
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn await_inject_pause_slot(
    slot: &std::sync::Mutex<Option<InjectTestPause>>,
    point: InjectPausePoint,
) {
    let (started, resume) = {
        let guard = slot.lock().expect("inject pause");
        match guard.as_ref() {
            Some(pause) => {
                let target = match point {
                    InjectPausePoint::EmptyLease => &pause.after_empty_lease,
                    InjectPausePoint::Lease => &pause.after_lease,
                    InjectPausePoint::Persist => &pause.after_persist,
                    InjectPausePoint::Usage => &pause.after_usage,
                    InjectPausePoint::ConfigCommit => &pause.after_config_commit,
                };
                (target.clone(), Some(pause.resume.clone()))
            }
            None => (None, None),
        }
    };
    let Some(started) = started else {
        return;
    };
    match resume {
        Some(resume) => {
            let resumed = resume.notified();
            tokio::pin!(resumed);
            resumed.as_mut().enable();
            started.notify_one();
            resumed.await;
        }
        None => {
            started.notify_one();
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn await_inject_pause(ctx: &TurnCtx, point: InjectPausePoint) {
    await_inject_pause_slot(&ctx.test_hooks.inject_pause, point).await;
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) async fn await_inject_pause(_ctx: &TurnCtx, _point: InjectPausePoint) {}

struct SteerLeaseGuard {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    lease_id: u64,
    persisted_prompt_ids: Vec<String>,
    resolved: bool,
}

impl SteerLeaseGuard {
    fn new(cmd_tx: mpsc::UnboundedSender<SessionCommand>, lease_id: u64) -> Self {
        Self {
            cmd_tx,
            lease_id,
            persisted_prompt_ids: Vec::new(),
            resolved: false,
        }
    }

    fn mark_persisted(&mut self, prompt_id: String) {
        self.persisted_prompt_ids.push(prompt_id);
    }

    fn resolve(&mut self, reason: SteerResolveReason) {
        if self.resolved {
            return;
        }
        self.resolved = true;
        let _ = self.cmd_tx.send(SessionCommand::ResolveSteerLease {
            lease_id: self.lease_id,
            persisted_prompt_ids: self.persisted_prompt_ids.clone(),
            reason,
        });
    }
}

impl Drop for SteerLeaseGuard {
    fn drop(&mut self) {
        self.resolve(SteerResolveReason::WorkerDropped);
    }
}

pub(crate) async fn inject_pending_steers_with_empty_pause(
    ctx: &TurnCtx,
    target: &TurnKey,
    cancel: &CancellationToken,
    close_if_empty: bool,
    fire_empty_pause: bool,
    directives: &mut crate::subagents::ModelDirectives,
) -> Result<bool, TurnOutcome> {
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    let (respond_to, rx) = oneshot::channel();
    ctx.cmd_tx
        .send(SessionCommand::LeasePendingSteers {
            target: target.clone(),
            close_if_empty,
            respond_to,
        })
        .map_err(|_| TurnOutcome::Error {
            message: "session actor closed".into(),
        })?;
    let Some(lease) = rx.await.map_err(|_| TurnOutcome::Error {
        message: "session actor closed".into(),
    })?
    else {
        return Ok(false);
    };
    inject_steer_lease(ctx, lease, cancel, fire_empty_pause, directives).await
}

/// Consume an already granted lease without asking the actor a second time.
pub(super) async fn inject_steer_lease(
    ctx: &TurnCtx,
    mut lease: super::SteerLease,
    cancel: &CancellationToken,
    fire_empty_pause: bool,
    directives: &mut crate::subagents::ModelDirectives,
) -> Result<bool, TurnOutcome> {
    if lease.items.is_empty() {
        if fire_empty_pause {
            await_inject_pause(ctx, InjectPausePoint::EmptyLease).await;
        }
        return Ok(false);
    }

    let mut guard = SteerLeaseGuard::new(ctx.cmd_tx.clone(), lease.lease_id);
    // No await separates receiving the grant and installing the execution
    // guard. After this transfer only that guard resolves success/error/cancel.
    lease.handoff_to_execution_guard();
    await_inject_pause(ctx, InjectPausePoint::Lease).await;

    for item in lease.items {
        if cancel.is_cancelled() {
            guard.resolve(SteerResolveReason::Cancelled);
            return Err(TurnOutcome::Cancelled);
        }
        let mentions = item.mention_input.or_else(|| {
            (item.scan_prompt_mentions && item.text.contains('@'))
                .then(|| MentionInput::from_fragment(&item.text, 0, &item.image_spans))
        });
        let attached = match mentions {
            Some(mentions) => {
                let attached = attach_for_turn(ctx, cancel, &mentions).await;
                #[cfg(any(test, feature = "test-support"))]
                {
                    let hold = ctx.test_hooks.steer_attachment_hold.lock().unwrap().take();
                    if let Some(hold) = hold {
                        hold.started.notify_one();
                        hold.release.notified().await;
                    }
                }
                attached
            }
            None => AttachResult::default(),
        };
        // Attachment reads can return a partial result on cancellation.
        // Leave this row uncommitted so the actor can restore its original input.
        if cancel.is_cancelled() {
            guard.resolve(SteerResolveReason::Cancelled);
            return Err(TurnOutcome::Cancelled);
        }
        emit_attach_skip_notices(&ctx.events, &attached.skips);
        let user_authored_text = Some(protocol::text_without_image_spans(
            &item.text,
            &item.image_spans,
        ));
        let (mut content, skill_invocation) = match item.skill {
            Some(skill) => (skill.expanded_text, Some(skill.display)),
            None => (item.text, None),
        };
        if !attached.blocks.is_empty() {
            content.push_str("\n\n");
            content.push_str(&attached.blocks.join("\n\n"));
        }
        let user = UserItem {
            client_message: None,
            content,
            images: super::commands::image_refs_in_span_order(&item.image_spans),
            prompt_index: None,
            skill_invocation,
            created_at: None,
            interjection: true,
            user_authored_text,
        };
        if ctx.bridge.agent_control().is_some() {
            directives.apply_user(&user, &ctx.routes, Some(ctx.route_name.as_str()));
        }
        let batch = vec![
            ConversationItem::system_reminder(steer_reminder(ctx.steer_note)),
            ConversationItem::User(user),
        ];
        let admission = cancel.clone();
        match ctx
            .chat
            .push_steer_if(batch, attached.reads, move || !admission.is_cancelled())
            .await
        {
            Ok(()) => {
                guard.mark_persisted(item.prompt_id);
                await_inject_pause(ctx, InjectPausePoint::Persist).await;
            }
            Err(chat::ChatError::PreconditionRejected) if cancel.is_cancelled() => {
                guard.resolve(SteerResolveReason::Cancelled);
                return Err(TurnOutcome::Cancelled);
            }
            Err(error) => {
                guard.resolve(SteerResolveReason::PersistenceError);
                return Err(persistence_outcome(&ctx.events, error));
            }
        }
        if cancel.is_cancelled() {
            guard.resolve(SteerResolveReason::Cancelled);
            return Err(TurnOutcome::Cancelled);
        }
    }

    let injected = !guard.persisted_prompt_ids.is_empty();
    guard.resolve(SteerResolveReason::Completed);
    Ok(injected)
}
