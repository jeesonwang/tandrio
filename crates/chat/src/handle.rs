use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use protocol::{
    AgentMessageDraft, AgentMessageReceipt, AssistantItem, BackgroundTaskNoticeDraft,
    BackgroundTaskNoticeReceipt, ClientMessageMeta, ConversationItem, ProviderScope, RouteItem,
    TokenUsage, ToolResultItem, ToolSpec, UserItem,
};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};

use crate::client_content::{PreparedContent, PromptAccepted, PromptInsertError};
use crate::commands::ChatCommand;
use crate::images::SessionImageStore;
use crate::lease::SessionWriteLease;
use crate::persist;
use crate::usage::{self, NoticeBook, TokenLedger};
use crate::{
    actor, CacheLineage, ChatError, ChatResult, CompactCommitBudget, CompactSnapshot,
    PendingTaskCacheKey, RequestAnchor,
};

pub struct RouteUsageAdmission {
    pub context: crate::HistorySnapshot,
    pub ledger: TokenLedger,
    accept: oneshot::Sender<()>,
    result: oneshot::Receiver<ChatResult<()>>,
}

impl RouteUsageAdmission {
    /// Submit the decision synchronously after releasing the snapshot budget
    /// and checking the caller. The returned receiver only observes the result.
    pub fn begin_commit(
        self,
        still_requested: impl FnOnce() -> bool,
    ) -> ChatResult<oneshot::Receiver<ChatResult<()>>> {
        let Self {
            context,
            ledger: _,
            accept,
            result,
        } = self;
        drop(context);
        if !still_requested() {
            return Err(ChatError::PreconditionRejected);
        }
        accept.send(()).map_err(|_| ChatError::ConcurrentMutation)?;
        Ok(result)
    }
}

pub use crate::commands::ChatRequest;

pub struct ChatRewindGuard {
    observations: crate::usage::ObservationBook,
    cmd_tx: mpsc::UnboundedSender<ChatCommand>,
    /// Keeps the history lease until rewind abort/commit finishes.
    #[allow(dead_code)]
    supervisor: Option<Arc<actor::WriterSupervisor>>,
    txn_id: String,
    conversation_tmp: PathBuf,
    meta_tmp: PathBuf,
    history_tmp: PathBuf,
    finished: bool,
}

impl ChatRewindGuard {
    pub fn observations(&self) -> &crate::usage::ObservationBook {
        &self.observations
    }
    pub fn conversation_tmp(&self) -> &Path {
        &self.conversation_tmp
    }

    pub fn meta_tmp(&self) -> &Path {
        &self.meta_tmp
    }

    pub fn history_tmp(&self) -> &Path {
        &self.history_tmp
    }

    pub fn txn_id(&self) -> &str {
        &self.txn_id
    }

