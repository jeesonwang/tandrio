use chat::rewind::{
    load_points, prepare_rewind_transaction, recover_incomplete_rewind, RewindPhase,
    RewindTransaction,
};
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
    if ctx.rewind.agents_are_open() && ctx.rewind.range_has_subagent(&points, target) {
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
    if ctx.rewind.agents_are_open() && ctx.rewind.range_has_subagent(&points, target) {
        return RewindReport::error(SUBAGENT_REWIND_REFUSAL);
    }
    if let Some(hooks) = &hooks {
        if let Err(error) = (hooks.cancel_uncommitted)().await {
            return RewindReport::error(error);
        }
    }
    if ctx.rewind.range_has_subagent(&points, target) {
        if let Some(drainer) = &ctx.inbox_drainer {
            let _ = drainer.drain_ready(false, false, "").await;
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
    let mut new_items = items[..cut].to_vec();
    preserve_session_meta_across_rewind(&items, cut, &mut new_items);
    let remaining_points: Vec<_> = points
        .iter()
        .filter(|point| point.prompt_index < target)
        .cloned()
        .collect();
    let txn_id = uuid::Uuid::now_v7().to_string();
    let chat_guard = match ctx
        .chat
        .prepare_task_rewind(
            new_items.clone(),
            txn_id.clone(),
            ctx.bridge
                .tasks
                .record_snapshots()
                .into_iter()
                .filter_map(|s| Some((s.id, s.tool_call_id?)))
                .collect(),
        )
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

    let mut advisory_taints: Vec<chat::rewind::CheckpointTaint> = Vec::new();
    for taint in chat::rewind::range_taints(&points, target) {
        if matches!(taint, chat::rewind::CheckpointTaint::Subagent { .. }) {
            if !advisory_taints
                .iter()
                .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. }))
            {
                advisory_taints.push(taint);
            }
        } else if !taint.is_blocking() && !advisory_taints.contains(&taint) {
            advisory_taints.push(taint);
        }
    }
    if ctx.rewind.range_has_subagent(&points, target)
        && !advisory_taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. }))
    {
        advisory_taints.push(chat::rewind::CheckpointTaint::Subagent {
            reason: crate::subagents::SUBAGENT_TAINT_REASON.to_string(),
        });
    }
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

