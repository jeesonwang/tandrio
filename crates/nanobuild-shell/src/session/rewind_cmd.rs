use nanobuild_chat::rewind::{
    detect_conflicts, load_points, plan_rewind, prepare_rewind_transaction, range_taints,
    recover_incomplete_rewind, PrepareError, RewindPhase, RewindTransaction,
};
use nanobuild_chat::usage::TokenLedger;
use nanobuild_chat::{ChatRewindGuard, ChatStateHandle};
use nanobuild_tools::{ReadGuardPhase, ReadPathGuard, WritePathGuard};
use nanobuild_types::ConversationItem;

use super::commands::RewindReport;
use super::TurnCtx;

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
    let items = match ctx.chat.items().await {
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
    let taints = range_taints(&points, target);
    if !taints.is_empty() {
        return RewindReport {
            target: Some(target),
            taints,
            recovered_transaction,
            message: "file rewind refused: checkpoint contains untracked or unsupported mutations"
                .into(),
            ..Default::default()
        };
    }

    let plans = plan_rewind(&points, target);
    let write_guard = WritePathGuard::from_policy(&ctx.policy, ctx.cwd.clone());
    let read_guard = ReadPathGuard::from_policy(&ctx.policy, ctx.cwd.clone());
    for plan in &plans {
        if let Err(reason) = write_guard.check(&plan.path) {
            return RewindReport::error(reason);
        }
        if read_guard.blocks_read(&plan.path, &ReadGuardPhase::Preview) {
            return RewindReport::error(format!(
                "read policy denies rewind of {}",
                plan.path.display()
            ));
        }
    }
    let mut conflicts = Vec::new();
    for plan in &plans {
        let root = write_guard
            .write_root(&plan.path)
            .unwrap_or_else(|| ctx.cwd.clone());
        conflicts.extend(detect_conflicts(&root, std::slice::from_ref(plan)).await);
    }
    if !conflicts.is_empty() {
        return RewindReport::conflicts(target, conflicts);
    }

    let new_items = items[..cut].to_vec();
    let remaining_points: Vec<_> = points
        .into_iter()
        .filter(|point| point.prompt_index < target)
        .collect();
    let new_ledger = TokenLedger::reseeded_for_items(&new_items);
    let txn_id = uuid::Uuid::now_v7().to_string();
    let chat_guard = match ctx
        .chat
        .prepare_rewind(new_items, new_ledger, txn_id.clone())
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
        &plans,
        &remaining_points,
        chat_guard.conversation_tmp().to_path_buf(),
        chat_guard.meta_tmp().to_path_buf(),
        &[],
        Some(&write_guard),
    )
    .await
    {
        Ok(txn) => txn,
        Err(PrepareError::Conflicts(conflicts)) => {
            let _ = chat_guard.abort().await;
            return RewindReport::conflicts(target, conflicts);
        }
        Err(PrepareError::Taints(taints)) => {
            let _ = chat_guard.abort().await;
            return RewindReport {
                target: Some(target),
                taints,
                recovered_transaction,
                message:
                    "file rewind refused: checkpoint contains untracked or unsupported mutations"
                        .into(),
                ..Default::default()
            };
        }
        Err(error) => {
            let _ = chat_guard.abort().await;
            return RewindReport::error(error.to_string());
        }
    };

    let mut report = commit_rewind(&ctx.chat, txn, chat_guard).await;
    report.recovered_transaction |= recovered_transaction;
    report
}

async fn commit_rewind(
    chat: &ChatStateHandle,
    mut txn: RewindTransaction,
    guard: ChatRewindGuard,
) -> RewindReport {
    let target = txn.journal.target;
    if let Err(error) = txn.set_phase(RewindPhase::Applying).await {
        let _ = guard.abort().await;
        let _ = txn.abort_prepared().await;
        return RewindReport::error(error.to_string());
    }
    let files = match txn.apply_files().await {
        Ok(files) => files,
        Err(error) => return rollback_report(chat, txn, guard, error).await,
    };
    if let Err(error) = txn.apply_points().await {
        return rollback_report(chat, txn, guard, error).await;
    }
    if let Err(error) = guard.commit().await {
        return rollback_live_report(chat, txn, error).await;
    }
    if let Err(error) = txn.mark_conversation_applied() {
        return rollback_live_report(chat, txn, error).await;
    }
    if let Err(error) = txn.mark_meta_applied() {
        return rollback_live_report(chat, txn, error).await;
    }
    if let Err(error) = txn.finish_committed().await {
        return RewindReport::error(format!("rewind recovery required: {error}"));
    }
    RewindReport {
        target: Some(target),
        restored: files.restored,
        deleted: files.deleted,
        message: "rewound".into(),
        ..Default::default()
    }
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
