use chat::rewind::{
    load_points, prepare_rewind_transaction, recover_incomplete_rewind, RewindPhase,
    RewindTransaction,
};
use chat::usage::TokenLedger;
use chat::{ChatRewindGuard, ChatStateHandle};
use protocol::ConversationItem;

use super::commands::RewindReport;
use super::TurnCtx;

const SUBAGENT_REWIND_REFUSAL: &str = "Rewind refused: the range contains a subagent checkpoint. Subagents are still running. File edits already made are kept.";

struct ReopenAdmission {
    restore: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl Drop for ReopenAdmission {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore();
        }
    }
}

pub(crate) async fn run_rewind(ctx: &TurnCtx, target: Option<u64>) -> RewindReport {
    let recovered_transaction = match recover_incomplete_rewind(&ctx.chat.path()).await {
        Ok(recovered) => recovered.recovered,
        Err(error) => {
            return RewindReport::error(format!("rewind recovery failed: {error}"));
        }
    };
    let points = match load_points(&ctx.rewind.points_path()).await {
        Ok(points) => points,
        Err(error) => {
            return RewindReport::error(format!("rewind history is unavailable: {error}"));
        }
    };
    let Some(target) = target.or_else(|| points.last().map(|point| point.prompt_index)) else {
        return RewindReport::error("no rewind points recorded yet");
    };
    if ctx.rewind.range_has_subagent(&points, target) {
        return RewindReport::error(SUBAGENT_REWIND_REFUSAL);
    }
    let hooks = ctx.rewind.admission();
    if let Some(hooks) = &hooks {
        (hooks.close)();
    }
    let mut reopen = ReopenAdmission {
        restore: hooks
            .as_ref()
            .map(|hooks| std::sync::Arc::clone(&hooks.restore)),
    };
    ctx.rewind.wait_recheck_hold().await;
    let points = match load_points(&ctx.rewind.points_path()).await {
        Ok(points) => points,
        Err(error) => {
            return RewindReport::error(format!("rewind history is unavailable: {error}"));
        }
    };
    if ctx.rewind.range_has_subagent(&points, target) {
        return RewindReport::error(SUBAGENT_REWIND_REFUSAL);
    }
    if let Some(hooks) = &hooks {
        if let Err(error) = (hooks.cancel_uncommitted)().await {
            reopen.restore.take();
            return RewindReport::error(error);
        }
    }
    let items = match ctx.chat.rewind_history().await {
        Ok(items) => items,
        Err(error) => return RewindReport::error(error.to_string()),
    };
    let Some(cut) = items.iter().position(
        |item| matches!(item, ConversationItem::User(user) if user.prompt_index == Some(target)),
    ) else {
        return RewindReport::error(
            "rewind target is not present in the remaining conversation; it may have been compacted",
        );
    };
    let (prompt_text, had_images) = match &items[cut] {
        ConversationItem::User(user) => (user.content.clone(), !user.images.is_empty()),
        _ => unreachable!("rewind target must point at a user item"),
    };
    let new_items = items[..cut].to_vec();
    let remaining_points: Vec<_> = points
        .iter()
        .filter(|point| point.prompt_index < target)
        .cloned()
        .collect();
    let new_ledger = TokenLedger::reseeded_for_items(&new_items);
    let txn_id = uuid::Uuid::now_v7().to_string();
    let chat_guard = match ctx
        .chat
        .prepare_rewind(new_items.clone(), new_ledger, txn_id.clone())
        .await
    {
        Ok(guard) => guard,
        Err(error) => return RewindReport::error(error.to_string()),
    };
    let txn = match prepare_rewind_transaction(
        &ctx.chat.path(),
        &ctx.cwd,
        txn_id,
        target,
        &[],
        &remaining_points,
        chat_guard.conversation_tmp().to_path_buf(),
        chat_guard.meta_tmp().to_path_buf(),
        chat_guard.history_tmp().to_path_buf(),
        &[],
        None,
    )
    .await
    {
        Ok(txn) => txn,
        Err(error) => {
            let _ = chat_guard.abort().await;
            return RewindReport::error(error.to_string());
        }
    };

    let mut advisory_taints: Vec<chat::rewind::CheckpointTaint> =
        chat::rewind::range_taints(&points, target)
            .into_iter()
            .filter(|t| !t.is_blocking())
            .collect();
    if !ctx.bridge.tasks.running_snapshots().is_empty()
        && !advisory_taints.contains(&chat::rewind::CheckpointTaint::BackgroundTask)
    {
        advisory_taints.push(chat::rewind::CheckpointTaint::BackgroundTask);
    }

    let mut report = commit_rewind(
        &ctx.chat,
        txn,
        chat_guard,
        ctx.changes.clone(),
        &ctx.tasks_coordinator,
        &new_items,
        &ctx.bridge.tasks,
    )
    .await;
    report.recovered_transaction |= recovered_transaction;
    if report.message == "rewound" {
        report.prompt_text = Some(prompt_text);
        report.had_images = had_images;
        report.taints = advisory_taints;
    }
    report
}