fn preserve_session_meta_across_rewind(
    items: &[ConversationItem],
    cut: usize,
    new_items: &mut Vec<ConversationItem>,
) {
    let latest_source = items.iter().rev().find_map(|item| match item {
        ConversationItem::SessionMeta(meta) => meta.creation_source,
        _ => None,
    });
    if let Some(source) = latest_source {
        let kept_source = new_items.iter().rev().find_map(|item| match item {
            ConversationItem::SessionMeta(meta) => meta.creation_source,
            _ => None,
        });
        if kept_source != Some(source) {
            new_items.push(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(source),
            }));
        }
    }

    let mut tail_title_state: Option<Option<String>> = None;
    for item in &items[cut..] {
        if let ConversationItem::SessionMeta(meta) = item {
            if meta.is_creation_source_only() {
                continue;
            }
            if meta.manual {
                tail_title_state = Some(meta.title.clone());
            } else if meta.title.is_none() {
                tail_title_state = Some(None);
            }
        }
    }
    match tail_title_state {
        Some(Some(title)) => {
            new_items.push(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some(title),
                manual: true,
                creation_source: None,
            }));
        }
        Some(None) => {
            let had_prefix_title = new_items.iter().any(|item| {
                matches!(
                    item,
                    ConversationItem::SessionMeta(meta) if !meta.is_creation_source_only()
                )
            });
            if had_prefix_title {
                new_items.push(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: None,
                }));
            }
        }
        None => {}
    }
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
            ctx.context_state.invalidate();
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
            super::actor::notify_quarantined_tasks(ctx);
            ctx.context_state.invalidate();
            if let Some(ledger) = &ctx.changes {
                ledger.clear_turn_diff(&ctx.executor_session_id).await;
            }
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
    let view = guard.observations().clone();
    // Drain any writer which already owns a reservation. New reservations
    // are blocked by the generation barrier until the outcome is installed.
    let writer = chat.lock_task_delivery().await;
    tasks_coordinator
        .lock()
        .expect("tasks coordinator")
        .begin_rewind();
    drop(writer);
    if let Err(error) = guard.commit().await {
        let result = rollback_live_report(chat, txn, error).await;
        tasks_coordinator
            .lock()
            .expect("tasks coordinator")
            .replay_deferred();
        return result;
    }
    tasks_coordinator
        .lock()
        .expect("tasks coordinator")
        .commit_rewind_view(target, surviving_items, tasks, &view);
    txn.note_session_artifacts_applied();
    if let Some(store) = tasks.log_store() {
        if let Err(error) = store.sync_meta().await {
            tracing::warn!(%error,"rewind committed, failed to sync background task mirror");
        }
    }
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

    async fn pc_usage_rewind_sample(chat: &ChatStateHandle, input: u64, cached: u64) {
        chat.commit_sample(
            chat::RequestAnchor {
                history_epoch: chat.history_epoch().await.unwrap(),
                item_count: chat.items().await.unwrap().len() as u64,
                notice_seq: 0,
            },
            vec![ConversationItem::assistant("reply", Vec::new())],
            protocol::TokenUsage {
                input_tokens: Some(input),
                cached_input_tokens: Some(cached),
                output_tokens: Some(2),
                completeness: protocol::UsageCompleteness::Complete,
                ..Default::default()
            },
            "",
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn bg_contract_rewind_proofs() {
        use super::super::tasks::{DeliveryState, SessionTaskCoordinator};
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
            dir.path().into(),
            Arc::new(tools::AtomicPermission::allow_all()),
            tools::SessionPolicy::default(),
        )
        .await;
        let path = chat.path();
        let registry = &ctx.bridge.tasks;
        registry.set_owner_session_id("s");
        let store =
            Arc::new(tools::TaskLogStore::new_persistent(&path, Default::default()).unwrap());
        registry.set_log_store(store.clone());
        chat.push_indexed_user_message("start".into(), 1)
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "bash".into(),
                name: "bash".into(),
                arguments: r#"{"command":"exit 7","block_until_ms":0}"#.into(),
            }],
        ))
        .await
        .unwrap();
        let id = registry.register_reserved_full(
            registry.reserve_capacity().unwrap(),
            "exit 7".into(),
            1,
            Default::default(),
            None,
            Some("bash".into()),
            None,
            tools::TaskRegistration::background(false),
        );
        chat.push_item(ConversationItem::tool_result(
            "bash",
            format!("task_id: {id}"),
        ))
        .await
        .unwrap();
        registry.commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None);
        chat.push_indexed_user_message("delivery".into(), 2)
            .await
            .unwrap();
        let coord = &ctx.tasks_coordinator;
        let items = chat.rewind_history().await.unwrap();
        let (draft, ids) = {
            let mut c = coord.lock().unwrap();
            c.restore_from_history(&registry.record_snapshots(), &items, registry);
            c.reserve_next_batch(16, 16384).unwrap()
        };
        let delivery_id = draft.delivery_id.clone();
        let receipt = chat.append_background_task_notice(draft).await.unwrap();
        coord.lock().unwrap().commit_batch_delivered(
            &ids,
            &delivery_id,
            receipt.notice_seq,
            Some(2),
            registry,
        );
        chat.push_indexed_user_message("observe".into(), 3)
            .await
            .unwrap();
        let batch = {
            let mut c = coord.lock().unwrap();
            let DeliveryState::Delivered { proof } = c.get_task(&id).unwrap().delivery.clone()
            else {
                panic!()
            };
            c.begin_observation("s", "synthetic", "first", vec![proof])
                .unwrap()
        };
        let anchor = chat.record_observation(batch.clone()).await.unwrap();
        assert_eq!(
            coord
                .lock()
                .unwrap()
                .settle_observation(&batch, anchor, registry),
            ids
        );
        store.sync_meta().await.unwrap();
        let stale = std::fs::read(tools::tasks_meta_path_for(&path)).unwrap();
        chat.push_indexed_user_message("after".into(), 4)
            .await
            .unwrap();
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        chat.replace_items(chat::assemble_compacted_history(&live, "summary").unwrap())
            .await
            .unwrap();
        std::fs::write(chat::rewind::rewind_points_path(&path), b"").unwrap();
        // Fail after conversation and meta installation, before the archive
        // rename. Both the actor and the task mirror must keep the old proof.
        let before = chat.task_history().await.unwrap();
        let cut = before
            .0
            .iter()
            .take_while(|i| !matches!(i,ConversationItem::User(u) if u.prompt_index==Some(3)))
            .cloned()
            .collect::<Vec<_>>();
        let txn_id = uuid::Uuid::now_v7().to_string();
        let guard = chat
            .prepare_rewind(cut.clone(), txn_id.clone())
            .await
            .unwrap();
        let txn = prepare_rewind_transaction(
            &path,
            dir.path(),
            txn_id,
            3,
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
        std::fs::remove_file(guard.history_tmp()).unwrap();
        let failure = commit_rewind(&ctx, txn, guard, &cut, &CancellationToken::new()).await;
        assert!(failure.message.contains("rolled back"), "{failure:?}");
        assert_eq!(chat.task_history().await.unwrap(), before);
        assert_eq!(registry.undelivered_count(), 0);
        assert!(coord
            .lock()
            .unwrap()
            .get_task(&id)
            .unwrap()
            .observed
            .is_some());
        for target in [4, 3, 2, 1] {
            if target == 3 {
                for i in 0..256 {
                    registry.force_reclaim_undelivered_slot(&format!("existing-{i}"));
                }
            }
            let report = run_rewind(&ctx, Some(target), &CancellationToken::new()).await;
            assert_eq!(report.target, Some(target), "{report:?}");
            let (items, view) = chat.task_history().await.unwrap();
            assert_eq!(view.high_water, 1);
            assert_eq!(view.branch_id, 5 - target);
            assert_eq!(
                chat.lookup_observation(batch.clone()).await.is_ok(),
                target == 4
            );
            let record = coord.lock().unwrap().get_task(&id).unwrap().clone();
            assert_eq!(record.observed.is_some(), target == 4);
            match target {
                4 | 3 => assert!(matches!(record.delivery, DeliveryState::Delivered { .. })),
                2 => assert_eq!(record.delivery, DeliveryState::Pending),
                _ => assert_eq!(record.delivery, DeliveryState::DiscardedBranch),
            }
            if target == 3 {
                assert_eq!(registry.undelivered_count(), 257);
                assert!(registry.reserve_capacity().is_err() && registry.snapshot(&id).is_some());
                registry.release_undelivered_slot("existing-0");
                assert!(registry.reserve_capacity().is_err());
                registry.release_undelivered_slot("existing-1");
                assert!(registry.reserve_capacity().is_ok());
                for i in 2..256 {
                    registry.release_undelivered_slot(&format!("existing-{i}"));
                }
            }
            let count = usize::from(matches!(target, 2 | 3));
            assert_eq!(registry.undelivered_count(), count);
            // Simulate a crash before updating the task mirror, using the committed disk meta.
            let disk = chat::usage::read_meta(&chat::usage::meta_path_for(&path))
                .unwrap()
                .unwrap()
                .observations
                .unwrap();
            assert_eq!(disk, view);
            let copy = dir.path().join(format!("stale-{target}.jsonl"));
            std::fs::create_dir(tools::task_dir_for(&copy)).unwrap();
            std::fs::write(tools::tasks_meta_path_for(&copy), &stale).unwrap();
            let logs =
                Arc::new(tools::TaskLogStore::new_persistent(copy, Default::default()).unwrap());
            let fresh = tools::TaskRegistry::new().with_log_store(logs.clone());
            fresh.set_owner_session_id("s");
            let mut restored = SessionTaskCoordinator::new();
            restored.restore_with_view(&logs.recovered_snapshots(), &items, &fresh, &disk);
            assert_eq!(fresh.undelivered_count(), count);
            assert_eq!(
                fresh.record_snapshot(&id).unwrap().observed,
                record.observed
            );
            assert!(!restored.has_pending_for_wake());
            assert_eq!(restored.pending_count(), usize::from(target == 2));
            if target == 3 {
                assert_eq!(restored.prepare_task_evidence(&fresh).len(), 1);
            }
            logs.quiesce_for_delete().await;
        }
        chat.shutdown_history().await.unwrap();
        store.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn pc_usage_rewind_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
            dir.path().into(),
            Arc::new(tools::AtomicPermission::allow_all()),
            tools::SessionPolicy::default(),
        )
        .await;
        let lineage = chat::CacheLineage {
            inherited_prompt_cache_key: Some("original".into()),
            task_prompt_cache_key: Some("family".into()),
        };
        chat.init_cache_lineage(lineage.clone(), None)
            .await
            .unwrap();
        for (index, input, cached) in [(1, 100, 40), (2, 80, 20)] {
            chat.push_indexed_user_message("prompt".into(), index)
                .await
                .unwrap();
            pc_usage_rewind_sample(&chat, input, cached).await;
        }
        let before = serde_json::to_value(chat.usage_snapshot().await.unwrap()).unwrap();
        let path = chat.path();
        std::fs::write(chat::rewind::rewind_points_path(&path), b"").unwrap();
        let report = run_rewind(&ctx, Some(2), &CancellationToken::new()).await;
        assert_eq!(report.target, Some(2), "{report:?}");
        assert_eq!(chat.cache_lineage().await.unwrap(), lineage);
        let rewound = chat.usage_snapshot().await.unwrap();
        assert_eq!(rewound.authoritative_total, None);
        chat.shutdown_history().await.unwrap();

        let reopened = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(reopened.cache_lineage().await.unwrap(), lineage);
        assert_eq!(reopened.usage_snapshot().await.unwrap(), rewound);
        let after = serde_json::to_value(rewound).unwrap();
        assert_eq!(after["total_input_tokens"], 180);
        assert_eq!(after["total_cached_input_tokens"], 60);
        assert!(after["last_input_tokens"].is_null());
        assert!(after["last_cached_input_tokens"].is_null());
        assert_eq!(before["last_input_tokens"], 80);
        assert_eq!(before["last_cached_input_tokens"], 20);

        reopened
            .push_item(ConversationItem::user("next"))
            .await
            .unwrap();
        pc_usage_rewind_sample(&reopened, 30, 5).await;
        reopened.shutdown_history().await.unwrap();
        let reopened = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let after = serde_json::to_value(reopened.usage_snapshot().await.unwrap()).unwrap();
        assert_eq!(after["total_input_tokens"], 210);
        assert_eq!(after["total_cached_input_tokens"], 65);
        assert_eq!(after["last_input_tokens"], 30);
        assert_eq!(after["last_cached_input_tokens"], 5);
    }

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
                .prepare_rewind(cut.clone(), txn_id.clone())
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
                assert!(ctx.bridge.file_reads().get(&key).unwrap().has_read);
                assert_eq!(
                    *ctx.bridge.file_read_initialization().lock().await,
                    FileReadInitialization::Ready
                );
            }
        }
    }

    #[tokio::test]
    async fn rewind_preserves_post_cut_manual_rename_and_late_creation_source() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat) = super::super::tool_calls::tests::turn_ctx(
            dir.path().into(),
            Arc::new(tools::AtomicPermission::allow_all()),
            tools::SessionPolicy::default(),
        )
        .await;
        chat.push_indexed_user_message("turn one prompt".into(), 1)
            .await
            .unwrap();
        pc_usage_rewind_sample(&chat, 50, 10).await;
        // Seed .rewind_history sidecar before turn 2 so `.rewind_history` retention is also verified.
        chat.capture_rewind_history(&chat.items().await.unwrap())
            .await
            .unwrap();
        chat.push_indexed_user_message("turn two prompt".into(), 2)
            .await
            .unwrap();
        pc_usage_rewind_sample(&chat, 40, 5).await;
        // Write manual rename and creation_source AFTER cut (turn 2).
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Post-cut manual".into()),
            manual: true,
            creation_source: None,
        }))
        .await
        .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(protocol::SessionCreationSource::Interactive),
        }))
        .await
        .unwrap();

        let path = chat.path();
        std::fs::write(chat::rewind::rewind_points_path(&path), b"").unwrap();
        let report = run_rewind(&ctx, Some(2), &CancellationToken::new()).await;
        assert_eq!(report.message, "rewound", "{report:?}");
        chat.shutdown_history().await.unwrap();

        match chat::inspect_resume_log(&path) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(meta.title, "Post-cut manual");
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
            }
            other => panic!("expected Resumable after rewind, got {other:?}"),
        }

        let reopened = chat::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        let live_items = reopened.items().await.unwrap();
        assert!(live_items.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(meta)
                if meta.title.as_deref() == Some("Post-cut manual") && meta.manual
        )));
        assert!(live_items.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(meta)
                if meta.creation_source == Some(protocol::SessionCreationSource::Interactive)
        )));
        let rewind_arch = reopened.rewind_history().await.unwrap();
        assert!(rewind_arch.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(meta)
                if meta.title.as_deref() == Some("Post-cut manual") && meta.manual
        )));
        assert!(rewind_arch.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(meta)
                if meta.creation_source == Some(protocol::SessionCreationSource::Interactive)
        )));
        reopened.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn rewind_handles_post_cut_rename_reset_and_creation_source_override() {
        // Subcase A: prefix title before cut + post-cut rename then `/rename --reset`
        // + late creation_source override (Headless before cut -> Interactive after cut).
        let dir_a = tempfile::tempdir().unwrap();
        let (ctx_a, chat_a) = super::super::tool_calls::tests::turn_ctx(
            dir_a.path().into(),
            Arc::new(tools::AtomicPermission::allow_all()),
            tools::SessionPolicy::default(),
        )
        .await;
        chat_a
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(protocol::SessionCreationSource::Headless),
            }))
            .await
            .unwrap();
        chat_a
            .push_indexed_user_message("First visible prompt".into(), 1)
            .await
            .unwrap();
        pc_usage_rewind_sample(&chat_a, 50, 10).await;
        chat_a
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Prefix Title".into()),
                manual: true,
                creation_source: None,
            }))
            .await
            .unwrap();
        chat_a
            .capture_rewind_history(&chat_a.items().await.unwrap())
            .await
            .unwrap();
        chat_a
            .push_indexed_user_message("Second prompt".into(), 2)
            .await
            .unwrap();
        pc_usage_rewind_sample(&chat_a, 30, 5).await;
        chat_a
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Ignored temporary".into()),
                manual: true,
                creation_source: None,
            }))
            .await
            .unwrap();
        chat_a
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: None,
            }))
            .await
            .unwrap();
        chat_a
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(protocol::SessionCreationSource::Interactive),
            }))
            .await
            .unwrap();

        let path_a = chat_a.path();
        std::fs::write(chat::rewind::rewind_points_path(&path_a), b"").unwrap();
        let report_a = run_rewind(&ctx_a, Some(2), &CancellationToken::new()).await;
        assert_eq!(report_a.message, "rewound", "{report_a:?}");
        chat_a.shutdown_history().await.unwrap();

        match chat::inspect_resume_log(&path_a) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.title, "First visible prompt",
                    "post-cut --reset must clear prefix title back to first user turn"
                );
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
            }
            other => panic!("expected Resumable for subcase A, got {other:?}"),
        }
        let reopened_a = chat::ChatStateHandle::load(path_a, "sys".into())
            .await
            .unwrap();
        assert!(!reopened_a.rewind_history().await.unwrap().is_empty());
        reopened_a.shutdown_history().await.unwrap();

        // Subcase B: no prefix title before cut + post-cut rename then `/rename --reset`.
        let dir_b = tempfile::tempdir().unwrap();
        let (ctx_b, chat_b) = super::super::tool_calls::tests::turn_ctx(
            dir_b.path().into(),
            Arc::new(tools::AtomicPermission::allow_all()),
            tools::SessionPolicy::default(),
        )
        .await;
        chat_b
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(protocol::SessionCreationSource::Interactive),
            }))
            .await
            .unwrap();
        chat_b
            .push_indexed_user_message("Clean first prompt".into(), 1)
            .await
            .unwrap();
        pc_usage_rewind_sample(&chat_b, 50, 10).await;
        chat_b
            .push_indexed_user_message("Second prompt".into(), 2)
            .await
            .unwrap();
        pc_usage_rewind_sample(&chat_b, 30, 5).await;
        chat_b
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Transient".into()),
                manual: true,
                creation_source: None,
            }))
            .await
            .unwrap();
        chat_b
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: None,
            }))
            .await
            .unwrap();

        let path_b = chat_b.path();
        std::fs::write(chat::rewind::rewind_points_path(&path_b), b"").unwrap();
        let report_b = run_rewind(&ctx_b, Some(2), &CancellationToken::new()).await;
        assert_eq!(report_b.message, "rewound", "{report_b:?}");
        chat_b.shutdown_history().await.unwrap();

        match chat::inspect_resume_log(&path_b) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(meta.title, "Clean first prompt");
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
            }
            other => panic!("expected Resumable for subcase B, got {other:?}"),
        }
        let reopened_b = chat::ChatStateHandle::load(path_b, "sys".into())
            .await
            .unwrap();
        let items_b = reopened_b.items().await.unwrap();
        // `rewind_history()` overlays live SessionMeta before turn 1, so the hoisted
        // `[Transient, reset]` pair remains before `cut` and cleanly resolves as reset.
        let last_title_meta_b = items_b.iter().rev().find_map(|item| match item {
            ConversationItem::SessionMeta(meta) if !meta.is_creation_source_only() => Some(meta),
            _ => None,
        });
        assert!(
            last_title_meta_b.is_some_and(|meta| meta.title.is_none() && !meta.manual),
            "expected post-cut --reset to clear transient rename in {items_b:?}"
        );
        assert!(!reopened_b.rewind_history().await.unwrap().is_empty());
        reopened_b.shutdown_history().await.unwrap();
    }

    #[test]
    fn preserve_session_meta_across_rewind_covers_post_cut_branches() {
        let source_only = |source| {
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(source),
            })
        };
        let manual_title = |title: &str| {
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some(title.into()),
                manual: true,
                creation_source: None,
            })
        };
        let reset_title = || {
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: None,
            })
        };

        // 1. Late creation_source (prefix had none) + post-cut manual rename + trailing source_only.
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
            manual_title("Post-cut manual"),
            source_only(protocol::SessionCreationSource::Interactive),
        ];
        let cut = 2;
        let mut new_items = items[..cut].to_vec();
        preserve_session_meta_across_rewind(&items, cut, &mut new_items);
        assert_eq!(
            new_items,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("u1", 1),
                source_only(protocol::SessionCreationSource::Interactive),
                manual_title("Post-cut manual"),
            ]
        );

        // 2. Prefix Headless overridden after cut + prefix title cleared by post-cut `--reset` (`had_prefix_title == true`).
        let items = vec![
            ConversationItem::system("sys"),
            source_only(protocol::SessionCreationSource::Headless),
            manual_title("Prefix title"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
            manual_title("Temporary"),
            reset_title(),
            source_only(protocol::SessionCreationSource::Interactive),
        ];
        let cut = 4;
        let mut new_items = items[..cut].to_vec();
        preserve_session_meta_across_rewind(&items, cut, &mut new_items);
        assert_eq!(
            new_items,
            vec![
                ConversationItem::system("sys"),
                source_only(protocol::SessionCreationSource::Headless),
                manual_title("Prefix title"),
                ConversationItem::indexed_user("u1", 1),
                source_only(protocol::SessionCreationSource::Interactive),
                reset_title(),
            ]
        );

        // 3. No prefix title (only creation_source_only in prefix) + post-cut rename + `--reset` (`had_prefix_title == false`).
        let items = vec![
            ConversationItem::system("sys"),
            source_only(protocol::SessionCreationSource::Interactive),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
            manual_title("Transient"),
            reset_title(),
        ];
        let cut = 3;
        let mut new_items = items[..cut].to_vec();
        preserve_session_meta_across_rewind(&items, cut, &mut new_items);
        assert_eq!(
            new_items,
            vec![
                ConversationItem::system("sys"),
                source_only(protocol::SessionCreationSource::Interactive),
                ConversationItem::indexed_user("u1", 1),
            ]
        );
    }
}