    pub async fn commit(mut self) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::CommitRewind {
                txn_id: self.txn_id.clone(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        let result = rx.await.map_err(|_| ChatError::ActorClosed)?;
        if result.is_ok() {
            self.finished = true;
        }
        result
    }

    pub async fn abort(mut self) -> ChatResult<()> {
        self.finished = true;
        self.send_abort().await
    }

    /// Drop the guard without aborting the journal. The chat handle still owns the writer.
    #[cfg(test)]
    pub(crate) fn release_without_abort(mut self) {
        self.finished = true;
    }

    async fn send_abort(&self) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AbortRewind {
                txn_id: self.txn_id.clone(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }
}

impl Drop for ChatRewindGuard {
    fn drop(&mut self) {
        if !self.finished {
            let (reply, _rx) = oneshot::channel();
            let _ = self.cmd_tx.send(ChatCommand::AbortRewind {
                txn_id: self.txn_id.clone(),
                reply,
            });
        }
    }
}

#[derive(Clone)]
pub struct ChatStateHandle {
    streamed_tool_ids: Option<crate::StreamedToolIds>,
    #[cfg(any(test, feature = "test-support"))]
    observation_gate: Arc<Mutex<Option<oneshot::Receiver<bool>>>>,
    task_delivery: Arc<tokio::sync::Mutex<()>>,
    cmd_tx: mpsc::UnboundedSender<ChatCommand>,
    path: PathBuf,
    persistent_path: Option<PathBuf>,
    image_slot: Arc<Mutex<Option<Arc<SessionImageStore>>>>,
    budget: Arc<Mutex<Option<Arc<protocol::ContentBudget>>>>,
    io_funding: Option<Arc<persist::HistoryIoFunding>>,
    /// Last drop transfers writer + lease to the join reaper. Only successful
    /// shutdown_history confirms the thread has stopped and releases the lease.
    supervisor: Option<Arc<actor::WriterSupervisor>>,
}

impl ChatStateHandle {
    /// Scope early approvals on this worker handle to one streamed sample.
    pub fn track_streamed_tools(&mut self, ids: crate::StreamedToolIds) {
        self.streamed_tool_ids = Some(ids);
    }

    /// Record a pending interaction and clear the evidence durably before
    /// returning a decision that might authorize dispatch.
    pub async fn during_tool_wait<F: std::future::Future>(
        &self,
        call_id: &str,
        reliable: bool,
        phase: crate::ToolWait,
        interaction: F,
    ) -> ChatResult<F::Output> {
        self.during_tool_wait_if(call_id, reliable, phase, interaction, |_| {
            matches!(phase, crate::ToolWait::Approval)
        })
        .await
    }

    /// A refusal, cancellation or answer grants no authority. Preserve it even
    /// when cleanup fails. Only release a grant after its wait record is cleared.
    pub async fn during_tool_wait_if<F: std::future::Future>(
        &self,
        call_id: &str,
        reliable: bool,
        phase: crate::ToolWait,
        interaction: F,
        authorizes: impl FnOnce(&F::Output) -> bool,
    ) -> ChatResult<F::Output> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_WAIT: AtomicU64 = AtomicU64::new(1);
        struct Guard<'a> {
            chat: &'a ChatStateHandle,
            token: u64,
            cleared: bool,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if !self.cleared {
                    // Cancellation may drop the future even before the begin receipt.
                    let _ = self.chat.cmd_tx.send(ChatCommand::ToolWait {
                        token: self.token,
                        start: None,
                        reply: oneshot::channel().0,
                    });
                }
            }
        }
        let token = NEXT_WAIT.fetch_add(1, Ordering::Relaxed);
        let mut guard = Guard {
            chat: self,
            token,
            cleared: false,
        };
        let update = |start| async move {
            let (reply, rx) = oneshot::channel();
            self.cmd_tx
                .send(ChatCommand::ToolWait {
                    token,
                    start,
                    reply,
                })
                .map_err(|_| ChatError::ActorClosed)?;
            rx.await.map_err(|_| ChatError::ActorClosed)?
        };
        let call = crate::tool_wait::WaitCall {
            id: call_id.to_owned(),
            stream: self.streamed_tool_ids.clone(),
        };
        if let Err(error) = update(Some((call, reliable, phase))).await {
            // An optional hint may fail to persist, but a paused or failed
            // writer must not admit a new interaction.
            if !matches!(error, ChatError::Io(_)) {
                return Err(error);
            }
            tracing::warn!(%error, "could not record pending tool interaction");
        }
        let output = interaction.await;
        if let Err(error) = update(None).await {
            if authorizes(&output) {
                return Err(error);
            }
            tracing::warn!(%error, "could not clear pending interaction metadata");
        }
        guard.cleared = true;
        Ok(output)
    }

    pub async fn replay_allocation_bound(&self, limit: usize) -> ChatResult<usize> {
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ReplayAllocationBound { limit, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        receipt.await.map_err(|_| ChatError::ActorClosed)
    }
    pub async fn client_message_sequence(&self) -> ChatResult<u64> {
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ClientSequence { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        receipt.await.map_err(|_| ChatError::ActorClosed)
    }
    /// The writer serializes the copy with every history mutation and keeps its lease.
    pub async fn fork_session(
        &self,
        transactions: crate::SessionTransactions,
        target: crate::SessionDescriptor,
    ) -> ChatResult<crate::ForkedSession> {
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ForkSession {
                children: protocol::ForkTree::default(),
                transactions,
                target,
                creation_source: None,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        receipt.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn freeze_for_fork(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> ChatResult<protocol::FrozenHistory> {
        let (hold, release) = oneshot::channel();
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::FreezeForFork {
                budget,
                release,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        let (items, raw_lines, content) = receipt.await.map_err(|_| ChatError::ActorClosed)??;
        Ok(protocol::FrozenHistory {
            path: self.path.clone(),
            items,
            raw_lines,
            hold: Box::new((hold, content)),
        })
    }
    pub async fn fork_with_children(
        &self,
        transactions: crate::SessionTransactions,
        target: crate::SessionDescriptor,
        children: protocol::ForkTree,
    ) -> ChatResult<crate::ForkedSession> {
        self.fork_with_children_with_source(transactions, target, children, None)
            .await
    }

    pub async fn fork_with_children_with_source(
        &self,
        transactions: crate::SessionTransactions,
        target: crate::SessionDescriptor,
        children: protocol::ForkTree,
        creation_source: Option<protocol::SessionCreationSource>,
    ) -> ChatResult<crate::ForkedSession> {
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ForkSession {
                transactions,
                target,
                children,
                creation_source,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        receipt.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn prepare_delete(&self) -> ChatResult<crate::DeleteGuard> {
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PrepareDelete { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        receipt.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Stop the owned writer, join its thread, then release its history lease.
    /// Existing handle clones become read/write closed rather than keeping an
    /// invisible writer alive after the shell actor has stopped.
    pub async fn shutdown_history(&self) -> ChatResult<()> {
        let _close = match &self.supervisor {
            Some(supervisor) => Some(supervisor.close_gate.lock().await),
            None => None,
        };
        let (reply, receipt) = oneshot::channel();
        if self.cmd_tx.send(ChatCommand::CloseWriter { reply }).is_ok() {
            receipt.await.map_err(|_| ChatError::ActorClosed)??;
        }
        if let Some(supervisor) = &self.supervisor {
            let supervisor = Arc::clone(supervisor);
            tokio::task::spawn_blocking(move || supervisor.join_and_release())
                .await
                .map_err(|_| ChatError::PersistenceFailed("history writer join failed".into()))??;
        }
        Ok(())
    }

    pub async fn spawn(path: PathBuf, initial_system: String) -> ChatResult<Self> {
        Self::spawn_with_environment(path, initial_system, None).await
    }

    pub async fn spawn_with_environment(
        path: PathBuf,
        initial_system: String,
        environment: Option<String>,
    ) -> ChatResult<Self> {
        Self::spawn_with_environment_budget(path, initial_system, environment, None).await
    }

    pub async fn spawn_with_environment_budget(
        path: PathBuf,
        initial_system: String,
        environment: Option<String>,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        Self::spawn_with_environment_budget_and_source(
            path,
            initial_system,
            environment,
            budget,
            None,
        )
        .await
    }

    pub async fn spawn_with_environment_budget_and_source(
        path: PathBuf,
        initial_system: String,
        environment: Option<String>,
        budget: Option<Arc<protocol::ContentBudget>>,
        creation_source: Option<protocol::SessionCreationSource>,
    ) -> ChatResult<Self> {
        let io_budget = persist::HistoryIoFunding::new(budget.clone());
        let bootstrap_workspace = budget
            .as_ref()
            .and_then(protocol::capture_content_workspace);
        // Cancellation drops only the waiter. The blocking owner retains the
        // inputs, file and lease through handoff, or drops the returned handle
        // on this IO lane when its receiver is gone.
        tokio::task::spawn_blocking(move || {
            protocol::with_content_workspace_sync(bootstrap_workspace.as_ref(), || {
                persist::on_history_io_lane(io_budget, || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    runtime.block_on(async move {
                        let lease = SessionWriteLease::acquire(&path)?;
                        persist::recover_history_stage(&path)?;
                        crate::session_transactions::check_session_admission(&path)?;
                        let mut file = persist::open_private_create(&path).await?;
                        persist::write_file_header(&mut file, persist::ROUTE_FREE_SCHEMA_VERSION)
                            .await?;
                        let system = ConversationItem::system(initial_system);
                        persist::write_file_item(&path, &mut file, &system, false).await?;
                        let mut items = vec![system];
                        if let Some(environment) = environment {
                            protocol::apply_environment_context(&mut items, environment.clone());
                            persist::write_file_item(&path, &mut file, &items[1], false).await?;
                            crate::catalog::backfill_manifest_on_open(
                                &path,
                                Some(&environment),
                                &items,
                            )?;
                        }
                        if let Some(source) = creation_source {
                            let meta = ConversationItem::SessionMeta(protocol::SessionMetaItem {
                                title: None,
                                manual: false,
                                creation_source: Some(source),
                            });
                            persist::write_file_item(&path, &mut file, &meta, false).await?;
                            items.push(meta);
                        }
                        crate::lease::pause_history_bootstrap(&path);
                        let persistence = actor::ChatPersistence::File {
                            path: path.clone(),
                            writer: file,
                            format: persist::PersistenceFormat::from_schema_version(
                                persist::ROUTE_FREE_SCHEMA_VERSION,
                            ),
                            version_floor: persist::ROUTE_FREE_SCHEMA_VERSION,
                            watermark: None,
                            prepend_record_separator: false,
                            skipped_raw_lines: Vec::new(),
                        };
                        Self::start(
                            path.clone(),
                            Some(path),
                            persistence,
                            items,
                            Vec::new(),
                            Vec::new(),
                            TokenLedger::default(),
                            1,
                            0,
                            NoticeBook::default(),
                            CacheLineage::default(),
                            Some(lease),
                            budget,
                        )
                        .await
                    })
                })
            })
        })
        .await
        .map_err(|error| ChatError::PersistenceFailed(error.to_string()))?
    }

    pub async fn spawn_forked(path: PathBuf, items: Vec<ConversationItem>) -> ChatResult<Self> {
        Self::spawn_forked_with_identities(path, items, crate::ForkToolHistory::default()).await
    }

    pub async fn spawn_forked_with_identities(
        path: PathBuf,
        items: Vec<ConversationItem>,
        history: crate::ForkToolHistory,
    ) -> ChatResult<Self> {
        let io_budget = persist::HistoryIoFunding::new(None);
        tokio::task::spawn_blocking(move || {
            persist::on_history_io_lane(io_budget, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async move {
                    let lease = SessionWriteLease::acquire(&path)?;
                    persist::recover_history_stage(&path)?;
                    crate::session_transactions::check_session_admission(&path)?;
                    let version = if history.is_v4 {
                        persist::JSONL_SCHEMA_VERSION
                    } else {
                        persist::jsonl_header_for_items(&items)
                    };
                    let ids = history.materialize(
                        &items,
                        path.file_stem().and_then(|s| s.to_str()).unwrap_or("child"),
                        version >= persist::JSONL_SCHEMA_VERSION,
                    )?;
                    persist::write_jsonl_file_atomic_keeping_raw_v4(
                        &path,
                        &items,
                        &[],
                        persist::V4WriteView {
                            version_floor: version,
                            watermark: ids.watermark.as_ref(),
                            tool_batches: &ids.batches,
                            tool_result_bindings: &ids.bindings,
                        },
                    )
                    .await?;
                    let file = persist::open_private_append(&path).await?;
                    let format = persist::PersistenceFormat::from_schema_version(version);
                    let persistence = actor::ChatPersistence::File {
                        path: path.clone(),
                        writer: file,
                        format,
                        version_floor: version,
                        watermark: ids.watermark,
                        prepend_record_separator: false,
                        skipped_raw_lines: Vec::new(),
                    };
                    let next_prompt_index = crate::rewind::next_index_from_items(&items).max(1);
                    let mut meta = usage::SessionMeta::new(
                        next_prompt_index,
                        items.len() as u64,
                        TokenLedger::default(),
                    );
                    meta.reset_for_history_fork(&items);
                    if !meta.notice_receipts.is_empty() {
                        usage::write_meta_atomic(&usage::meta_path_for(&path), &meta)?;
                    }
                    let (notices, _) = usage::reconcile_notice_keys(&meta, &items);
                    Self::start(
                        path.clone(),
                        Some(path),
                        persistence,
                        items,
                        ids.batches,
                        ids.bindings,
                        TokenLedger::default(),
                        next_prompt_index,
                        0,
                        notices,
                        CacheLineage::default(),
                        Some(lease),
                        None,
                    )
                    .await
                })
            })
        })
        .await
        .map_err(|error| ChatError::PersistenceFailed(error.to_string()))?
    }

    pub async fn load(path: PathBuf, current_system: String) -> ChatResult<Self> {
        Self::load_with_environment(path, current_system, None).await
    }

    pub async fn load_with_environment(
        path: PathBuf,
        current_system: String,
        environment: Option<String>,
    ) -> ChatResult<Self> {
        Self::load_with_environment_budget(path, current_system, environment, None).await
    }

    pub async fn load_with_environment_budget(
        path: PathBuf,
        current_system: String,
        environment: Option<String>,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        let io_budget = persist::HistoryIoFunding::new(budget.clone());
        let bootstrap_workspace = budget
            .as_ref()
            .and_then(protocol::capture_content_workspace);
        // Cancellation drops only the waiter. The blocking owner retains the
        // inputs, file and lease through handoff, or drops the returned handle
        // on this IO lane when its receiver is gone.
        tokio::task::spawn_blocking(move || {
            protocol::with_content_workspace_sync(bootstrap_workspace.as_ref(), || {
                persist::on_history_io_lane(io_budget, || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    runtime.block_on(async move {
                        let lease = SessionWriteLease::acquire(&path)?;
                        persist::recover_history_stage(&path)?;
                        crate::session_transactions::check_session_admission(&path)?;
                        crate::rewind::recover_incomplete_rewind(&path).await?;
                        #[cfg(unix)]
                        crate::images::retry_rejected_images(&path)?;
                        let transcript = persist::read_history_for_append(&path)?;
                        let mut items = transcript.items;
                        let mut watermark = transcript.watermark;
                        let mut tool_batches = transcript.tool_batches;
                        let mut tool_result_bindings = transcript.tool_result_bindings;
                        let version = transcript.version;
                        let version_floor = version.max(persist::ROUTE_FREE_SCHEMA_VERSION);
                        crate::client_content::verify_and_sweep(
                            &path,
                            &items,
                            transcript.has_malformed_rows,
                        )?;
                        #[cfg(unix)]
                        crate::images::recover_staged_images(
                            &path,
                            &items,
                            transcript.has_malformed_rows,
                        )?;
                        // Match the exact on-disk occurrence before replacing the system
                        // or environment prefix, which can shift assistant indices.
                        let meta = usage::read_meta(&usage::meta_path_for(&path));
                        let waits = meta
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .filter(|m| {
                                m.schema_version == persist::META_SCHEMA_VERSION
                                    && m.jsonl_item_count <= items.len() as u64
                            })
                            .map(|m| &m.tool_waits);
                        let repaired = persist::fill_missing_tool_results_with_identities(
                            &mut items,
                            &mut tool_batches,
                            &mut tool_result_bindings,
                            waits,
                        );
                        let had_system = items
                            .iter()
                            .any(|item| matches!(item, ConversationItem::System(_)));
                        let system_changed =
                            persist::apply_current_system(&mut items, current_system);
                        if system_changed && !had_system {
                            tool_batches.insert(0, None);
                            tool_result_bindings.insert(0, None);
                        }
                        let env_changed = match environment {
                            Some(environment) => {
                                let old_env = items
                                    .iter()
                                    .position(ConversationItem::is_environment_context);
                                let changed =
                                    protocol::apply_environment_context(&mut items, environment);
                                if changed {
                                    if let Some(old_idx) = old_env {
                                        tool_batches.remove(old_idx);
                                        tool_result_bindings.remove(old_idx);
                                    }
                                    if let Some(new_idx) = items
                                        .iter()
                                        .position(ConversationItem::is_environment_context)
                                    {
                                        tool_batches.insert(new_idx, None);
                                        tool_result_bindings.insert(new_idx, None);
                                    }
                                }
                                changed
                            }
                            None => false,
                        };
                        let (ledger, meta_next, mut history_epoch, notices, cache_lineage) =
                            load_validated_ledger(&path, meta, &items);
                        if let Some(wm) = watermark.as_mut() {
                            history_epoch = history_epoch.max(wm.history_epoch);
                            wm.history_epoch = history_epoch;
                        }
                        // A skipped terminated line may be the only copy of a content reference.
                        // Keep those raw bytes across a repair rewrite; without them, do not rewrite.
                        let keep_skipped = transcript.skipped_terminated_line;
                        let rewrite_items = (system_changed || env_changed || repaired > 0)
                            && (!keep_skipped || !transcript.skipped_raw_lines.is_empty());
                        let source_tail = transcript.malformed_tail;
                        let v4_view = persist::V4WriteView {
                            version_floor,
                            watermark: watermark.as_ref(),
                            tool_batches: &tool_batches,
                            tool_result_bindings: &tool_result_bindings,
                        };
                        let effective_version = v4_view.effective_version(&items);
                        let (file, format) = if rewrite_items {
                            let rewritten = if let Some(span) = source_tail {
                                let source =
                                    persist::open_private_append_with_tail(&path, Some(span))
                                        .await?;
                                let (opened, span) =
                                    persist::write_jsonl_file_atomic_keeping_raw_and_tail_if_v4(
                                        &path,
                                        &items,
                                        &transcript.skipped_raw_lines,
                                        Some((&source, span)),
                                        None,
                                        None,
                                        None,
                                        Some(v4_view),
                                    )
                                    .await?;
                                match opened {
                                    Some(file) => file,
                                    None => {
                                        persist::open_private_append_with_tail(&path, span).await?
                                    }
                                }
                            } else if keep_skipped {
                                persist::rewrite_jsonl_keeping_raw_v4(
                                    &path,
                                    &items,
                                    &transcript.skipped_raw_lines,
                                    v4_view,
                                )
                                .await?
                            } else {
                                persist::rewrite_jsonl_v4(&path, &items, v4_view).await?
                            };
                            (
                                rewritten,
                                persist::PersistenceFormat::from_schema_version(effective_version),
                            )
                        } else {
                            (
                                persist::open_private_append_with_tail(&path, source_tail).await?,
                                persist::PersistenceFormat::from_schema_version(version),
                            )
                        };
                        let next_prompt_index = reconcile_prompt_index(
                            &path,
                            &items,
                            &ledger,
                            meta_next,
                            history_epoch,
                            &notices,
                            &cache_lineage,
                        )
                        .await?;
                        crate::catalog::backfill_manifest_on_open(&path, None, &items)?;
                        crate::lease::pause_history_bootstrap(&path);
                        let persistence = actor::ChatPersistence::File {
                            path: path.clone(),
                            writer: file,
                            format,
                            version_floor,
                            watermark,
                            prepend_record_separator: !rewrite_items
                                && (transcript.separate_next_record || source_tail.is_some()),
                            skipped_raw_lines: if rewrite_items
                                && effective_version == persist::JSONL_SCHEMA_VERSION
                            {
                                Vec::new()
                            } else {
                                transcript.skipped_raw_lines
                            },
                        };
                        Self::start(
                            path.clone(),
                            Some(path),
                            persistence,
                            items,
                            tool_batches,
                            tool_result_bindings,
                            ledger,
                            next_prompt_index,
                            history_epoch,
                            notices,
                            cache_lineage,
                            Some(lease),
                            budget,
                        )
                        .await
                    })
                })
            })
        })
        .await
        .map_err(|error| ChatError::PersistenceFailed(error.to_string()))?
    }

    /// Inject a custom writer (tests: fail-after-N / in-memory). Production uses [`Self::spawn`].
    pub async fn spawn_with_writer<W>(
        path: PathBuf,
        mut writer: W,
        initial_system: String,
    ) -> ChatResult<Self>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let system = ConversationItem::system(initial_system);
        persist::write_item(&mut writer, &system).await?;
        Self::start(
            path,
            None,
            actor::ChatPersistence::Injected(Box::new(writer)),
            vec![system],
            Vec::new(),
            Vec::new(),
            TokenLedger::default(),
            1,
            0,
            NoticeBook::default(),
            CacheLineage::default(),
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start(
        path: PathBuf,
        persistent_path: Option<PathBuf>,
        persistence: actor::ChatPersistence,
        items: Vec<ConversationItem>,
        tool_batches: Vec<Option<crate::ToolBatchRecord>>,
        tool_result_bindings: Vec<Option<crate::ToolResultBinding>>,
        ledger: TokenLedger,
        next_prompt_index: u64,
        history_epoch: u64,
        mut notices: NoticeBook,
        cache_lineage: CacheLineage,
        lease: Option<SessionWriteLease>,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        // Reuse the handle's actual ledger slot in every descriptor and temp
        // writer. Late binding updates this same owner, not a startup snapshot.
        let io_funding = match &persistence {
            actor::ChatPersistence::File { writer, .. } => {
                writer.history_budget().map(Some).ok_or_else(|| {
                    ChatError::PersistenceFailed("file writer missing its owned IO lane".into())
                })?
            }
            actor::ChatPersistence::Injected(_) | actor::ChatPersistence::Poisoned { .. } => None,
        };
        let budget_slot = io_funding
            .as_ref()
            .map(|funding| Arc::clone(&funding.budget))
            .unwrap_or_else(|| Arc::new(Mutex::new(budget.clone())));
        // Initial DTO and sidecar decode allocations precede this admission;
        // decoder preflight remains a separate explicitly tracked boundary.
        let items = crate::history_items::HistoryItems::adopt_with_identities(
            items,
            tool_batches,
            tool_result_bindings,
            budget.as_ref(),
        )?;
        let archive = persistent_path
            .as_deref()
            .map(persist::load_rewind_history_transcript)
            .transpose();
        let archive_failed = archive.is_err();
        let rewind = archive.ok().flatten().flatten();
        let archive_failed = archive_failed
            || rewind
                .as_ref()
                .is_some_and(|r| r.skipped_terminated_line || r.malformed_tail.is_some());
        let legacy_archive = !archive_failed
            && rewind
                .as_ref()
                .is_some_and(|r| r.version < persist::JSONL_SCHEMA_VERSION);
        let rewind_history = match rewind {
            Some(r) => crate::history_items::HistoryItems::adopt_with_identities(
                r.items,
                r.tool_batches,
                r.tool_result_bindings,
                budget.as_ref(),
            )?,
            None => crate::history_items::HistoryItems::adopt(Vec::new(), budget.as_ref())?,
        };
        if let Some(session) = persistent_path.as_deref() {
            let mut changed = crate::session_transactions::migrate_fork_notices(
                session,
                &items,
                &rewind_history,
                &mut notices,
                budget.clone(),
            )?;
            changed |= notices.drop_inherited_claims();
            changed |= notices.repair_bg_memberships(&rewind_history, &items);
            if changed {
                // Publish under the writer lease before exposing the mailbox.
                let meta =
                    usage::SessionMeta::new(next_prompt_index, items.len() as u64, ledger.clone())
                        .with_book(history_epoch, &notices)
                        .with_cache_lineage(cache_lineage.clone());
                usage::write_meta_atomic(&usage::meta_path_for(session), &meta)?;
            }
        }
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let state = actor::WriterInitialState {
            archive_failed,
            legacy_archive,
            items,
            rewind_history,
            ledger,
            next_prompt_index,
            history_epoch,
            notices,
            cache_lineage,
        };
        let supervisor = match lease {
            Some(lease) => Some(actor::spawn_supervised(lease, persistence, state, cmd_rx).await?),
            None => {
                tokio::spawn(actor::run(None, persistence, state, cmd_rx));
                None
            }
        };
        Ok(Self {
            #[cfg(any(test, feature = "test-support"))]
            observation_gate: Arc::default(),
            streamed_tool_ids: None,
            task_delivery: Arc::default(),
            cmd_tx,
            path,
            persistent_path,
            image_slot: Arc::new(Mutex::new(None)),
            budget: budget_slot,
            io_funding,
            supervisor,
        })
    }

    pub async fn push_user_message(&self, text: String) -> ChatResult<()> {
        self.push(ConversationItem::user(text)).await
    }

    pub async fn push_indexed_user_message(&self, text: String, index: u64) -> ChatResult<()> {
        self.push(ConversationItem::indexed_user(text, index)).await
    }

    pub async fn push_system_reminder(&self, text: String) -> ChatResult<()> {
        self.push(ConversationItem::system_reminder(text)).await
    }

    fn bind_native_budget(&self, budget: &Arc<protocol::ContentBudget>) -> ChatResult<()> {
        if let Some(funding) = &self.io_funding {
            return funding.bind(budget);
        }
        let mut current = self.budget.lock().expect("history budget");
        if let Some(current) = current.as_ref() {
            if !Arc::ptr_eq(current, budget) {
                return Err(ChatError::ContentBudgetExceeded);
            }
        } else {
            *current = Some(budget.clone());
        }
        Ok(())
    }

    pub fn prepare_native_assistant(
        &self,
        text: &str,
        budget: &Arc<protocol::ContentBudget>,
    ) -> ChatResult<crate::NativeAppendRequest> {
        if self.persistent_path.is_none() {
            return Err(ChatError::AtomicBatchUnsupported);
        }
        self.bind_native_budget(budget)?;
        crate::NativeAppendRequest::prepare(self.cmd_tx.clone(), text, budget, None)
    }

    pub fn prepare_native_assistant_display(
        &self,
        text: &str,
        display: &protocol::NativeAssistantDisplay,
        budget: &Arc<protocol::ContentBudget>,
    ) -> ChatResult<crate::NativeAppendRequest> {
        if self.persistent_path.is_none() {
            return Err(ChatError::AtomicBatchUnsupported);
        }
        self.bind_native_budget(budget)?;
        crate::NativeAppendRequest::prepare(self.cmd_tx.clone(), text, budget, Some(display))
    }

    pub async fn push_item(&self, item: ConversationItem) -> ChatResult<()> {
        self.push(item).await
    }

    pub async fn auto_title_context(
        &self,
        max_messages: usize,
    ) -> ChatResult<Option<crate::AutoTitleContext>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AutoTitleContext {
                max_messages,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn push_auto_title_if_unset(
        &self,
        title: String,
        expected_meta_count: usize,
        expected_history_epoch: u64,
    ) -> ChatResult<bool> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PushAutoTitleIfUnset {
                title,
                expected_meta_count,
                expected_history_epoch,
                reply: reply_tx,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        reply_rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Persist one client user item, then return its receipt.
    ///
    /// `prepared` stays armed until this call proves the user row was not
    /// committed. A successful receipt disarms it. An uncertain sync or
    /// receipt keeps the sidecar.
    pub async fn append_client_user(
        &self,
        item: UserItem,
        prepared: PreparedContent,
        meta: ClientMessageMeta,
    ) -> Result<PromptAccepted, PromptInsertError> {
        let budget = prepared.content_budget().or_else(|| {
            self.budget
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        });
        let allocation_hold = match budget {
            Some(budget) => match budget.try_reserve(0, std::mem::size_of::<UserItem>()) {
                Ok(hold) => Some(hold),
                Err(_) => return Err(crate::client_content::reject_uncommitted(prepared)),
            },
            None => None,
        };
        let (reply, rx) = oneshot::channel();
        if let Err(error) = self.cmd_tx.send(ChatCommand::AppendClientUser {
            item: Box::new(item),
            allocation_hold,
            prepared,
            meta,
            reply,
        }) {
            let tokio::sync::mpsc::error::SendError(command) = error;
            let ChatCommand::AppendClientUser {
                item,
                allocation_hold,
                prepared,
                ..
            } = command
            else {
                return Err(PromptInsertError::CommitUnknown);
            };
            drop(item);
            drop(allocation_hold);
            return Err(crate::client_content::reject_uncommitted(prepared));
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(PromptInsertError::CommitUnknown),
        }
    }

    /// The user row is already durable and the caller did not observe the receipt.
    pub async fn seal_uncertain_receipt(&self) -> Result<(), PromptInsertError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::SealUncertainReceipt { reply })
            .map_err(|_| PromptInsertError::CommitUnknown)?;
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(PromptInsertError::CommitUnknown),
        }
    }

    /// Append one route through the open writer. v1/v2 files are rewritten to header 3
    /// and reopened so later appends do not keep the pre-rename inode.
    pub async fn append_route(&self, item: RouteItem) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AppendRoute { item, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn push_items_batch(&self, items: Vec<ConversationItem>) -> ChatResult<()> {
        self.push_items_batch_with_steer_reads(items, Vec::new())
            .await
    }

    pub async fn push_items_batch_with_steer_reads(
        &self,
        items: Vec<ConversationItem>,
        steer_reads: Vec<crate::AttachedFileRead>,
    ) -> ChatResult<()> {
        self.push_batch(items, steer_reads, None).await
    }

    /// Recheck steer admission on the writer immediately before publishing the
    /// replacement. Once renamed, the batch must be acknowledged as persisted.
    pub async fn push_steer_if(
        &self,
        items: Vec<ConversationItem>,
        steer_reads: Vec<crate::AttachedFileRead>,
        admit: impl Fn() -> bool + Send + Sync + 'static,
    ) -> ChatResult<()> {
        let commit: crate::commands::HistoryCommit = Box::new(move |from, to| {
            if !admit() {
                return Err(ChatError::PreconditionRejected);
            }
            std::fs::rename(from, to)?;
            Ok(())
        });
        self.push_batch(items, steer_reads, Some(commit)).await
    }

    async fn push_batch(
        &self,
        items: Vec<ConversationItem>,
        steer_reads: Vec<crate::AttachedFileRead>,
        commit: Option<crate::commands::HistoryCommit>,
    ) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PushBatch {
                commit,
                items,
                steer_reads,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn push_assistant(&self, item: AssistantItem) -> ChatResult<()> {
        self.push(ConversationItem::Assistant(item)).await
    }

    pub async fn push_tool_result(&self, item: ToolResultItem) -> ChatResult<()> {
        self.push_tool_result_with_binding(item, None).await
    }

    pub async fn push_tool_result_with_binding(
        &self,
        item: ToolResultItem,
        binding: Option<crate::ToolResultBinding>,
    ) -> ChatResult<()> {
        self.push_tool_result_marked(item, binding, false).await
    }

    pub async fn push_tool_result_marked(
        &self,
        item: ToolResultItem,
        binding: Option<crate::ToolResultBinding>,
        mark_live: bool,
    ) -> ChatResult<()> {
        self.push_tool_result_with_visibility(item, binding, mark_live)
            .await
            .map(|_| ())
    }

    /// Commits the result and reports whether its row belongs to model-visible history.
    pub async fn push_tool_result_with_visibility(
        &self,
        item: ToolResultItem,
        binding: Option<crate::ToolResultBinding>,
        mark_live: bool,
    ) -> ChatResult<bool> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PushToolResultWithBinding {
                mark_live,
                item,
                binding,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Record the settled user turn alongside its existing execution ID association.
    pub async fn record_turn_outcome(
        &self,
        prompt_id: &str,
        outcome: crate::LastTurn,
    ) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::RecordTurnOutcome {
                prompt_id: prompt_id.to_owned(),
                outcome,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn associate_prompt_id(&self, prompt_id: &str, prompt_index: u64) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AssociatePrompt {
                prompt_id: prompt_id.to_string(),
                prompt_index,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Resolve an execution ID only against the requested history generation.
    pub async fn prompt_index_for_turn(
        &self,
        prompt_id: &str,
        epoch: u64,
    ) -> ChatResult<Option<u64>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PromptIndexForTurn {
                prompt_id: prompt_id.to_string(),
                epoch,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Keep the turn on screen and in replay, but drop it from the next model
    /// context and from estimates.
    pub async fn exclude_turn_from_model_context(&self, prompt_id: &str) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ExcludeTurn {
                prompt_id: prompt_id.to_string(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Atomically consume pending questions and return the committed new epoch.
    pub async fn consume_waiting_questions(&self) -> ChatResult<Option<u64>> {
        self.consume_waiting_questions_guarded(None, None, None)
            .await
    }

    /// Check an idempotent precondition before and immediately after the
    /// pre-commit pause. A rejected condition leaves history and writer usable.
    pub async fn consume_waiting_questions_if<F>(&self, precondition: F) -> ChatResult<Option<u64>>
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        let check: std::sync::Arc<dyn Fn() -> bool + Send + Sync> =
            std::sync::Arc::new(precondition);
        self.consume_waiting_questions_guarded(Some(check.clone()), Some(check), None)
            .await
    }

    /// Claim the caller's turn authority after the last precondition check and
    /// before the atomic rewrite. The caller must retain and use that exact
    /// claim if the rewrite commits, and discard it if this operation fails.
    pub async fn consume_waiting_questions_with_admission<F, G, H>(
        &self,
        precondition: F,
        admit: G,
        commit: H,
    ) -> ChatResult<Option<u64>>
    where
        F: Fn() -> bool + Send + Sync + 'static,
        G: Fn() -> bool + Send + Sync + 'static,
        H: Fn(&std::path::Path, &std::path::Path) -> ChatResult<()> + Send + Sync + 'static,
    {
        self.consume_waiting_questions_guarded(
            Some(std::sync::Arc::new(precondition)),
            Some(std::sync::Arc::new(admit)),
            Some(Box::new(commit)),
        )
        .await
    }

    async fn consume_waiting_questions_guarded(
        &self,
        precondition: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
        admit: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
        commit: Option<crate::commands::HistoryCommit>,
    ) -> ChatResult<Option<u64>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ConsumeWaitingQuestions {
                precondition,
                admit,
                commit,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn history_epoch(&self) -> ChatResult<u64> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::HistoryEpoch { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn model_context_items(&self) -> ChatResult<crate::HistorySnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ModelContextItems { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Obtain an exact usage snapshot before deciding whether to append a
    /// route. The actor accepts the decision only within the stage's lifetime.
    pub async fn prepare_route_usage(
        &self,
        item: Option<RouteItem>,
    ) -> ChatResult<RouteUsageAdmission> {
        let (accept, decision) = oneshot::channel();
        let (snapshot, values) = oneshot::channel();
        let (committed, result) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PrepareRouteUsage {
                item,
                decision,
                snapshot,
                committed,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        let (context, ledger) = values.await.map_err(|_| ChatError::ActorClosed)??;
        Ok(RouteUsageAdmission {
            context,
            ledger,
            accept,
            result,
        })
    }

    /// Read the projected request rows and matching usage ledger in one actor turn.
    /// Use `model_context_items` for unshortened visible history.
    pub async fn model_context_usage_snapshot(
        &self,
    ) -> ChatResult<(crate::HistorySnapshot, TokenLedger)> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ModelContextAndUsage { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Prompt indexes excluded from the next model context and from compaction input.
    pub async fn excluded_prompt_indexes(&self) -> ChatResult<std::collections::BTreeSet<u64>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ExcludedPromptIndexes { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Install a verified, request-only projection without editing the JSONL.
    pub async fn bind_fork_boundary(&self, original: String, projected: String) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::BindForkBoundary {
                boundary: crate::compact::ForkBoundary {
                    original,
                    projected,
                },
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn build_request(
        &self,
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
    ) -> ChatResult<ChatRequest> {
        self.build_request_with_extension_context(tools, provider_scope, String::new())
            .await
    }

    pub async fn build_request_with_extension_context(
        &self,
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
        extension_context: String,
    ) -> ChatResult<ChatRequest> {
        self.build_request_with_extension_context_budget(
            tools,
            provider_scope,
            extension_context,
            None,
        )
        .await
    }

    /// Bind a late reliable caller before the actor's first independent request
    /// copy. Earlier legacy history/input production is not retroactive admission.
    pub async fn build_request_with_extension_context_budget(
        &self,
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
        extension_context: String,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> ChatResult<ChatRequest> {
        if let Some(budget) = budget.as_ref() {
            self.bind_native_budget(budget)?;
        }
        let budget = self.budget.lock().expect("history budget").clone();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::BuildRequest {
                tools,
                provider_scope,
                extension_context,
                budget,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn items(&self) -> ChatResult<crate::HistorySnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Items { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Paid immutable snapshot; Clone shares its actual allocation.
    pub async fn items_owned(&self) -> ChatResult<crate::HistorySnapshot> {
        self.items().await
    }

    pub async fn task_history(
        &self,
    ) -> ChatResult<(crate::HistorySnapshot, crate::usage::ObservationBook)> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::TaskHistory { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn rewind_history(&self) -> ChatResult<crate::HistorySnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::RewindHistory { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Current working history and its same-view exclusion boundary. Archive rows
    /// belong to the rewind UI and are never part of this bundle.
    pub async fn working_replay_bundle(
        &self,
        visible_only: bool,
    ) -> ChatResult<(crate::ReplayHistoryBundle, std::collections::BTreeSet<u64>)> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::WorkingReplayBundle {
                visible_only,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Archived rows can identify earlier versions but never grant visible coverage.
    pub async fn archived_replay_bundle(&self) -> ChatResult<Option<crate::ReplayHistoryBundle>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ArchivedReplayBundle { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn replay_history_bundle(&self) -> ChatResult<crate::ReplayHistoryBundle> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ReplayHistoryBundle { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn capture_rewind_history(&self, live: &[ConversationItem]) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::CaptureRewindHistory {
                live: live.to_vec(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn delete(&self) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Delete { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn replace_items(
        &self,
        items: impl Into<crate::HistoryReplacement>,
    ) -> ChatResult<()> {
        let budget = self.budget.lock().expect("history budget").clone();
        let items = items.into().admit(budget.as_ref())?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Replace { items, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn update_system_prompt(&self, system_prompt: String) -> ChatResult<bool> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::UpdateSystemPrompt {
                system_prompt,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Update the context baseline for the current history.
    pub async fn record_usage(&self, usage: Option<TokenUsage>) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::RecordUsage {
                usage: usage.unwrap_or_default(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn gate_next_observation(&self) -> oneshot::Sender<bool> {
        let (release, gate) = oneshot::channel();
        *self.observation_gate.lock().unwrap() = Some(gate);
        release
    }

    // Enqueue synchronously. Even a ready response must not overtake this command.
    pub fn record_observation(
        &self,
        batch: tools::ObservationBatch,
    ) -> impl std::future::Future<Output = ChatResult<tools::SubmissionAnchor>> + 'static {
        self.observation_command(batch, false)
    }

    pub fn lookup_observation(
        &self,
        batch: tools::ObservationBatch,
    ) -> impl std::future::Future<Output = ChatResult<tools::SubmissionAnchor>> + 'static {
        self.observation_command(batch, true)
    }

    fn observation_command(
        &self,
        batch: tools::ObservationBatch,
        lookup_only: bool,
    ) -> impl std::future::Future<Output = ChatResult<tools::SubmissionAnchor>> + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(ChatCommand::RecordObservation {
            batch,
            lookup_only,
            reply,
            #[cfg(any(test, feature = "test-support"))]
            gate: if lookup_only {
                None
            } else {
                self.observation_gate.lock().unwrap().take()
            },
        });
        async move { rx.await.map_err(|_| ChatError::ActorClosed)? }
    }

    /// Serialize competing terminal tool and notice writes through receipt settlement.
    pub async fn lock_task_delivery(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.task_delivery.lock().await
    }

    /// Read the committed sequence for this exact ordered batch, including compacted rows.
    pub async fn lookup_background_task_notice(
        &self,
        delivery_id: &str,
        task_ids: &[String],
    ) -> ChatResult<Option<u64>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::LookupBackgroundTaskNotice {
                delivery_id: delivery_id.to_owned(),
                task_ids: task_ids.to_vec(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn append_background_task_notice(
        &self,
        notice: BackgroundTaskNoticeDraft,
    ) -> ChatResult<BackgroundTaskNoticeReceipt> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AppendBackgroundTaskNotice { notice, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Query the exact durable version before retrying an uncertain write.
    pub async fn inspect_result(
        &self,
        draft: AgentMessageDraft,
    ) -> ChatResult<usage::ResultInspection> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::InspectResult {
                draft: Box::new(draft),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Return unobserved host reports in the recipient's history order.
    pub async fn pending_results(&self) -> ChatResult<Vec<protocol::AgentMessageItem>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PendingResults { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Retire protected bodies only for the versions actually submitted.
    pub async fn observe_results(&self, receipts: Vec<protocol::ResultReceipt>) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ObserveResults { receipts, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn append_agent_message(
        &self,
        message: AgentMessageDraft,
    ) -> ChatResult<AgentMessageReceipt> {
        self.append_agent_message_owned(message.into()).await
    }

    pub async fn append_agent_message_owned(
        &self,
        message: protocol::AgentMessagePayload,
    ) -> ChatResult<AgentMessageReceipt> {
        if let Some(content) = &message.content {
            if let Some(funding) = &self.io_funding {
                funding.bind_from(content.budget(), message.workspace.as_ref())?;
            } else {
                self.bind_native_budget(content.budget())?;
            }
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AppendAgentMessage { message, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn snapshot_for_compact(&self) -> ChatResult<CompactSnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::SnapshotForCompact { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn commit_compact(
        &self,
        snapshot: CompactSnapshot,
        candidate: Vec<ConversationItem>,
        budget: CompactCommitBudget,
    ) -> ChatResult<crate::CommittedCompaction> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::CommitCompact {
                snapshot,
                candidate,
                budget,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn commit_sample(
        &self,
        anchor: RequestAnchor,
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: &str,
    ) -> ChatResult<()> {
        self.commit_sample_with_batch(anchor, response_items, usage, extension_context, None, None)
            .await
            .map(|_| ())
    }

    pub async fn commit_sample_display(
        &self,
        anchor: RequestAnchor,
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: &str,
        display_content: Option<protocol::ContentReservation>,
    ) -> ChatResult<u64> {
        self.commit_sample_with_batch(
            anchor,
            response_items,
            usage,
            extension_context,
            display_content,
            None,
        )
        .await
        .map(|committed| committed.next_assistant_ordinal)
    }

    pub async fn commit_sample_with_batch(
        &self,
        anchor: RequestAnchor,
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: &str,
        display_content: Option<protocol::ContentReservation>,
        tool_batch_request: Option<crate::ToolBatchRequest>,
    ) -> ChatResult<crate::CommittedSample> {
        self.commit_sample_with_batch_policy(
            anchor,
            response_items,
            usage,
            extension_context,
            display_content,
            tool_batch_request.map(crate::SampleToolBatch::Required),
        )
        .await
    }

    pub async fn commit_sample_with_batch_policy(
        &self,
        anchor: RequestAnchor,
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: &str,
        display_content: Option<protocol::ContentReservation>,
        tool_batch_request: Option<crate::SampleToolBatch>,
    ) -> ChatResult<crate::CommittedSample> {
        self.commit_sample_with_overflow(
            anchor,
            response_items,
            usage,
            extension_context,
            display_content,
            tool_batch_request,
            None,
        )
        .await
    }

    /// Commit the signal and the sample atomically with the same usage anchor.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_sample_with_overflow(
        &self,
        anchor: RequestAnchor,
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: &str,
        display_content: Option<protocol::ContentReservation>,
        tool_batch_request: Option<crate::SampleToolBatch>,
        deferred_overflow: Option<crate::usage::DeferredOverflow>,
    ) -> ChatResult<crate::CommittedSample> {
        if let Some(content) = &display_content {
            self.bind_native_budget(content.budget())?;
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::CommitSample {
                deferred_overflow,
                display_content,
                anchor,
                response_items,
                usage,
                extension_context: extension_context.to_string(),
                tool_batch_request,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Roll back an idle prompt whose accept receiver closed during persistence.
    /// Refuses to overwrite a transcript that has advanced beyond that prompt.
    pub async fn discard_unaccepted_prompt(
        &self,
        prompt_index: u64,
        previous_items: impl Into<crate::HistoryReplacement>,
        previous_ledger: TokenLedger,
    ) -> ChatResult<()> {
        let budget = self.budget.lock().expect("history budget").clone();
        let previous_items = previous_items.into().admit(budget.as_ref())?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::DiscardUnacceptedPrompt {
                prompt_index,
                previous_items,
                previous_ledger,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Return the committed lineages for history forks.
    pub async fn cache_lineage(&self) -> ChatResult<CacheLineage> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::CacheLineage { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Install a new session's inherited lineages and optional in-memory candidate.
    pub async fn init_cache_lineage(
        &self,
        inherited: CacheLineage,
        candidate: Option<PendingTaskCacheKey>,
    ) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::InitCacheLineage {
                inherited,
                candidate,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Reattach a candidate retained for this session across a warm runtime reload.
    pub async fn attach_pending_task_cache_key(
        &self,
        candidate: PendingTaskCacheKey,
    ) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::AttachPendingTaskCacheKey { candidate, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    /// Resolve a raw lineage for this route, optionally committing a shared candidate.
    pub async fn resolve_cache_lineage(
        &self,
        shared: bool,
        promote: bool,
    ) -> ChatResult<Option<String>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ResolveCacheLineage {
                shared,
                promote,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn usage_snapshot(&self) -> ChatResult<TokenLedger> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::UsageSnapshot { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn reseed_after_compaction(&self, items: &[ConversationItem]) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ReseedAfterCompaction {
                items: items.to_vec(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn reseed_usage_for_rewind(&self, items: &[ConversationItem]) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ReseedForRewind {
                items: items.to_vec(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn reserve_prompt_index(&self) -> ChatResult<u64> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::ReservePromptIndex { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn prepare_rewind(
        &self,
        new_items: Vec<protocol::ConversationItem>,
        txn_id: String,
    ) -> ChatResult<ChatRewindGuard> {
        self.prepare_task_rewind(new_items, txn_id, vec![]).await
    }

    pub async fn prepare_task_rewind(
        &self,
        new_items: Vec<protocol::ConversationItem>,
        txn_id: String,
        task_origins: Vec<(String, String)>,
    ) -> ChatResult<ChatRewindGuard> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::PrepareRewind {
                task_origins,
                items: new_items,
                txn_id: txn_id.clone(),
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        let info = rx.await.map_err(|_| ChatError::ActorClosed)??;
        Ok(ChatRewindGuard {
            observations: info.observations,
            cmd_tx: self.cmd_tx.clone(),
            supervisor: self.supervisor.clone(),
            txn_id,
            conversation_tmp: info.conversation_tmp,
            meta_tmp: info.meta_tmp,
            history_tmp: info.history_tmp,
            finished: false,
        })
    }

    pub async fn restore_after_rewind_rollback(&self) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::RestoreAfterRewindRollback { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// File-backed session path. `None` for an injected writer, even when [`Self::path`] is set.
    pub fn persistent_path(&self) -> Option<PathBuf> {
        self.persistent_path.clone()
    }

    /// Lazily opens one store shared by cloned handles. A failed open is not cached.
    pub fn image_store(&self) -> Option<Arc<SessionImageStore>> {
        let path = self.persistent_path.as_ref()?;
        let mut slot = self
            .image_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(store) = slot.as_ref() {
            return Some(Arc::clone(store));
        }
        #[cfg(unix)]
        let store = SessionImageStore::open_for_writer(path, self.supervisor.as_ref()?);
        #[cfg(not(unix))]
        let store = SessionImageStore::open(path);
        match store {
            Ok(store) => {
                let store = Arc::new(store);
                *slot = Some(Arc::clone(&store));
                Some(store)
            }
            Err(_) => None,
        }
    }

    async fn push(&self, item: ConversationItem) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Push { item, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }
}

fn load_validated_ledger(
    path: &Path,
    saved: std::io::Result<Option<usage::SessionMeta>>,
    items: &[ConversationItem],
) -> (TokenLedger, u64, u64, NoticeBook, CacheLineage) {
    let fallback = || {
        let meta = usage::SessionMeta::new(1, items.len() as u64, TokenLedger::default());
        let (notices, _) = usage::reconcile_notice_keys(&meta, items);
        (
            TokenLedger::default(),
            1,
            0,
            notices,
            CacheLineage::default(),
        )
    };
    match saved {
        Ok(None) => {
            tracing::info!("session meta sidecar missing; using local token estimate");
            fallback()
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                "session meta sidecar unreadable; recomputing usage"
            );
            fallback()
        }
        Ok(Some(meta)) => {
            if meta.schema_version != persist::META_SCHEMA_VERSION {
                tracing::warn!(
                    schema_version = meta.schema_version,
                    expected = persist::META_SCHEMA_VERSION,
                    "unsupported session meta schema; recomputing usage"
                );
                return fallback();
            }
            let item_count = items.len() as u64;
            let (notices, invalidate) = usage::reconcile_notice_keys(&meta, items);
            let mut ledger = meta.usage;
            ledger.clear_incomplete_if_no_input_history();
            let boundary = crate::model_context::ModelContextBoundary::load(path);
            let indexes = boundary.applicable_indexes(items, meta.history_epoch);
            if meta.jsonl_item_count > item_count || ledger.usage_anchor_item_count > item_count {
                tracing::warn!(
                    meta_items = meta.jsonl_item_count,
                    anchor = ledger.usage_anchor_item_count,
                    jsonl_items = item_count,
                    "session meta item count or usage anchor is ahead of JSONL; discarding the context baseline"
                );
                ledger.clear_authoritative();
                ledger.estimate_at_last_response = usage::estimate_model_history(items, &indexes);
            } else {
                if invalidate {
                    ledger.clear_authoritative();
                }
                ledger.restore_against_items_excluding(items, &indexes);
            }
            (
                ledger,
                meta.next_prompt_index.max(1),
                meta.history_epoch,
                notices,
                meta.cache_lineage,
            )
        }
    }
}

async fn reconcile_prompt_index(
    path: &Path,
    items: &[ConversationItem],
    ledger: &TokenLedger,
    meta_next: u64,
    history_epoch: u64,
    notices: &usage::NoticeBook,
    cache_lineage: &CacheLineage,
) -> ChatResult<u64> {
    let jsonl_next = crate::rewind::next_index_from_items(items);
    let rewind_path = crate::rewind::rewind_points_path(path);
    let points = match crate::rewind::repair_points_for_indexed_users(
        &rewind_path,
        &crate::rewind::indexed_prompt_indices(items),
    )
    .await
    {
        Ok(points) => points,
        Err(error) => {
            tracing::error!(error = %error, "rewind point repair failed; session not usable");
            return Err(error.into());
        }
    };
    let rewind_next = crate::rewind::next_index_from_points(&points);
    let next = meta_next.max(jsonl_next).max(rewind_next).max(1);
    if next != meta_next {
        if let Err(error) = usage::write_meta_atomic(
            &usage::meta_path_for(path),
            &usage::SessionMeta::new(next, items.len() as u64, ledger.clone())
                .with_book(history_epoch, notices)
                .with_cache_lineage(cache_lineage.clone()),
        ) {
            tracing::warn!(error = %error, "failed to persist reconciled prompt index");
        }
    }
    Ok(next)
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use protocol::{
        ApiBackend, AssistantItem, ConversationItem, ProviderScope, TokenUsage, ToolResultItem,
        UsageCompleteness,
    };

    use super::ChatStateHandle;
    use crate::persist;
    use crate::usage::{self, SessionMeta, TokenLedger};

    #[tokio::test]
    async fn route_usage_vote_does_not_wait_for_result_poll() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        tokio::time::timeout(Duration::from_secs(5), async {
            let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            let row = protocol::RouteItem {
                provider: "route-fixture".into(),
                model: "next-model".into(),
                thinking: None,
            };
            let rejected = chat.prepare_route_usage(Some(row.clone())).await.unwrap();
            assert!(matches!(
                rejected.begin_commit(|| false),
                Err(crate::ChatError::PreconditionRejected)
            ));
            assert!(!chat
                .items()
                .await
                .unwrap()
                .iter()
                .any(|item| matches!(item, ConversationItem::Route(_))));

            let admitted = chat.prepare_route_usage(Some(row.clone())).await.unwrap();
            let result = admitted.begin_commit(|| true).expect("vote accepted");
            // The next mailbox snapshot cannot complete until the route
            // decision arrives, even while this caller leaves the ack unpolled.
            let items = chat.items().await.unwrap();
            assert!(items
                .iter()
                .any(|item| matches!(item, ConversationItem::Route(saved) if saved == &row)));
            result.await.unwrap().unwrap();
            let history = tokio::fs::read_to_string(&path).await.unwrap();
            assert!(
                history.contains("\"model\":\"next-model\""),
                "route history did not include the approved row"
            );
        })
        .await
        .expect("route vote fixture deadline");
    }

    #[tokio::test]
    async fn context_and_usage_separate_reads_can_observe_different_states() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("chat.jsonl"), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user("first"))
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(42))).await.unwrap();

        // An independent writer can run between the old two read commands.
        let old_context = chat.model_context_items().await.unwrap();
        chat.push_item(ConversationItem::user("second"))
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(84))).await.unwrap();
        let newer_ledger = chat.usage_snapshot().await.unwrap();
        assert_eq!(newer_ledger.authoritative_total, Some(84));
        assert_ne!(
            old_context.len() as u64,
            newer_ledger.usage_anchor_item_count
        );

        let (context, ledger) = chat.model_context_usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, Some(84));
        assert_eq!(context.len() as u64, ledger.usage_anchor_item_count);
        assert_eq!(context, chat.model_context_items().await.unwrap());
    }

    #[tokio::test]
    async fn discard_unaccepted_prompt_restores_transcript_and_usage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user("old")).await.unwrap();
        chat.record_usage(Some(complete_usage(42))).await.unwrap();
        let previous_items = chat.items().await.unwrap();
        let previous_ledger = chat.usage_snapshot().await.unwrap();
        let index = chat.reserve_prompt_index().await.unwrap();
        chat.push_item(ConversationItem::indexed_user("not accepted", index))
            .await
            .unwrap();
        chat.discard_unaccepted_prompt(index, previous_items.clone(), previous_ledger.clone())
            .await
            .unwrap();
        assert_eq!(chat.items().await.unwrap(), previous_items);
        assert_eq!(chat.usage_snapshot().await.unwrap(), previous_ledger);
        assert_eq!(persist::read_jsonl(&path).unwrap().1, previous_items);
        assert_eq!(
            usage::read_meta(&usage::meta_path_for(&path))
                .unwrap()
                .unwrap()
                .usage,
            previous_ledger
        );
    }

    #[tokio::test]
    async fn discard_unaccepted_prompt_refuses_an_advanced_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("chat.jsonl"), "sys".into())
            .await
            .unwrap();
        let previous_items = chat.items().await.unwrap();
        let previous_ledger = chat.usage_snapshot().await.unwrap();
        let index = chat.reserve_prompt_index().await.unwrap();
        chat.push_item(ConversationItem::indexed_user("input", index))
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant("later output", Vec::new()))
            .await
            .unwrap();
        let current_items = chat.items().await.unwrap();
        let current_ledger = chat.usage_snapshot().await.unwrap();
        let error = chat
            .discard_unaccepted_prompt(index, previous_items, previous_ledger)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("no longer at the transcript tail"));
        assert_eq!(chat.items().await.unwrap(), current_items);
        assert_eq!(chat.usage_snapshot().await.unwrap(), current_ledger);
    }

    #[tokio::test]
    async fn discard_unaccepted_prompt_restores_pending_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "pending".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        let previous_items = chat.items().await.unwrap();
        let previous_ledger = chat.usage_snapshot().await.unwrap();
        let index = chat.reserve_prompt_index().await.unwrap();
        chat.push_item(ConversationItem::indexed_user("not accepted", index))
            .await
            .unwrap();
        assert_eq!(chat.items().await.unwrap().len(), previous_items.len() + 2);
        chat.discard_unaccepted_prompt(index, previous_items.clone(), previous_ledger.clone())
            .await
            .unwrap();
        assert_eq!(chat.items().await.unwrap(), previous_items);
        assert_eq!(persist::read_jsonl(&path).unwrap().1, previous_items);
        assert_eq!(chat.usage_snapshot().await.unwrap(), previous_ledger);
    }

    fn complete_usage(total: u64) -> TokenUsage {
        TokenUsage {
            total_tokens: Some(total),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        }
    }

    fn pc_lineage() -> crate::CacheLineage {
        crate::CacheLineage {
            inherited_prompt_cache_key: Some("parent-session".into()),
            task_prompt_cache_key: None,
        }
    }

    fn pc_lineage_meta_fault(path: &std::path::Path) -> std::path::PathBuf {
        // The regular metadata writer opens this temporary pathname before
        // replacing the sidecar. A directory fails only that write.
        let tmp = usage::meta_path_for(path).with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        tmp
    }

    #[tokio::test]
    async fn pc_lineage_old_meta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        let meta = usage::meta_path_for(&path);
        let legacy = format!(
            r#"{{"schema_version":{},"next_prompt_index":1,"jsonl_item_count":1,
                "usage":{{"authoritative_total":42,"estimate_at_last_response":1,
                "estimated_since_model":0,"last_usage_completeness":"complete",
                "usage_anchor_item_count":1}}}}"#,
            persist::META_SCHEMA_VERSION
        );
        let unknown_schema = format!(
            r#"{{"schema_version":{},"inherited_prompt_cache_key":"unsafe","task_prompt_cache_key":"unsafe"}}"#,
            persist::META_SCHEMA_VERSION + 1
        );
        for (sidecar, expected_total) in [
            (None, None),
            (Some(legacy.as_str()), Some(42)),
            (Some("{not-json"), None),
            (Some(unknown_schema.as_str()), None),
        ] {
            if let Some(sidecar) = sidecar {
                std::fs::write(&meta, sidecar).unwrap();
            }
            let loaded = ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .unwrap();
            assert_eq!(
                loaded.cache_lineage().await.unwrap(),
                crate::CacheLineage::default()
            );
            let ledger = loaded.usage_snapshot().await.unwrap();
            assert_eq!(ledger.authoritative_total, expected_total);
            pc_usage_assert_stats(&ledger, (0, 0), None);
            for shared in [false, true] {
                assert_eq!(
                    loaded
                        .resolve_cache_lineage(shared, true)
                        .await
                        .unwrap()
                        .as_deref(),
                    Some("session")
                );
            }
            loaded.shutdown_history().await.unwrap();
        }

        let memory = ChatStateHandle::spawn_with_writer(
            "memory.jsonl".into(),
            tokio::io::sink(),
            "sys".into(),
        )
        .await
        .unwrap();
        assert_eq!(
            memory.resolve_cache_lineage(false, false).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn pc_lineage_promote_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let pending = crate::PendingTaskCacheKey::new("family".into());
        chat.init_cache_lineage(crate::CacheLineage::default(), Some(pending.clone()))
            .await
            .unwrap();
        assert!(!usage::meta_path_for(&path).exists());
        for (shared, promote) in [(false, false), (false, true), (true, false)] {
            assert_eq!(
                chat.resolve_cache_lineage(shared, promote)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("child")
            );
        }

        chat.init_cache_lineage(pc_lineage(), Some(pending.clone()))
            .await
            .unwrap();
        let meta = usage::meta_path_for(&path);
        let before = std::fs::read(&meta).unwrap();
        let fault = pc_lineage_meta_fault(&path);
        assert!(chat.resolve_cache_lineage(true, true).await.is_err());
        assert_eq!(chat.cache_lineage().await.unwrap(), pc_lineage());
        assert_eq!(std::fs::read(&meta).unwrap(), before);
        assert_eq!(
            chat.resolve_cache_lineage(true, false)
                .await
                .unwrap()
                .as_deref(),
            Some("parent-session")
        );

        // Simulate a hot restore of the same logical session. The retained
        // handle must still work after the first actor's failed promotion.
        chat.shutdown_history().await.unwrap();
        std::fs::remove_dir(&fault).unwrap();
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        // A cold restore cannot recover an uncommitted candidate from disk.
        assert_eq!(
            chat.resolve_cache_lineage(true, true)
                .await
                .unwrap()
                .as_deref(),
            Some("parent-session")
        );
        chat.attach_pending_task_cache_key(pending.clone())
            .await
            .unwrap();
        assert_eq!(
            chat.resolve_cache_lineage(true, true)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );
        assert_eq!(
            chat.resolve_cache_lineage(false, false)
                .await
                .unwrap()
                .as_deref(),
            Some("parent-session")
        );
        assert_eq!(
            chat.resolve_cache_lineage(true, false)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );

        // A repeated shared request reads the committed value without writing.
        let fault = pc_lineage_meta_fault(&path);
        assert_eq!(
            chat.resolve_cache_lineage(true, true)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );
        std::fs::remove_dir(&fault).unwrap();
        chat.shutdown_history().await.unwrap();
        let reopened = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(
            reopened
                .resolve_cache_lineage(true, false)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );

        // All clones of the slot see the successful consumption.
        let probe = ChatStateHandle::spawn(dir.path().join("probe.jsonl"), "sys".into())
            .await
            .unwrap();
        probe.attach_pending_task_cache_key(pending).await.unwrap();
        assert_eq!(
            probe
                .resolve_cache_lineage(true, true)
                .await
                .unwrap()
                .as_deref(),
            Some("probe")
        );
    }

    #[tokio::test]
    async fn pc_lineage_promote_cleans_temp_on_rename_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.init_cache_lineage(
            crate::CacheLineage::default(),
            Some(crate::PendingTaskCacheKey::new("family".into())),
        )
        .await
        .unwrap();

        let meta = usage::meta_path_for(&path);
        let tmp = meta.with_extension("json.tmp");
        // Block the destination after temporary file creation and writing.
        std::fs::create_dir(&meta).unwrap();
        assert!(chat.resolve_cache_lineage(true, true).await.is_err());
        assert!(meta.is_dir());
        assert!(
            !tmp.exists(),
            "failed rename left an unpublished lineage on disk"
        );
        assert_eq!(
            chat.cache_lineage().await.unwrap(),
            crate::CacheLineage::default()
        );

        std::fs::remove_dir(&meta).unwrap();
        assert_eq!(
            chat.resolve_cache_lineage(true, true)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );
        let saved = usage::read_meta(&meta).unwrap().unwrap();
        assert_eq!(
            saved.cache_lineage.task_prompt_cache_key.as_deref(),
            Some("family")
        );
    }

    fn pc_usage_sample(input: u64, cached: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            cached_input_tokens: Some(cached),
            output_tokens: Some(2),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        }
    }

    async fn pc_usage_anchor(chat: &ChatStateHandle) -> crate::RequestAnchor {
        crate::RequestAnchor {
            history_epoch: chat.history_epoch().await.unwrap(),
            item_count: chat.items().await.unwrap().len() as u64,
            notice_seq: 0,
        }
    }

    async fn pc_usage_commit(chat: &ChatStateHandle, input: u64, cached: u64) {
        chat.commit_sample(
            pc_usage_anchor(chat).await,
            vec![ConversationItem::assistant("sample", Vec::new())],
            pc_usage_sample(input, cached),
            "",
        )
        .await
        .unwrap();
    }

    fn pc_usage_assert_stats(ledger: &TokenLedger, total: (u64, u64), last: Option<(u64, u64)>) {
        let json = serde_json::to_value(ledger).unwrap();
        assert_eq!(json["total_input_tokens"], total.0);
        assert_eq!(json["total_cached_input_tokens"], total.1);
        assert_eq!(
            json["last_input_tokens"],
            serde_json::json!(last.map(|pair| pair.0))
        );
        assert_eq!(
            json["last_cached_input_tokens"],
            serde_json::json!(last.map(|pair| pair.1))
        );
    }

    #[tokio::test]
    async fn pc_usage_commit_boundary_standalone_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        pc_usage_commit(&chat, 100, 40).await;
        let sidecar = usage::meta_path_for(&path);
        let before = std::fs::read(&sidecar).unwrap();
        let count = chat.items().await.unwrap().len() as u64;

        let fault = pc_lineage_meta_fault(&path);
        let reported = pc_usage_sample(80, 20);
        chat.record_usage(Some(reported.clone())).await.unwrap();
        let failed_write = chat.usage_snapshot().await.unwrap();
        assert_eq!(failed_write.authoritative_total, Some(82));
        assert_eq!(failed_write.usage_anchor_item_count, count);
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);

        std::fs::remove_dir(fault).unwrap();
        chat.record_usage(Some(reported)).await.unwrap();
        let persisted = usage::read_meta(&sidecar).unwrap().unwrap().usage;
        let retried = chat.usage_snapshot().await.unwrap();
        assert_eq!(retried.authoritative_total, Some(82));
        assert_eq!(persisted, retried);
        pc_usage_assert_stats(&failed_write, (100, 40), Some((100, 40)));
        pc_usage_assert_stats(&retried, (100, 40), Some((100, 40)));
    }

    #[tokio::test]
    async fn pc_usage_commit_boundary_empty_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        pc_usage_commit(&chat, 100, 40).await;
        let items = chat.items().await.unwrap();
        let anchor = pc_usage_anchor(&chat).await;

        for _ in 0..2 {
            chat.commit_sample(anchor.clone(), vec![], pc_usage_sample(80, 20), "")
                .await
                .unwrap();
        }
        let empty_usage = chat.usage_snapshot().await.unwrap();
        assert_eq!(empty_usage.authoritative_total, Some(82));
        assert_eq!(empty_usage.usage_anchor_item_count, items.len() as u64);
        assert_eq!(chat.items().await.unwrap(), items);
        let sidecar = usage::meta_path_for(&path);
        assert_eq!(
            usage::read_meta(&sidecar).unwrap().unwrap().usage,
            empty_usage
        );

        let response = vec![ConversationItem::assistant("committed", Vec::new())];
        chat.commit_sample(anchor.clone(), response.clone(), pc_usage_sample(30, 5), "")
            .await
            .unwrap();
        assert!(matches!(
            chat.commit_sample(anchor, response, pc_usage_sample(30, 5), "")
                .await,
            Err(crate::ChatError::ConcurrentMutation)
        ));
        let committed = chat.usage_snapshot().await.unwrap();
        assert_eq!(committed.authoritative_total, Some(32));
        pc_usage_assert_stats(&empty_usage, (100, 40), Some((100, 40)));
        pc_usage_assert_stats(&committed, (130, 45), Some((30, 5)));
        assert_eq!(
            usage::read_meta(&sidecar).unwrap().unwrap().usage,
            committed
        );
    }

    #[tokio::test]
    async fn pc_usage_ledger_transactions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user("first"))
            .await
            .unwrap();
        pc_usage_commit(&chat, 100, 40).await;
        let before = chat.usage_snapshot().await.unwrap();
        let items = chat.items().await.unwrap();
        let sidecar = usage::meta_path_for(&path);
        let before_meta = std::fs::read(&sidecar).unwrap();

        let fault = pc_lineage_meta_fault(&path);
        let anchor = pc_usage_anchor(&chat).await;
        let response = vec![ConversationItem::assistant("second", Vec::new())];
        assert!(matches!(
            chat.commit_sample(
                anchor.clone(),
                response.clone(),
                pc_usage_sample(80, 20),
                ""
            )
            .await,
            Err(crate::ChatError::PersistenceFailed(_))
        ));
        assert_eq!(chat.usage_snapshot().await.unwrap(), before);
        assert_eq!(chat.items().await.unwrap(), items);
        assert_eq!(persist::read_jsonl(&path).unwrap().1, items);
        assert_eq!(std::fs::read(&sidecar).unwrap(), before_meta);
        std::fs::remove_dir(fault).unwrap();

        chat.commit_sample(
            anchor.clone(),
            response.clone(),
            pc_usage_sample(80, 20),
            "",
        )
        .await
        .unwrap();
        assert!(matches!(
            chat.commit_sample(anchor, response, pc_usage_sample(80, 20), "")
                .await,
            Err(crate::ChatError::ConcurrentMutation)
        ));
        pc_usage_assert_stats(&before, (100, 40), Some((100, 40)));
        let ledger = chat.usage_snapshot().await.unwrap();
        pc_usage_assert_stats(&ledger, (180, 60), Some((80, 20)));
        assert_eq!(ledger.authoritative_total, Some(82));
        assert_eq!(usage::read_meta(&sidecar).unwrap().unwrap().usage, ledger);
    }

    #[test]
    fn stale_compaction_usage_counts_visible_rows_and_keeps_cumulative_totals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut items = crate::assemble_compacted_history(
            &[
                ConversationItem::system("system"),
                ConversationItem::indexed_user("last", 1),
            ],
            "body",
        )
        .unwrap();
        let expected = usage::estimate_items_tokens(&items);
        let mut fallback = ConversationItem::assistant("Compaction completed.\n\nbody", vec![]);
        if let ConversationItem::Assistant(a) = &mut fallback {
            a.display = Some(protocol::NativeAssistantDisplay {
                fallback: Some(protocol::NativeFallbackKind::CompactionSummary),
                id: crate::native_fallback_display_id(),
                stream: None,
                source: protocol::DisplaySource {
                    owner: protocol::ExecutionOwner {
                        session_id: "s".into(),
                        executor_id: None,
                        turn_id: None,
                    },
                    history_epoch: 1,
                },
            });
        }
        items.extend([fallback, ConversationItem::indexed_user("excluded", 2)]);
        let mut boundary = crate::model_context::ModelContextBoundary::default();
        boundary.associate("hidden", 2);
        boundary.exclude("hidden", &items, 1);
        boundary.store(&path).unwrap();
        for (count, anchor) in [(100, 1), (1, 100)] {
            let mut meta = usage::SessionMeta::new(
                3,
                count,
                TokenLedger {
                    usage_anchor_item_count: anchor,
                    authoritative_total: Some(3000),
                    total_input_tokens: 1234,
                    total_cached_input_tokens: 500,
                    ..Default::default()
                },
            );
            meta.history_epoch = 1;
            let ledger = super::load_validated_ledger(&path, Ok(Some(meta)), &items).0;
            assert_eq!(ledger.estimate_at_last_response, expected);
            assert_eq!(ledger.authoritative_total, None);
            assert_eq!(ledger.usage_anchor_item_count, 0);
            assert_eq!(
                (ledger.total_input_tokens, ledger.total_cached_input_tokens),
                (1234, 500)
            );
        }
    }

    #[tokio::test]
    async fn pc_usage_compaction_meta_failure() {
        // Use the same metadata-only fault as the lineage fixture. Exercise
        // each stale condition independently as well as the original pair.
        for (count_ahead, anchor_ahead) in [(true, true), (true, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("child.jsonl");
            let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            let lineage = crate::CacheLineage {
                inherited_prompt_cache_key: Some("parent-session".into()),
                task_prompt_cache_key: Some("family".into()),
            };
            chat.init_cache_lineage(lineage.clone(), None)
                .await
                .unwrap();
            chat.push_item(ConversationItem::user("before compact"))
                .await
                .unwrap();
            pc_usage_commit(&chat, 100, 40).await;
            pc_usage_commit(&chat, 80, 20).await;

            let meta_path = usage::meta_path_for(&path);
            let mut saved = usage::read_meta(&meta_path).unwrap().unwrap();
            if !count_ahead {
                saved.jsonl_item_count = 1;
            }
            if !anchor_ahead {
                saved.usage.usage_anchor_item_count = 1;
            }
            if !count_ahead || !anchor_ahead {
                usage::write_meta_atomic(&meta_path, &saved).unwrap();
            }
            let before = std::fs::read(&meta_path).unwrap();

            let snapshot = chat.snapshot_for_compact().await.unwrap();
            let fault = pc_lineage_meta_fault(&path);
            let compacted = chat
                .commit_compact(
                    snapshot,
                    vec![ConversationItem::system("sys")],
                    crate::CompactCommitBudget {
                        context_window: 100_000,
                        estimate: std::sync::Arc::new(|_| 100),
                    },
                )
                .await
                .unwrap();
            assert_eq!(compacted.items.len(), 1);
            pc_usage_assert_stats(
                &chat.usage_snapshot().await.unwrap(),
                (180, 60),
                Some((80, 20)),
            );
            chat.shutdown_history().await.unwrap();
            assert_eq!(std::fs::read(&meta_path).unwrap(), before);
            std::fs::remove_dir(fault).unwrap();

            let reopened = ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .unwrap();
            let items = reopened.items().await.unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(saved.jsonl_item_count > items.len() as u64, count_ahead);
            assert_eq!(
                saved.usage.usage_anchor_item_count > items.len() as u64,
                anchor_ahead
            );
            assert_eq!(
                std::fs::read(&meta_path).unwrap(),
                before,
                "startup needed no prompt-index repair"
            );
            assert_eq!(reopened.cache_lineage().await.unwrap(), lineage);
            let ledger = reopened.usage_snapshot().await.unwrap();
            pc_usage_assert_stats(&ledger, (180, 60), Some((80, 20)));
            assert_eq!(ledger.authoritative_total, None);
            assert_eq!(ledger.usage_anchor_item_count, 0);
            assert_eq!(ledger.estimated_since_model, 0);
            assert_eq!(ledger.authoritative_notice_seq, 0);
            assert_eq!(
                ledger.estimate_at_last_response,
                usage::estimate_items_tokens(&items)
            );

            pc_usage_commit(&reopened, 30, 5).await;
            let persisted = usage::read_meta(&meta_path).unwrap().unwrap();
            assert_eq!(persisted.jsonl_item_count, 2);
            assert_eq!(persisted.cache_lineage, lineage);
            pc_usage_assert_stats(&persisted.usage, (210, 65), Some((30, 5)));
            reopened.shutdown_history().await.unwrap();
            let again = ChatStateHandle::load(path, "sys".into()).await.unwrap();
            pc_usage_assert_stats(
                &again.usage_snapshot().await.unwrap(),
                (210, 65),
                Some((30, 5)),
            );
        }
    }

    #[tokio::test]
    async fn pc_usage_invalid_meta_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        for invalidity in ["missing", "unreadable", "unknown schema"] {
            let path = dir.path().join(format!("{invalidity}.jsonl"));
            let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            pc_usage_commit(&chat, 100, 40).await;
            chat.shutdown_history().await.unwrap();
            let meta = usage::meta_path_for(&path);
            match invalidity {
                "missing" => std::fs::remove_file(&meta).unwrap(),
                "unreadable" => {
                    std::fs::remove_file(&meta).unwrap();
                    std::fs::create_dir(&meta).unwrap();
                }
                _ => {
                    let mut saved: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
                    saved["schema_version"] = serde_json::json!(91);
                    std::fs::write(&meta, serde_json::to_vec(&saved).unwrap()).unwrap();
                }
            }
            let reopened = ChatStateHandle::load(path, "sys".into()).await.unwrap();
            let ledger = reopened.usage_snapshot().await.unwrap();
            pc_usage_assert_stats(&ledger, (0, 0), None);
            assert_eq!(ledger.authoritative_total, None);
        }
    }

    #[tokio::test]
    async fn pc_lineage_compaction_meta_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.init_cache_lineage(
            pc_lineage(),
            Some(crate::PendingTaskCacheKey::new("family".into())),
        )
        .await
        .unwrap();
        chat.resolve_cache_lineage(true, true).await.unwrap();
        chat.push_item(ConversationItem::user("before compact"))
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant("response", Vec::new()))
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(1_000)))
            .await
            .unwrap();

        let snapshot = chat.snapshot_for_compact().await.unwrap();
        let meta = usage::meta_path_for(&path);
        let before = std::fs::read(&meta).unwrap();
        let fault = pc_lineage_meta_fault(&path);
        let compacted = chat
            .commit_compact(
                snapshot,
                vec![ConversationItem::system("sys")],
                crate::CompactCommitBudget {
                    context_window: 100_000,
                    estimate: std::sync::Arc::new(|_| 100),
                },
            )
            .await
            .unwrap();
        assert_eq!(compacted.items.len(), 1);
        chat.shutdown_history().await.unwrap();
        assert_eq!(std::fs::read(&meta).unwrap(), before);
        std::fs::remove_dir(&fault).unwrap();

        // Confirm both stale fields against the actual shortened history.
        let saved = usage::read_meta(&meta).unwrap().unwrap();
        assert!(saved.jsonl_item_count > compacted.items.len() as u64);
        assert!(saved.usage.usage_anchor_item_count > compacted.items.len() as u64);
        let reopened = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        assert_eq!(reopened.items().await.unwrap().len(), 1);
        assert_eq!(
            reopened
                .resolve_cache_lineage(false, false)
                .await
                .unwrap()
                .as_deref(),
            Some("parent-session")
        );
        assert_eq!(
            reopened
                .resolve_cache_lineage(true, false)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );
        assert_eq!(
            reopened.usage_snapshot().await.unwrap().authoritative_total,
            None
        );
    }

    #[tokio::test]
    async fn pc_lineage_rewind_transactions() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.init_cache_lineage(
            pc_lineage(),
            Some(crate::PendingTaskCacheKey::new("family".into())),
        )
        .await
        .unwrap();
        chat.push_item(ConversationItem::indexed_user("u1", 1))
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u2", 2))
            .await
            .unwrap();
        let retained = chat.items().await.unwrap()[..2].to_vec();

        let meta = usage::meta_path_for(&path);
        pc_usage_commit(&chat, 100, 40).await;
        let before_ledger = chat.usage_snapshot().await.unwrap();
        let before = std::fs::read(&meta).unwrap();
        let aborted = chat
            .prepare_rewind(retained.clone(), "abort".into())
            .await
            .unwrap();
        assert!(chat.resolve_cache_lineage(true, true).await.is_err());
        let staged = usage::read_meta(aborted.meta_tmp()).unwrap().unwrap();
        pc_usage_assert_stats(&staged.usage, (100, 40), None);
        aborted.abort().await.unwrap();
        assert_eq!(chat.usage_snapshot().await.unwrap(), before_ledger);
        chat.restore_after_rewind_rollback().await.unwrap();
        assert_eq!(chat.usage_snapshot().await.unwrap(), before_ledger);
        assert_eq!(std::fs::read(&meta).unwrap(), before);

        assert_eq!(
            chat.resolve_cache_lineage(true, true)
                .await
                .unwrap()
                .as_deref(),
            Some("family")
        );
        // A regular metadata write also keeps both lineages.
        chat.reserve_prompt_index().await.unwrap();
        let expected = crate::CacheLineage {
            inherited_prompt_cache_key: Some("parent-session".into()),
            task_prompt_cache_key: Some("family".into()),
        };
        assert_eq!(
            usage::read_meta(&meta).unwrap().unwrap().cache_lineage,
            expected
        );
        let guard = chat
            .prepare_rewind(retained, "commit".into())
            .await
            .unwrap();
        let staged = usage::read_meta(guard.meta_tmp()).unwrap().unwrap();
        assert_eq!(staged.cache_lineage, expected);
        pc_usage_assert_stats(&staged.usage, (100, 40), None);
        let mut txn = crate::rewind_txn::prepare_rewind_transaction(
            &path,
            dir.path(),
            "commit".into(),
            2,
            &[],
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(crate::rewind::RewindPhase::Applying)
            .await
            .unwrap();
        guard.commit().await.unwrap();
        txn.note_session_artifacts_applied();
        txn.finish_committed().await.unwrap();

        chat.shutdown_history().await.unwrap();
        let reopened = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        assert_eq!(reopened.items().await.unwrap().len(), 2);
        assert_eq!(reopened.cache_lineage().await.unwrap(), expected);
    }

    #[tokio::test]
    async fn pc_lineage_startup_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let saved = crate::CacheLineage {
            inherited_prompt_cache_key: Some("parent-session".into()),
            task_prompt_cache_key: Some("family".into()),
        };
        chat.init_cache_lineage(saved.clone(), None).await.unwrap();
        pc_usage_commit(&chat, 100, 40).await;
        chat.push_item(ConversationItem::indexed_user("input", 7))
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();

        let meta = usage::meta_path_for(&path);
        assert_eq!(
            usage::read_meta(&meta).unwrap().unwrap().next_prompt_index,
            1
        );
        let reopened = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let repaired = usage::read_meta(&meta).unwrap().unwrap();
        assert_eq!(repaired.next_prompt_index, 8);
        assert_eq!(reopened.cache_lineage().await.unwrap(), saved);
        assert_eq!(repaired.cache_lineage, saved);
        pc_usage_assert_stats(&repaired.usage, (100, 40), Some((100, 40)));
    }

    #[tokio::test]
    async fn rewind_history_keeps_dropped_users_after_compact_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        for (index, text) in [(1, "u1"), (2, "u2"), (3, "u3")] {
            chat.push_item(ConversationItem::indexed_user(text, index))
                .await
                .unwrap();
            chat.push_item(ConversationItem::assistant(format!("a{index}"), vec![]))
                .await
                .unwrap();
        }
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        let skeleton = crate::assemble_compacted_history(&live, &"x".repeat(500)).unwrap();
        chat.replace_items(skeleton).await.unwrap();
        assert_eq!(
            crate::rewind::indexed_prompt_indices(&chat.items().await.unwrap()),
            vec![3]
        );
        assert_eq!(
            crate::rewind::indexed_prompt_indices(&chat.rewind_history().await.unwrap()),
            vec![1, 2, 3]
        );

        chat.shutdown_history().await.unwrap();

        drop(chat);
        let reloaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        assert_eq!(
            crate::rewind::indexed_prompt_indices(&reloaded.items().await.unwrap()),
            vec![3]
        );
        assert_eq!(
            crate::rewind::indexed_prompt_indices(&reloaded.rewind_history().await.unwrap()),
            vec![1, 2, 3]
        );
    }

    #[tokio::test]
    async fn rewind_history_overlays_live_system_after_compact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path, "sys-old".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u1", 1))
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant("a1", vec![]))
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u2", 2))
            .await
            .unwrap();
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        let mut skeleton = crate::assemble_compacted_history(&live, &"x".repeat(500)).unwrap();
        if let ConversationItem::System(system) = &mut skeleton[0] {
            system.content = "sys-new".into();
        }
        skeleton.insert(
            1,
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("renamed".into()),
                manual: true,
                creation_source: None,
            }),
        );
        chat.replace_items(skeleton).await.unwrap();
        let history = chat.rewind_history().await.unwrap();
        assert!(matches!(
            &history[0],
            ConversationItem::System(s) if s.content == "sys-new"
        ));
        assert!(history.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(m) if m.title.as_deref() == Some("renamed")
        )));
        assert_eq!(crate::rewind::indexed_prompt_indices(&history), vec![1, 2]);
    }

    #[tokio::test]
    async fn capture_rewind_history_keeps_sidecar_when_atomic_replace_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u1", 1))
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u2", 2))
            .await
            .unwrap();
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        let sidecar = persist::rewind_history_path(&path);
        let before = std::fs::read(&sidecar).unwrap();
        persist::fault::fail_atomic_replace_for(sidecar.clone());
        chat.push_item(ConversationItem::indexed_user("u3", 3))
            .await
            .unwrap();
        let err = chat
            .capture_rewind_history(&chat.items().await.unwrap())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("injected atomic replace failure"),
            "{err}"
        );
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);
        assert!(std::fs::read_to_string(&sidecar).unwrap().contains("u2"));
        assert!(!std::fs::read_to_string(&sidecar).unwrap().contains("u3"));
    }

    #[tokio::test]
    async fn rewind_commit_fails_when_history_sidecar_replace_fails() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u1", 1))
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("u2", 2))
            .await
            .unwrap();
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        let sidecar = persist::rewind_history_path(&path);
        let before_sidecar = std::fs::read(&sidecar).unwrap();
        let before_jsonl = std::fs::read(&path).unwrap();
        let before_items = chat.items().await.unwrap();
        let cut = live
            .iter()
            .position(
                |item| matches!(item, ConversationItem::User(user) if user.prompt_index == Some(2)),
            )
            .unwrap();
        let new_items = live[..cut].to_vec();
        let guard = chat
            .prepare_rewind(new_items.clone(), "txn-sidecar".into())
            .await
            .unwrap();
        let mut txn = crate::rewind_txn::prepare_rewind_transaction(
            &path,
            dir.path(),
            "txn-sidecar".into(),
            2,
            &[],
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(crate::rewind::RewindPhase::Applying)
            .await
            .unwrap();
        crate::rewind_txn::txn_fault::fail_history_rename();
        let err = guard.commit().await.unwrap_err();
        assert!(
            err.to_string().contains("injected history rename failure"),
            "{err}"
        );
        txn.rollback_live().await.unwrap();
        chat.restore_after_rewind_rollback().await.unwrap();
        assert_eq!(std::fs::read(&sidecar).unwrap(), before_sidecar);
        assert_eq!(std::fs::read(&path).unwrap(), before_jsonl);
        assert_eq!(chat.items().await.unwrap(), before_items);
        assert!(std::fs::read_to_string(&sidecar).unwrap().contains("u2"));
    }

    #[tokio::test]
    async fn ledger_records_usage_and_counts_non_assistant_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("hello world".into()).await.unwrap(); // 增加 delta
        chat.record_usage(Some(complete_usage(1_000)))
            .await
            .unwrap();
        let ledger = chat.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, Some(1_000));
        assert_eq!(ledger.estimated_since_model, 0);
        chat.push_tool_result(ToolResultItem {
            ok: None,
            tool_call_id: "c".into(),
            content: "x".repeat(400),
            images: Vec::new(),
            display: None,
            outcome: None,
            control: None,
        })
        .await
        .unwrap();
        let ledger = chat.usage_snapshot().await.unwrap();
        assert!(ledger.estimated_since_model >= 100); // 400 bytes / 4
                                                      // meta sidecar 已写出且可恢复
        let meta = crate::usage::read_meta(&crate::usage::meta_path_for(&path))
            .unwrap()
            .unwrap();
        assert_eq!(meta.usage.authoritative_total, Some(1_000));
    }

    #[tokio::test]
    async fn delete_confirms_history_shutdown_queued_behind_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        // Keep the writer parked until both requests are in its mailbox.
        let frozen = chat.freeze_for_fork(None).await.unwrap();
        let (deleted, closed, ()) = tokio::join!(
            biased;
            chat.delete(),
            chat.shutdown_history(),
            async { drop(frozen) },
        );
        deleted.unwrap();
        closed.expect("delete must acknowledge a queued close before exiting");
        assert!(!path.exists());
        assert!(crate::SessionWriteLease::acquire(&path).is_ok());
    }

    #[tokio::test]
    async fn delete_removes_session_and_known_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let meta_path = crate::usage::meta_path_for(&path);
        let points_path = crate::rewind::rewind_points_path(&path);
        let txn_path = crate::rewind_txn::rewind_txn_path(&path);
        std::fs::write(&meta_path, b"{}").unwrap();
        std::fs::write(&points_path, b"[]").unwrap();
        std::fs::write(&txn_path, b"{}").unwrap();

        chat.delete().await.unwrap();

        assert!(!path.exists());
        assert!(!meta_path.exists());
        assert!(!points_path.exists());
        assert!(!txn_path.exists());
    }

    #[tokio::test]
    async fn delete_keeps_jsonl_when_sidecar_unlink_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let meta_path = crate::usage::meta_path_for(&path);
        std::fs::create_dir(&meta_path).unwrap();

        let err = chat
            .delete()
            .await
            .expect_err("directory sidecar must fail unlink");
        assert!(
            path.exists(),
            "jsonl must remain if delete returns Err: {err}"
        );
    }

    #[tokio::test]
    async fn resume_restores_complete_usage_from_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(4_200)))
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let ledger = loaded.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, Some(4_200));
        assert_eq!(ledger.last_usage_completeness, UsageCompleteness::Complete);
    }

    #[tokio::test]
    async fn resume_rebuilds_delta_from_jsonl_tail_when_sidecar_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(1_000)))
            .await
            .unwrap();
        chat.push_tool_result(ToolResultItem {
            ok: None,
            tool_call_id: "c".into(),
            content: "x".repeat(400),
            images: Vec::new(),
            display: None,
            outcome: None,
            control: None,
        })
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let ledger = loaded.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, Some(1_000));
        assert!(ledger.estimated_since_model >= 100);
    }

    #[tokio::test]
    async fn resume_clears_authoritative_when_stale_tail_has_provider_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(1_000)))
            .await
            .unwrap();
        chat.push_assistant(AssistantItem {
            content: "unrecorded".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let ledger = loaded.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(321), 321);
    }

    #[tokio::test]
    async fn resume_clears_authoritative_when_sidecar_item_count_is_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("hi".into()).await.unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let mut usage = TokenLedger::default();
        usage.authoritative_total = Some(9_999);
        usage.usage_anchor_item_count = 8;
        usage::write_meta_atomic(
            &usage::meta_path_for(&path),
            &SessionMeta::new(0, 99, usage),
        )
        .unwrap();

        let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let ledger = loaded.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(50), 50);
    }

    #[tokio::test]
    async fn resume_uses_full_estimate_when_sidecar_is_corrupt_future_or_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.record_usage(Some(complete_usage(1_000)))
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let meta_path = usage::meta_path_for(&path);
        std::fs::write(&meta_path, "{not-json").unwrap();
        let loaded = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(
            loaded.usage_snapshot().await.unwrap().authoritative_total,
            None
        );

        let mut usage = TokenLedger::default();
        usage.authoritative_total = Some(1_000);
        let mut future = SessionMeta::new(0, 1, usage);
        future.schema_version = persist::META_SCHEMA_VERSION + 1;
        usage::write_meta_atomic(&meta_path, &future).unwrap();
        loaded.shutdown_history().await.unwrap();
        drop(loaded);
        let loaded = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(
            loaded.usage_snapshot().await.unwrap().authoritative_total,
            None
        );

        std::fs::remove_file(&meta_path).unwrap();
        loaded.shutdown_history().await.unwrap();
        drop(loaded);
        let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let ledger = loaded.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.last_usage_completeness, UsageCompleteness::Missing);
        assert_eq!(ledger.effective_input_tokens(77), 77);
    }

    #[tokio::test]
    async fn reserved_prompt_index_survives_exit_without_jsonl_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let first = chat.reserve_prompt_index().await.unwrap();
        assert_eq!(first, 1);
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let second = loaded.reserve_prompt_index().await.unwrap();
        assert!(second > first, "first={first} second={second}");
        assert_ne!(second, 0);
    }

    #[tokio::test]
    async fn rewind_reseed_clears_authoritative_unlike_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
        chat.record_usage(Some(complete_usage(10_000)))
            .await
            .unwrap();
        let items = vec![ConversationItem::user("keep")];
        chat.reseed_usage_for_rewind(&items).await.unwrap();
        let rewound = chat.usage_snapshot().await.unwrap();
        assert_eq!(rewound.authoritative_total, None);
        assert_eq!(rewound.last_usage_completeness, UsageCompleteness::Missing);

        chat.record_usage(Some(complete_usage(10_000)))
            .await
            .unwrap();
        chat.reseed_after_compaction(&items).await.unwrap();
        let compacted = chat.usage_snapshot().await.unwrap();
        assert!(compacted.authoritative_total.is_some());
    }

    #[tokio::test]
    async fn load_fails_closed_when_rewind_rewrite_cannot_repair_missing_points() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("one".into(), 1)
            .await
            .unwrap();
        chat.push_indexed_user_message("two".into(), 2)
            .await
            .unwrap();
        chat.push_indexed_user_message("three".into(), 3)
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let rewind_path = crate::rewind::rewind_points_path(&path);
        crate::rewind::append_point(&rewind_path, &crate::rewind::RewindPoint::new(1))
            .await
            .unwrap();
        crate::rewind::append_point(&rewind_path, &crate::rewind::RewindPoint::new(3))
            .await
            .unwrap();

        crate::rewind::fault::fail_rewrite_rename_for(rewind_path.clone());

        let err = match ChatStateHandle::load(path.clone(), "sys".into()).await {
            Ok(_) => panic!("load must fail when missing rewind points cannot be rewritten"),
            Err(err) => err,
        };
        let msg = err.to_string();
        assert!(
            !msg.contains("one") && !msg.contains("two") && !msg.contains("three"),
            "repair error must not dump payloads: {msg}"
        );
        let loaded = crate::rewind::load_points(&rewind_path).await.unwrap();
        assert_eq!(
            loaded
                .iter()
                .map(|point| point.prompt_index)
                .collect::<Vec<_>>(),
            vec![1, 3],
            "failed rewrite must leave the hole at index 2"
        );
    }

    #[tokio::test]
    async fn load_fails_closed_when_rewind_points_path_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("keep".into(), 1)
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let rewind_path = crate::rewind::rewind_points_path(&path);
        std::fs::create_dir(&rewind_path).unwrap();

        let err = match ChatStateHandle::load(path, "sys".into()).await {
            Ok(_) => panic!("load must fail when rewind repair cannot read points"),
            Err(err) => err,
        };
        let msg = err.to_string();
        assert!(
            !msg.contains("keep"),
            "repair error must not dump payloads: {msg}"
        );
    }

    #[tokio::test]
    async fn build_request_includes_ledger_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
        chat.record_usage(Some(complete_usage(42))).await.unwrap();
        let chat_request = chat
            .build_request(
                vec![],
                ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"),
            )
            .await
            .unwrap();
        assert_eq!(chat_request.ledger.authoritative_total, Some(42));
        assert_eq!(chat_request.request.model, "m");
    }

    fn conversation_items_on_disk(path: &std::path::Path) -> Vec<ConversationItem> {
        let text = std::fs::read_to_string(path).unwrap();
        text.lines()
            .filter(|line| !line.is_empty() && !line.starts_with(r#"{"schema_version""#))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn push_items_batch_commits_file_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let before = chat.items().await.unwrap();
        chat.push_items_batch(vec![
            ConversationItem::system_reminder("The user sent a message while you were working:"),
            ConversationItem::interjection_user("steer-me"),
        ])
        .await
        .unwrap();
        let items = chat.items().await.unwrap();
        assert_eq!(items.len(), before.len() + 2);
        assert!(matches!(
            &items[items.len() - 2],
            ConversationItem::SystemReminder(reminder)
                if reminder.content.contains("The user sent a message while you were working:")
        ));
        match &items[items.len() - 1] {
            ConversationItem::User(user) => {
                assert_eq!(user.content, "steer-me");
                assert_eq!(user.prompt_index, None);
                assert!(user.interjection);
            }
            other => panic!("{other:?}"),
        }
        let disk = conversation_items_on_disk(&path);
        assert_eq!(disk.len(), items.len());
        assert!(matches!(
            disk.last(),
            Some(ConversationItem::User(user))
                if user.content == "steer-me" && user.interjection
        ));
    }

    #[tokio::test]
    async fn push_items_batch_rewrite_failure_exposes_neither_item() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("keep".into()).await.unwrap();
        let before_items = chat.items().await.unwrap();
        let before_disk = std::fs::read(&path).unwrap();
        persist::fault::fail_atomic_replace_for(path.clone());
        let err = chat
            .push_items_batch(vec![
                ConversationItem::system_reminder(
                    "The user sent a message while you were working:",
                ),
                ConversationItem::interjection_user("orphan"),
            ])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("injected atomic replace failure"),
            "{err}"
        );
        let after_items = chat.items().await.unwrap();
        assert_eq!(after_items, before_items);
        assert!(!after_items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(reminder)
                if reminder.content.contains("The user sent a message while you were working:")
        )));
        assert!(!after_items.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "orphan"
        )));
        assert_eq!(std::fs::read(&path).unwrap(), before_disk);
        let disk_text = std::fs::read_to_string(&path).unwrap();
        assert!(!disk_text.contains("orphan"));
        assert!(!disk_text.contains("The user sent a message while you were working:"));
    }

    #[tokio::test]
    async fn push_items_batch_post_commit_reopen_failure_keeps_memory_and_disk_aligned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("keep".into()).await.unwrap();
        persist::fault::fail_reopen_after_rewrite_for(path.clone());
        chat.push_items_batch(vec![
            ConversationItem::system_reminder("The user sent a message while you were working:"),
            ConversationItem::interjection_user("steer-me"),
        ])
        .await
        .unwrap();
        let items = chat.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "steer-me" && user.interjection
        )));
        let disk = conversation_items_on_disk(&path);
        assert!(disk.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "steer-me" && user.interjection
        )));
        chat.push_user_message("after".into()).await.unwrap();
        let disk = conversation_items_on_disk(&path);
        assert!(
            disk.iter().any(|item| matches!(
                item,
                ConversationItem::User(user) if user.content == "after"
            )),
            "post-commit reopen recovery must append to the current JSONL, got {disk:?}"
        );
        assert!(disk.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "steer-me"
        )));
    }

    #[tokio::test]
    async fn injected_writer_rejects_atomic_batch_before_writing() {
        use std::pin::Pin;
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Poll};

        use tokio::io::AsyncWrite;

        struct RecordingWriter {
            buf: Arc<Mutex<Vec<u8>>>,
        }

        impl AsyncWrite for RecordingWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                self.buf
                    .lock()
                    .expect("recording writer")
                    .extend_from_slice(buf);
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let written = Arc::new(Mutex::new(Vec::new()));
        let chat = ChatStateHandle::spawn_with_writer(
            std::path::PathBuf::from("/tmp/unused-batch.jsonl"),
            RecordingWriter {
                buf: written.clone(),
            },
            "sys".into(),
        )
        .await
        .unwrap();
        let before_len = written.lock().expect("recording writer").len();
        let before_items = chat.items().await.unwrap();
        let before_usage = chat.usage_snapshot().await.unwrap();
        chat.push_items_batch(Vec::new()).await.unwrap();
        assert_eq!(written.lock().expect("recording writer").len(), before_len);
        assert_eq!(chat.items().await.unwrap(), before_items);
        assert_eq!(chat.usage_snapshot().await.unwrap(), before_usage);
        let err = chat
            .push_items_batch(vec![
                ConversationItem::system_reminder("reminder"),
                ConversationItem::interjection_user("steer-me"),
            ])
            .await
            .unwrap_err();
        assert!(matches!(err, crate::ChatError::AtomicBatchUnsupported));
        assert_eq!(
            written.lock().expect("recording writer").len(),
            before_len,
            "atomic batch must not write any bytes to an injected writer"
        );
        assert_eq!(chat.items().await.unwrap(), before_items);
    }

    fn tiny_png() -> Vec<u8> {
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0xE0, 0x51, 0xB2, 0x00, 0x00, 0x00, 0xA4, 0x00, 0x67, 0x98, 0xD0, 0xE0,
            0x98, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        PNG.to_vec()
    }

    #[tokio::test]
    async fn cloned_handles_share_image_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(chat.path(), path);
        assert_eq!(chat.persistent_path(), Some(path.clone()));

        let cloned = chat.clone();
        let left = chat.image_store().expect("file-backed store");
        let right = cloned.image_store().expect("cloned store");
        assert!(std::sync::Arc::ptr_eq(&left, &right));

        let fitted = protocol::fit_image(&tiny_png()).unwrap();
        let image_dir = crate::image_dir_for(&path);
        let existing = image_dir.join("existing.bin");
        let file = std::fs::File::create(&existing).unwrap();
        let room = 256 * 1024 * 1024 - fitted.bytes.len() as u64;
        file.set_len(room).unwrap();
        drop(file);

        let (first, second) = std::thread::scope(|scope| {
            let left_store = &left;
            let right_store = &right;
            let fitted = &fitted;
            let left_result = scope.spawn(|| left_store.store(fitted));
            let right_result = scope.spawn(|| right_store.store(fitted));
            (left_result.join().unwrap(), right_result.join().unwrap())
        });
        let mut stored = 0;
        let mut rejected = 0;
        for result in [&first, &second] {
            match result {
                Ok(_) => stored += 1,
                Err(message) if *message == "image storage full" => rejected += 1,
                Err(message) => panic!("unexpected store error: {message}"),
            }
        }
        assert_eq!(stored, 1, "{first:?} {second:?}");
        assert_eq!(rejected, 1, "{first:?} {second:?}");
    }

    #[tokio::test]
    async fn injected_writer_has_no_image_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("injected.jsonl");
        let chat =
            ChatStateHandle::spawn_with_writer(path.clone(), tokio::io::sink(), "sys".into())
                .await
                .unwrap();
        assert_eq!(chat.path(), path);
        assert!(chat.persistent_path().is_none());
        assert!(chat.image_store().is_none());
        let image_dir = crate::image_dir_for(&path);
        std::fs::create_dir(&image_dir).unwrap();
        assert!(chat.image_store().is_none());
        let names: Vec<_> = std::fs::read_dir(&image_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.is_empty(), "{names:?}");
    }

    #[tokio::test]
    async fn load_returns_persistent_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let loaded = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(loaded.path(), path);
        assert_eq!(loaded.persistent_path(), Some(path));
        assert!(loaded.image_store().is_some());
    }

    #[tokio::test]
    async fn image_store_open_failure_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let image_dir = crate::image_dir_for(&path);
        std::fs::write(&image_dir, b"blocked").unwrap();
        assert!(chat.image_store().is_none());
        std::fs::remove_file(&image_dir).unwrap();
        let opened = chat
            .image_store()
            .expect("open retries after a failed attempt");
        let again = chat.image_store().expect("successful open stays cached");
        assert!(std::sync::Arc::ptr_eq(&opened, &again));
        assert!(image_dir.is_dir());
    }

    #[tokio::test]
    async fn push_auto_title_if_unset_respects_manual_rename_existing_title_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto_title.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();

        let p1 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("hello".into(), p1)
            .await
            .unwrap();
        let epoch0 = chat.history_epoch().await.unwrap();

        // Stale expected_meta_count is rejected cleanly without mutating history.
        assert!(!chat
            .push_auto_title_if_unset("Should Be Rejected".into(), 1, epoch0)
            .await
            .unwrap());

        // Matching expected_meta_count and epoch with no blocking SessionMeta commits once.
        assert!(chat
            .push_auto_title_if_unset("Initial Auto Title".into(), 0, epoch0)
            .await
            .unwrap());

        // Re-attempting with the same stale count or even updated count is rejected because
        // a non-empty auto title already exists.
        assert!(!chat
            .push_auto_title_if_unset("Duplicate Auto Title".into(), 0, epoch0)
            .await
            .unwrap());
        assert!(!chat
            .push_auto_title_if_unset("Overwrite Existing Auto".into(), 1, epoch0)
            .await
            .unwrap());

        // Manual rename committed concurrently causes late auto-title (stale or fresh count) to fail.
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Manual Title".into()),
            manual: true,
            creation_source: None,
        }))
        .await
        .unwrap();
        assert!(!chat
            .push_auto_title_if_unset("Late Auto Overwrite".into(), 0, epoch0)
            .await
            .unwrap());
        assert!(!chat
            .push_auto_title_if_unset("Late Auto Overwrite 2".into(), 2, epoch0)
            .await
            .unwrap());

        // Fresh session simulating `/rename --reset` committed while title generation is in flight.
        let reset_path = dir.path().join("auto_title_reset.jsonl");
        let reset_chat = ChatStateHandle::spawn(reset_path.clone(), "sys".into())
            .await
            .unwrap();
        let r1 = reset_chat.reserve_prompt_index().await.unwrap();
        reset_chat
            .push_indexed_user_message("fix auth".into(), r1)
            .await
            .unwrap();
        let reset_ctx = reset_chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("title context");
        assert_eq!(reset_ctx.meta_count, 0);

        // User runs `/rename --reset` while background generation runs.
        reset_chat
            .push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: None,
            }))
            .await
            .unwrap();

        // Late auto-title with pre-reset snapshot count MUST return Ok(false).
        assert!(!reset_chat
            .push_auto_title_if_unset(
                "Stale Auto After Reset".into(),
                reset_ctx.meta_count,
                reset_ctx.history_epoch,
            )
            .await
            .unwrap());

        // Whitespace-only auto title also returns Ok(false).
        assert!(!reset_chat
            .push_auto_title_if_unset("   ".into(), 1, reset_ctx.history_epoch)
            .await
            .unwrap());

        let items = chat.items().await.unwrap();
        let titles: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => Some((meta.title.clone(), meta.manual)),
                _ => None,
            })
            .collect();
        assert_eq!(
            titles,
            vec![
                (Some("Initial Auto Title".to_string()), false),
                (Some("Manual Title".to_string()), true),
            ]
        );

        let reset_items = reset_chat.items().await.unwrap();
        let reset_titles: Vec<_> = reset_items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => Some((meta.title.clone(), meta.manual)),
                _ => None,
            })
            .collect();
        assert_eq!(reset_titles, vec![(None, false)]);
    }

    #[tokio::test]
    async fn push_auto_title_if_unset_rejects_stale_title_after_rewind_with_same_meta_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto_title_rewind.jsonl");
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();

        let p1 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("old branch task".into(), p1)
            .await
            .unwrap();
        let before = chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("initial title context");
        assert_eq!(before.meta_count, 0);

        // Simulate rewind replacing items while SessionMeta count stays 0.
        let mut replacement = vec![ConversationItem::system("sys")];
        let p2 = chat.reserve_prompt_index().await.unwrap();
        replacement.push(ConversationItem::User(protocol::UserItem {
            content: "new branch task".into(),
            images: vec![],
            prompt_index: Some(p2),
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        }));
        chat.replace_items(replacement).await.unwrap();
        let after = chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("rewound title context");
        assert_eq!(after.meta_count, 0);
        assert_ne!(after.history_epoch, before.history_epoch);

        // Old title generated before rewind MUST be rejected despite matching meta_count=0.
        assert!(!chat
            .push_auto_title_if_unset(
                "Old Branch Stale Title".into(),
                before.meta_count,
                before.history_epoch,
            )
            .await
            .unwrap());

        // New title for the post-rewind history succeeds cleanly.
        assert!(chat
            .push_auto_title_if_unset(
                "New Branch Title".into(),
                after.meta_count,
                after.history_epoch,
            )
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn auto_title_context_excludes_rejected_turns_and_skips_when_title_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto_title_excluded.jsonl");
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();

        let p1 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("kept turn".into(), p1)
            .await
            .unwrap();
        let p2 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("rejected secret turn".into(), p2)
            .await
            .unwrap();
        chat.associate_prompt_id("turn-2", p2).await.unwrap();
        chat.exclude_turn_from_model_context("turn-2")
            .await
            .unwrap();

        let ctx = chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("context should keep non-excluded turn");
        let texts: Vec<String> = ctx
            .dialog_items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) => Some(u.content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["kept turn".to_string()]);

        assert!(chat
            .push_auto_title_if_unset("Kept Turn Title".into(), ctx.meta_count, ctx.history_epoch)
            .await
            .unwrap());
        assert!(chat.auto_title_context(40).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rename_reset_blocks_later_turns_and_steer_inside_excluded_turn_stays_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto_title_reset_and_steer.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();

        let p1 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("kept turn".into(), p1)
            .await
            .unwrap();
        let before_reset = chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("title context before reset");
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: None,
            manual: false,
            creation_source: None,
        }))
        .await
        .unwrap();
        // `/rename --reset` before any auto-title must consistently suppress future auto-titles.
        assert!(chat.auto_title_context(40).await.unwrap().is_none());
        assert!(!chat
            .push_auto_title_if_unset("Blocked After Reset".into(), 1, before_reset.history_epoch,)
            .await
            .unwrap());
        // Now verify excluded turn with an interjection (`steer`) stays skipped.
        let excl_path = dir.path().join("auto_title_excluded_steer.jsonl");
        let excl_chat = ChatStateHandle::spawn(excl_path, "sys".into())
            .await
            .unwrap();
        let k1 = excl_chat.reserve_prompt_index().await.unwrap();
        excl_chat
            .push_indexed_user_message("safe turn".into(), k1)
            .await
            .unwrap();
        let k2 = excl_chat.reserve_prompt_index().await.unwrap();
        excl_chat
            .push_indexed_user_message("excluded outer".into(), k2)
            .await
            .unwrap();
        excl_chat
            .push_item(ConversationItem::User(protocol::UserItem {
                content: "excluded steer interjection".into(),
                images: vec![],
                prompt_index: None,
                skill_invocation: None,
                created_at: None,
                interjection: true,
                client_message: None,
                user_authored_text: Some("excluded steer interjection".into()),
            }))
            .await
            .unwrap();
        excl_chat
            .push_item(ConversationItem::assistant(
                "excluded assistant reply",
                vec![],
            ))
            .await
            .unwrap();
        excl_chat
            .associate_prompt_id("turn-excl", k2)
            .await
            .unwrap();
        excl_chat
            .exclude_turn_from_model_context("turn-excl")
            .await
            .unwrap();

        let ctx = excl_chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("context should keep safe turn");
        let rendered: Vec<String> = ctx
            .dialog_items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) => Some(u.content.clone()),
                ConversationItem::Assistant(a) => Some(a.content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(rendered, vec!["safe turn".to_string()]);

        // P2-3: Long single turn with >=40 assistant messages still preserves the User prompt.
        let long_path = dir.path().join("long_turn_title.jsonl");
        let long_chat = ChatStateHandle::spawn(long_path, "sys".into())
            .await
            .unwrap();
        let lp = long_chat.reserve_prompt_index().await.unwrap();
        long_chat
            .push_indexed_user_message("refactor auth module".into(), lp)
            .await
            .unwrap();
        for idx in 0..45 {
            long_chat
                .push_item(ConversationItem::assistant(
                    format!("step {idx} progress note"),
                    vec![],
                ))
                .await
                .unwrap();
        }
        let long_ctx = long_chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("long turn must preserve user prompt");
        assert!(
            matches!(long_ctx.dialog_items.first(), Some(ConversationItem::User(u)) if u.content == "refactor auth module"),
            "expected preserved user prompt at front: {:?}",
            long_ctx.dialog_items.first()
        );

        // P1-6: AutoTitleContext enforces ContentBudget and releases reservation on drop.
        let bounded_path = dir.path().join("auto_title_budget.jsonl");
        let budget = std::sync::Arc::new(protocol::ContentBudget::new(64, 64 * 1024));
        let bounded_chat = ChatStateHandle::spawn_with_environment_budget(
            bounded_path,
            "sys".into(),
            None,
            Some(std::sync::Arc::clone(&budget)),
        )
        .await
        .unwrap();
        let bp = bounded_chat.reserve_prompt_index().await.unwrap();
        let big_msg = "x".repeat(2000);
        bounded_chat
            .push_indexed_user_message(big_msg, bp)
            .await
            .unwrap();
        // Occupy enough remaining budget so cloning big_msg for AutoTitleContext exceeds max_bytes.
        let snap = budget.snapshot();
        let remaining = snap.max_bytes.saturating_sub(snap.bytes);
        let hold = budget
            .try_reserve(0, remaining.saturating_sub(500))
            .unwrap();
        let err = bounded_chat
            .auto_title_context(40)
            .await
            .expect_err("over-budget AutoTitleContext must return ContentBudgetExceeded");
        assert!(
            matches!(err, crate::ChatError::ContentBudgetExceeded),
            "{err:?}"
        );
        drop(hold);
        let ctx_ok = bounded_chat
            .auto_title_context(40)
            .await
            .unwrap()
            .expect("AutoTitleContext succeeds once budget is available");
        let used_with_ctx = budget.snapshot().bytes;
        drop(ctx_ok);
        let used_after_drop = budget.snapshot().bytes;
        assert!(
            used_after_drop < used_with_ctx,
            "AutoTitleContext drop must release its ContentBudget reservation: before={used_with_ctx}, after={used_after_drop}"
        );
    }
}