async fn commit_rewind(
    chat: &ChatStateHandle,
    mut txn: RewindTransaction,
    guard: ChatRewindGuard,
    changes: Option<std::sync::Arc<super::ChangesLedger>>,
    tasks_coordinator: &std::sync::Arc<std::sync::Mutex<super::SessionTaskCoordinator>>,
    surviving_items: &[ConversationItem],
    tasks: &tools::TaskRegistry,
) -> RewindReport {
    let target = txn.journal.target;
    if let Err(error) = txn.set_phase(RewindPhase::Applying).await {
        let _ = guard.abort().await;
        let _ = txn.abort_prepared().await;
        return RewindReport::error(error.to_string());
    }
    if let Err(error) = txn.apply_files().await {
        return rollback_report(chat, txn, guard, error).await;
    }
    let restores = rewind_restores(&txn);
    if let Err(error) = txn.apply_points().await {
        return rollback_report(chat, txn, guard, error).await;
    }
    if let Err(error) = guard.commit().await {
        return rollback_live_report(chat, txn, error).await;
    }
    tasks_coordinator
        .lock()
        .expect("tasks coordinator")
        .on_rewind_committed(target, surviving_items, tasks);
    txn.note_session_artifacts_applied();
    if let Err(error) = txn.finish_committed().await {
        return RewindReport::error(format!("rewind recovery required: {error}"));
    }
    if let Some(ledger) = changes {
        ledger.apply_rewind(&restores).await;
    }
    RewindReport {
        target: Some(target),
        message: "rewound".into(),
        restored: restores
            .iter()
            .filter_map(|restore| match restore {
                super::changes::RewindRestore::Confirmed {
                    path,
                    bytes: Some(_),
                } => Some(path.clone()),
                _ => None,
            })
            .collect(),
        deleted: restores
            .iter()
            .filter_map(|restore| match restore {
                super::changes::RewindRestore::Confirmed { path, bytes: None } => {
                    Some(path.clone())
                }
                _ => None,
            })
            .collect(),
        ..Default::default()
    }
}

fn rewind_restores(txn: &RewindTransaction) -> Vec<super::changes::RewindRestore> {
    txn.journal
        .file_backups
        .iter()
        .filter(|op| op.applied)
        .map(|op| super::changes::RewindRestore::Confirmed {
            path: op.path.clone(),
            bytes: op
                .restore_to
                .content
                .as_ref()
                .map(|text| text.as_bytes().to_vec()),
        })
        .collect()
}

async fn rollback_report(
    chat: &ChatStateHandle,
    mut txn: RewindTransaction,
    guard: ChatRewindGuard,
    error: impl ToString,
) -> RewindReport {
    let error = error.to_string();
    let _ = guard.abort().await;
    finish_live_rollback(chat, &mut txn, error).await
}

async fn rollback_live_report(
    chat: &ChatStateHandle,
    mut txn: RewindTransaction,
    error: impl ToString,
) -> RewindReport {
    finish_live_rollback(chat, &mut txn, error.to_string()).await
}

async fn finish_live_rollback(
    chat: &ChatStateHandle,
    txn: &mut RewindTransaction,
    error: String,
) -> RewindReport {
    match txn.rollback_live().await {
        Ok(()) => match chat.restore_after_rewind_rollback().await {
            Ok(()) => RewindReport::error(format!("rewind failed and was rolled back: {error}")),
            Err(restore) => RewindReport::error(format!(
                "rewind recovery required: commit={error}; restore={restore}"
            )),
        },
        Err(rollback) => RewindReport::error(format!(
            "rewind recovery required: commit={error}; rollback={rollback}"
        )),
    }
}
