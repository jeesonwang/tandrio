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

#[derive(Clone, Copy)]
enum RewindHistory {
    Original,
    Committed,
    Unconfirmed,
}

pub(crate) async fn run_rewind(
    ctx: &TurnCtx,
    target: Option<u64>,
    cancel: &tokio_util::sync::CancellationToken,
) -> RewindReport {
    let recovered_transaction = match recover_incomplete_rewind(&ctx.chat.path()).await {
        Ok(recovered) => recovered.recovered,
        Err(error) => {
            *ctx.bridge.file_read_initialization().lock().await =
                tools::FileReadInitialization::UnconfirmedRewind;
            ctx.bridge.file_reads().replace(Default::default());
            return RewindReport::error(format!("rewind recovery failed: {error}"));
        }
    };
    {
        let mut init = ctx.bridge.file_read_initialization().lock().await;
        if recovered_transaction || *init == tools::FileReadInitialization::UnconfirmedRewind {
            ctx.bridge.file_reads().replace(Default::default());
            *init = tools::FileReadInitialization::UnconfirmedRewind;
            if let Err(err) = ctx.chat.restore_after_rewind_rollback().await {
                return RewindReport::error(format!("rewind recovery failed: {err}"));
            }
            *init = tools::FileReadInitialization::Pending;
        }
    }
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
    let _reopen = ReopenAdmission {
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

    let mut report = commit_rewind(ctx, txn, chat_guard, &new_items, cancel).await;
    report.recovered_transaction |= recovered_transaction;
    if report.message == "rewound" {
        report.prompt_text = Some(prompt_text);
        report.had_images = had_images;
        report.taints = advisory_taints;
    }
    report
}

async fn commit_rewind(
    ctx: &TurnCtx,
    txn: RewindTransaction,
    guard: ChatRewindGuard,
    surviving_items: &[ConversationItem],
    cancel: &tokio_util::sync::CancellationToken,
) -> RewindReport {
    let mut init = ctx.bridge.file_read_initialization().lock().await;
    let (report, history) = apply_rewind(
        &ctx.chat,
        txn,
        guard,
        ctx.changes.clone(),
        &ctx.tasks_coordinator,
        surviving_items,
        &ctx.bridge.tasks,
    )
    .await;
    match history {
        RewindHistory::Original => {}
        RewindHistory::Unconfirmed => {
            ctx.extensions.mark_skills_dirty();
            if ctx.agents_md_enabled {
                ctx.agents_md_dirty_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                ctx.agents_md_dirty
                    .store(true, std::sync::atomic::Ordering::Release);
                ctx.bridge.on_agents_md_compaction();
            }
            ctx.bridge.file_reads().replace(Default::default());
            ctx.bridge.reviewed_declarations().clear();
            *init = tools::FileReadInitialization::UnconfirmedRewind;
        }
        RewindHistory::Committed => {
            ctx.extensions.mark_skills_dirty();
            if ctx.agents_md_enabled {
                ctx.agents_md_dirty_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                ctx.agents_md_dirty
                    .store(true, std::sync::atomic::Ordering::Release);
                ctx.bridge.on_agents_md_compaction();
                let (_startup, surviving_agents) =
                    super::compact::collect_validated_agents_md_paths(ctx, surviving_items, false)
                        .await;
                ctx.bridge.restore_agents_md_reminded(surviving_agents);
            }
            ctx.bridge.file_reads().replace(Default::default());
            ctx.bridge.reviewed_declarations().clear();
            *init = tools::FileReadInitialization::Pending;
            let mut synced_reviewed = false;
            match super::file_read_history::rewound_file_reads(ctx, cancel, &mut synced_reviewed)
                .await
            {
                Ok(restored) => {
                    ctx.bridge.file_reads().replace(restored);
                    *init = tools::FileReadInitialization::Ready;
                }
                Err(_) => {
                    if !synced_reviewed {
                        ctx.bridge
                            .reviewed_declarations()
                            .sync_from_items(surviving_items);
                    }
                }
            }
        }
    }
    report
}

async fn apply_rewind(
    chat: &ChatStateHandle,
    mut txn: RewindTransaction,
    guard: ChatRewindGuard,
    changes: Option<std::sync::Arc<super::ChangesLedger>>,
    tasks_coordinator: &std::sync::Arc<std::sync::Mutex<super::SessionTaskCoordinator>>,
    surviving_items: &[ConversationItem],
    tasks: &tools::TaskRegistry,
) -> (RewindReport, RewindHistory) {
    let target = txn.journal.target;
    if let Err(error) = txn.set_phase(RewindPhase::Applying).await {
        let _ = guard.abort().await;
        let _ = txn.abort_prepared().await;
        return (
            RewindReport::error(error.to_string()),
            RewindHistory::Original,
        );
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
        return (
            RewindReport::error(format!("rewind recovery required: {error}")),
            RewindHistory::Unconfirmed,
        );
    }
    if let Some(ledger) = changes {
        ledger.apply_rewind(&restores).await;
    }
    (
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
        },
        RewindHistory::Committed,
    )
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
) -> (RewindReport, RewindHistory) {
    let error = error.to_string();
    let _ = guard.abort().await;
    finish_live_rollback(chat, &mut txn, error).await
}

