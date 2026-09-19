use std::sync::{Arc, Mutex};

use protocol::{ConversationItem, UserItem};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

use super::commands::{SessionCommand, SteerResolveReason, TurnKey};
use super::mentions::{attach_mentions, emit_attach_skip_notices};
use super::turn::persistence_outcome;
use super::{TurnCtx, TurnOutcome};

pub const INTERJECTION_NOTE: &str = "The user sent a message while you were working:";
pub const UNFINISHED_TASKS_REMINDER: &str =
    "Make sure to complete any unfinished tasks from previous turns.";

pub fn interjection_reminder() -> String {
    format!("{INTERJECTION_NOTE}\n\n{UNFINISHED_TASKS_REMINDER}")
}

#[derive(Clone)]
pub struct InjectTestPause {
    pub after_lease: Option<Arc<Notify>>,
    pub after_persist: Option<Arc<Notify>>,
    pub resume: Arc<Notify>,
}

static INJECT_PAUSE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static INJECT_PAUSE: Mutex<Option<InjectTestPause>> = Mutex::new(None);

pub struct InjectPauseLock(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

impl Drop for InjectPauseLock {
    fn drop(&mut self) {
        *INJECT_PAUSE.lock().expect("inject pause") = None;
    }
}

pub async fn lock_inject_test_pause() -> InjectPauseLock {
    let guard = INJECT_PAUSE_LOCK.lock().await;
    *INJECT_PAUSE.lock().expect("inject pause") = None;
    InjectPauseLock(guard)
}

pub fn set_inject_test_pause(pause: InjectTestPause) {
    *INJECT_PAUSE.lock().expect("inject pause") = Some(pause);
}

async fn await_inject_pause(select: impl Fn(&InjectTestPause) -> Option<Arc<Notify>>) {
    let (started, resume) = {
        let guard = INJECT_PAUSE.lock().expect("inject pause");
        match guard.as_ref() {
            Some(pause) => (select(pause), Some(pause.resume.clone())),
            None => (None, None),
        }
    };
    let Some(started) = started else {
        return;
    };
    started.notify_one();
    if let Some(resume) = resume {
        resume.notified().await;
    }
}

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

pub(crate) async fn inject_pending_steers(
    ctx: &TurnCtx,
    target: &TurnKey,
    cancel: &CancellationToken,
) -> Result<bool, TurnOutcome> {
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    let (respond_to, rx) = oneshot::channel();
    ctx.cmd_tx
        .send(SessionCommand::LeasePendingSteers {
            target: target.clone(),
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
    if lease.items.is_empty() {
        return Ok(false);
    }

    let mut guard = SteerLeaseGuard::new(ctx.cmd_tx.clone(), lease.lease_id);
    await_inject_pause(|pause| pause.after_lease.clone()).await;

    for item in lease.items {
        if cancel.is_cancelled() {
            guard.resolve(SteerResolveReason::Cancelled);
            return Err(TurnOutcome::Cancelled);
        }
        let attached = attach_mentions(&ctx.cwd, &ctx.policy, &item.text);
        emit_attach_skip_notices(&ctx.events, &attached.skips);
        let mut content = item.text;
        if !attached.blocks.is_empty() {
            content.push_str("\n\n");
            content.push_str(&attached.blocks.join("\n\n"));
        }
        let batch = vec![
            ConversationItem::system_reminder(interjection_reminder()),
            ConversationItem::User(UserItem {
                content,
                images: Vec::new(),
                prompt_index: None,
                skill_invocation: None,
                created_at: None,
                interjection: true,
            }),
        ];
        match ctx.chat.push_items_batch(batch).await {
            Ok(()) => {
                guard.mark_persisted(item.prompt_id);
                await_inject_pause(|pause| pause.after_persist.clone()).await;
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