async fn rollback_live_report(
    chat: &ChatStateHandle,
    mut txn: RewindTransaction,
    error: impl ToString,
) -> (RewindReport, RewindHistory) {
    finish_live_rollback(chat, &mut txn, error.to_string()).await
}

async fn finish_live_rollback(
    chat: &ChatStateHandle,
    txn: &mut RewindTransaction,
    error: String,
) -> (RewindReport, RewindHistory) {
    match txn.rollback_live().await {
        Ok(()) => match chat.restore_after_rewind_rollback().await {
            Ok(()) => (
                RewindReport::error(format!("rewind failed and was rolled back: {error}")),
                RewindHistory::Original,
            ),
            Err(restore) => (
                RewindReport::error(format!(
                    "rewind recovery required: commit={error}; restore={restore}"
                )),
                RewindHistory::Unconfirmed,
            ),
        },
        Err(rollback) => (
            RewindReport::error(format!(
                "rewind recovery required: commit={error}; rollback={rollback}"
            )),
            RewindHistory::Unconfirmed,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::file_read_history::ensure_file_reads_restored;
    use super::*;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;
    use tools::{FileReadEvidence, FileReadInitialization, FileReadPathMode};

    #[tokio::test]
    async fn rollback_preserves_proof_only_after_the_original_history_is_confirmed() {
        for break_rollback in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
                dir.path().into(),
                Arc::new(tools::AtomicPermission::allow_all()),
                tools::SessionPolicy::default(),
            )
            .await;
            let key = tools::track_key(
                dir.path(),
                None,
                FileReadPathMode::Native,
                std::path::Path::new("file"),
            );
            ctx.bridge.file_reads().apply(&FileReadEvidence::Write {
                key: key.clone(),
                digest: tools::file_read_digest("known"),
                total_lines: 1,
            });
            chat.push_user_message("surviving prompt".into())
                .await
                .unwrap();
            let original = chat.items().await.unwrap();
            let cut = original[..1].to_vec();
            std::fs::write(chat::rewind::rewind_points_path(&chat.path()), b"").unwrap();
            let txn_id = uuid::Uuid::now_v7().to_string();
            let guard = chat
                .prepare_rewind(
                    cut.clone(),
                    TokenLedger::reseeded_for_items(&cut),
                    txn_id.clone(),
                )
                .await
                .unwrap();
            let txn = prepare_rewind_transaction(
                &chat.path(),
                dir.path(),
                txn_id,
                1,
                &[],
                &[],
                guard.conversation_tmp().into(),
                guard.meta_tmp().into(),
                guard.history_tmp().into(),
                &[],
                None,
            )
            .await
            .unwrap();
            // Force apply_points to fail; removing its staged backup separately
            // distinguishes a confirmed rollback from an unconfirmed one.
            std::fs::remove_file(&txn.journal.points_tmp).unwrap();
            if break_rollback {
                std::fs::remove_file(txn.journal.points_backup.as_ref().unwrap()).unwrap();
            }
            let report = commit_rewind(&ctx, txn, guard, &cut, &CancellationToken::new()).await;
            if break_rollback {
                assert!(report.message.contains("recovery required"), "{report:?}");
                assert_eq!(
                    *ctx.bridge.file_read_initialization().lock().await,
                    FileReadInitialization::UnconfirmedRewind
                );
                assert!(ctx.bridge.file_reads().get(&key).is_none());
                assert!(ensure_file_reads_restored(&ctx, &CancellationToken::new())
                    .await
                    .is_err());
            } else {
                assert!(report.message.contains("rolled back"), "{report:?}");
                assert_eq!(chat.items().await.unwrap(), original);
                assert!(ctx.bridge.file_reads().get(&key).unwrap().full_read);
                assert_eq!(
                    *ctx.bridge.file_read_initialization().lock().await,
                    FileReadInitialization::Ready
                );
            }
        }
    }
}
