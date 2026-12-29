use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use protocol::{
    AgentMessageItem, AgentMessageReceipt, BackgroundTaskNoticeDraft, BackgroundTaskNoticeItem,
    BackgroundTaskNoticeReceipt, ClientMessageMeta, ConversationItem, RouteItem, TokenUsage,
    UserItem,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use crate::client_content::{self, PreparedContent, PromptAccepted, PromptInsertError};
use crate::commands::{ChatCommand, ChatRequest, RewindPrepareInfo};
use crate::history_items::HistoryItems;
use crate::lease::SessionWriteLease;
use crate::persist;
use crate::readonly_results::RequestProjection;
use crate::usage::{
    agent_message_dedup_key, bg_task_notice_key, estimate_items_tokens, is_provider_output_item,
    meta_path_for, read_meta, write_meta_atomic, NoticeBook, SessionMeta, TokenLedger,
};
use crate::{
    retained_compaction_summary, CacheLineage, ChatError, ChatResult, CommittedCompaction,
    CompactCommitBudget, CompactSnapshot, RequestAnchor,
};

struct ReapHistoryWriter {
    join: std::thread::JoinHandle<()>,
    finished: Arc<std::sync::atomic::AtomicBool>,
    lease: Option<Arc<SessionWriteLease>>,
}

// Initialized successfully before any writer is started. The process-owned
// worker never shuts down and never waits for IO while holding the queue lock.
// Drop only transfers ownership; explicit shutdown remains the stop receipt.
struct WriterReaper {
    queue: Mutex<std::collections::VecDeque<ReapHistoryWriter>>,
    ready: std::sync::Condvar,
}

impl WriterReaper {
    fn shared() -> ChatResult<Arc<Self>> {
        // Cache only successful startup. A transient OS thread-creation error
        // leaves the slot empty, so the next real writer can retry safely.
        static REAPER: Mutex<Option<Arc<WriterReaper>>> = Mutex::new(None);
        let mut existing = REAPER.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(reaper) = existing.as_ref() {
            return Ok(Arc::clone(reaper));
        }
        if persist::take_fail_history_reaper_start() {
            return Err(ChatError::PersistenceFailed(
                "injected history reaper thread creation failure".into(),
            ));
        }
        let reaper = Arc::new(Self {
            queue: Mutex::new(std::collections::VecDeque::new()),
            ready: std::sync::Condvar::new(),
        });
        let worker = Arc::clone(&reaper);
        std::thread::Builder::new()
            .name("chat-history-reaper".into())
            .spawn(move || {
                loop {
                    let job = {
                        let mut queue = worker
                            .queue
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        loop {
                            if let Some(index) = queue.iter().position(|job| {
                                job.finished.load(std::sync::atomic::Ordering::Acquire)
                            }) {
                                break queue.remove(index).expect("existing writer job");
                            }
                            queue = worker
                                .ready
                                .wait(queue)
                                .unwrap_or_else(|error| error.into_inner());
                        }
                    };
                    // Join has completed before either the panic payload or lease
                    // can be dropped. A hostile panic payload cannot kill reaping.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        drop(job.join.join())
                    }));
                    drop(job.lease);
                }
            })
            .map_err(|error| ChatError::PersistenceFailed(error.to_string()))?;
        *existing = Some(Arc::clone(&reaper));
        Ok(reaper)
    }
    fn enqueue(&self, job: ReapHistoryWriter) {
        self.queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(job);
        self.ready.notify_one();
    }
}

// This signal makes a job eligible for join; it is never a stop receipt.
// It is dropped after the owned runtime and IO state, including on unwind.
struct WriterFinished {
    reaper: Arc<WriterReaper>,
    finished: Arc<std::sync::atomic::AtomicBool>,
}
impl Drop for WriterFinished {
    fn drop(&mut self) {
        let _queue = self
            .reaper
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
        self.reaper.ready.notify_one();
    }
}

/// Joins the history writer, then drops the last lease clone.
///
/// The writer thread drops the transcript file before its lease clone. This
/// guard drops the remaining clone only after `join`, so the advisory lock
/// outlives the writer.
pub(crate) struct WriterSupervisor {
    pub(crate) close_gate: tokio::sync::Mutex<()>,
    close_receipt: Mutex<Option<Result<(), &'static str>>>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
    lease: Mutex<Option<Arc<SessionWriteLease>>>,
    reaper: Arc<WriterReaper>,
    finished: Arc<std::sync::atomic::AtomicBool>,
}

impl WriterSupervisor {
    #[cfg(unix)]
    pub(crate) fn image_staging_lease(&self) -> Option<Arc<SessionWriteLease>> {
        let lease = self.lease.lock().unwrap_or_else(|error| error.into_inner());
        if self.finished.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        lease.clone()
    }

    #[cfg(all(unix, test))]
    pub(crate) fn image_staging_shares_lease(&self, cloned: &Arc<SessionWriteLease>) -> bool {
        self.lease
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|lease| Arc::ptr_eq(lease, cloned))
    }

    pub(crate) fn join_and_release(&self) -> ChatResult<()> {
        self.join_raw()
            .map_err(|message| ChatError::PersistenceFailed(message.into()))
    }

    fn join_raw(&self) -> Result<(), &'static str> {
        // A cancelled shutdown waiter releases close_gate while its blocking
        // join still runs. Serialize the actual join and its cached result.
        let mut receipt = self
            .close_receipt
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(result) = receipt.as_ref() {
            return *result;
        }
        let join = self
            .join
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if join.is_some() {
            if let Some(lease) = self
                .lease
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
            {
                crate::lease::pause_history_join(lease.session_path());
            }
        }
        let joined = join.map(|join| join.join());
        self.lease
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let result = if joined.is_some_and(|result| result.is_err()) {
            Err("history writer panicked during shutdown")
        } else {
            Ok(())
        };
        *receipt = Some(result);
        result
    }
}

impl Drop for WriterSupervisor {
    fn drop(&mut self) {
        let join = self
            .join
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let lease = self
            .lease
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(join) = join {
            self.reaper.enqueue(ReapHistoryWriter {
                join,
                lease,
                finished: Arc::clone(&self.finished),
            });
        }
    }
}

/// A process-local shared cache candidate for a single logical session.
#[derive(Clone)]
pub struct PendingTaskCacheKey(Arc<Mutex<Option<String>>>);

impl std::fmt::Debug for PendingTaskCacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingTaskCacheKey(<redacted>)")
    }
}

impl PendingTaskCacheKey {
    /// Retain a candidate until the session writer commits it to metadata.
    pub fn new(raw: String) -> Self {
        Self(Arc::new(Mutex::new(Some(raw))))
    }

    fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn consume(&self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }
}

#[derive(Default)]
struct MetaWriteState {
    tool_waits: crate::tool_wait::ToolWaits,
    // A native streamed read can request permission before the assistant
    // exists. Its token lives only until that sample commits or the wait ends.
    streamed_approvals: std::collections::BTreeMap<u64, crate::tool_wait::WaitCall>,
    dirty: bool,
    cache_lineage: CacheLineage,
}

pub(crate) struct WriterInitialState {
    pub(crate) archive_failed: bool,
    pub(crate) legacy_archive: bool,
    pub(crate) items: HistoryItems,
    pub(crate) rewind_history: HistoryItems,
    pub(crate) ledger: TokenLedger,
    pub(crate) next_prompt_index: u64,
    pub(crate) history_epoch: u64,
    pub(crate) notices: NoticeBook,
    pub(crate) cache_lineage: CacheLineage,
}

/// Move a file-backed writer onto its own thread. The lease is acquired by the
/// caller and is not acquired again here.
pub(crate) async fn spawn_supervised(
    lease: SessionWriteLease,
    mut persistence: ChatPersistence,
    state: WriterInitialState,
    cmd_rx: mpsc::UnboundedReceiver<ChatCommand>,
) -> ChatResult<Arc<WriterSupervisor>> {
    // Preserve durable bootstrap and append semantics on the original fd.
    // The read-only identity probe cannot write into a replaced path.
    if let ChatPersistence::File { path, writer, .. } = &mut persistence {
        use tokio::io::AsyncWriteExt;
        writer.flush().await?;
        writer.sync_data().await?;
        if persist::take_fail_history_sync(path) {
            return Err(std::io::Error::other("injected history bootstrap sync failure").into());
        }
        writer.prepare_history_append(path)?;
    } else {
        return Err(ChatError::PersistenceFailed(
            "supervised history writer requires a file".into(),
        ));
    }
    let reaper = WriterReaper::shared()?;
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_budget = match &persistence {
        ChatPersistence::File { writer, .. } => writer
            .history_budget()
            .expect("supervised direct history writer"),
        ChatPersistence::Injected(_) | ChatPersistence::Poisoned { .. } => {
            unreachable!("validated file writer")
        }
    };
    let thread_finished = WriterFinished {
        reaper: Arc::clone(&reaper),
        finished: Arc::clone(&finished),
    };
    let lease = Arc::new(lease);
    let thread_lease = Arc::clone(&lease);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let join = std::thread::Builder::new()
        .name("chat-history-writer".into())
        .spawn(move || {
            let _finished = thread_finished;
            let runtime = runtime;
            persist::on_history_io_lane(thread_budget, || {
                runtime.block_on(run(Some(thread_lease), persistence, state, cmd_rx))
            });
        })
        .map_err(ChatError::from)?;
    Ok(Arc::new(WriterSupervisor {
        close_gate: tokio::sync::Mutex::new(()),
        close_receipt: Mutex::new(None),
        join: Mutex::new(Some(join)),
        lease: Mutex::new(Some(lease)),
        reaper,
        finished,
    }))
}

pub(crate) enum ChatPersistence {
    File {
        path: PathBuf,
        writer: persist::PrivateFile,
        format: persist::PersistenceFormat,
        version_floor: u32,
        watermark: Option<crate::IdentityWatermark>,
        prepend_record_separator: bool,
        /// Newline-terminated lines `read_jsonl` could not parse. Not items.
        skipped_raw_lines: Vec<Vec<u8>>,
    },
    Poisoned {
        path: PathBuf,
    },
    Injected(Box<dyn AsyncWrite + Unpin + Send>),
}

struct RewindPause {
    waits_changed: bool,
    notices: NoticeBook,
    txn_id: String,
    conversation_tmp: PathBuf,
    meta_tmp: PathBuf,
    history_tmp: PathBuf,
    new_items: HistoryItems,
    new_ledger: TokenLedger,
    malformed_tail: Option<persist::RawTailSpan>,
}

impl ChatPersistence {
    fn is_v4(&self) -> bool {
        match self {
            Self::File {
                version_floor,
                format,
                watermark,
                ..
            } => {
                *version_floor >= persist::JSONL_SCHEMA_VERSION
                    || *format == persist::PersistenceFormat::SchemaV4
                    || watermark.is_some()
            }
            Self::Injected(_) | Self::Poisoned { .. } => false,
        }
    }

    fn version_floor(&self) -> u32 {
        match self {
            Self::File { version_floor, .. } => *version_floor,
            Self::Injected(_) | Self::Poisoned { .. } => 0,
        }
    }

    fn watermark(&self) -> Option<&crate::IdentityWatermark> {
        match self {
            Self::File { watermark, .. } => watermark.as_ref(),
            Self::Injected(_) | Self::Poisoned { .. } => None,
        }
    }

    fn advance_watermark(&mut self, candidate: crate::IdentityWatermark) {
        if let Self::File {
            version_floor,
            watermark,
            format,
            ..
        } = self
        {
            *version_floor = (*version_floor).max(persist::JSONL_SCHEMA_VERSION);
            *format = persist::PersistenceFormat::SchemaV4;
            match watermark {
                Some(existing) => {
                    existing.next_sequence = existing.next_sequence.max(candidate.next_sequence);
                    existing.history_epoch = existing.history_epoch.max(candidate.history_epoch);
                }
                None => {
                    *watermark = Some(candidate);
                }
            }
        }
    }

    fn sync_watermark_epoch(&mut self, epoch: u64) {
        if let Self::File {
            watermark: Some(wm),
            ..
        } = self
        {
            wm.history_epoch = epoch;
        }
    }

    fn verify_first_raw_append(&mut self) -> ChatResult<()> {
        if let Self::File {
            path,
            writer,
            prepend_record_separator,
            ..
        } = self
        {
            persist::verify_first_raw_append(path, writer, prepend_record_separator)?;
        }
        Ok(())
    }

    async fn flush_sync(&mut self) -> ChatResult<()> {
        match self {
            Self::File { writer, .. } => {
                use tokio::io::AsyncWriteExt;
                writer.flush().await?;
                writer.sync_data().await?;
                Ok(())
            }
            Self::Poisoned { .. } | Self::Injected(_) => Ok(()),
        }
    }

    async fn append_owned(
        &mut self,
        item: &ConversationItem,
        binding: Option<&crate::ToolResultBinding>,
        workspace: &Arc<protocol::ContentWorkspace>,
    ) -> ChatResult<()> {
        use tokio::io::AsyncWriteExt;
        let encoded = persist::serialize_jsonl_item_with_binding_owned(item, binding, workspace)?;
        self.verify_first_raw_append()?;
        match self {
            Self::File {
                path,
                writer,
                prepend_record_separator,
                ..
            } => {
                if *prepend_record_separator {
                    writer.write_all(b"\n").await?;
                }
                if persist::take_short_append(path) {
                    writer
                        .write_all(&encoded.line[..encoded.line.len() / 2])
                        .await?;
                    writer.flush().await?;
                    return Err(ChatError::Io(std::io::Error::other("injected short write")));
                }
                writer.write_all(&encoded.line).await?;
                crate::lease::pause_history_write(path);
                writer.flush().await?;
                *prepend_record_separator = false;
                writer.verify_history_path(path)?;
                writer.mark_raw_tail_sealed();
            }
            Self::Injected(writer) => {
                writer.write_all(&encoded.line).await?;
                writer.flush().await?;
            }
            Self::Poisoned { .. } => {
                return Err(ChatError::PersistenceFailed(
                    "session persistence writer is closed".into(),
                ));
            }
        }
        Ok(())
    }

    async fn append(&mut self, item: &ConversationItem) -> ChatResult<()> {
        self.append_with_binding(item, None).await
    }

    async fn append_with_binding(
        &mut self,
        item: &ConversationItem,
        binding: Option<&crate::ToolResultBinding>,
    ) -> ChatResult<()> {
        self.verify_first_raw_append()?;
        self.append_after_tail_validation(item, binding).await
    }

    async fn append_after_tail_validation(
        &mut self,
        item: &ConversationItem,
        binding: Option<&crate::ToolResultBinding>,
    ) -> ChatResult<()> {
        match self {
            Self::File {
                path,
                writer,
                prepend_record_separator,
                ..
            } => {
                if persist::take_short_append(path) {
                    return persist::write_file_short_item_with_binding(
                        writer,
                        item,
                        binding,
                        *prepend_record_separator,
                    )
                    .await;
                }
                persist::write_file_item_with_binding(
                    path,
                    writer,
                    item,
                    binding,
                    *prepend_record_separator,
                )
                .await?;
                *prepend_record_separator = false;
                writer.verify_history_path(path)?;
                writer.mark_raw_tail_sealed();
                Ok(())
            }
            Self::Injected(writer) => {
                persist::write_item_with_binding_after_separator(
                    writer.as_mut(),
                    item,
                    binding,
                    false,
                )
                .await
            }
            Self::Poisoned { .. } => Err(ChatError::PersistenceFailed(
                "session persistence writer is closed".into(),
            )),
        }
    }

    async fn rewrite(&mut self, items: &HistoryItems) -> Result<(), BatchRewriteError> {
        self.rewrite_guarded(items, None, None, None).await
    }

    async fn rewrite_guarded(
        &mut self,
        items: &HistoryItems,
        precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
        admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
        commit: Option<crate::commands::HistoryCommit>,
    ) -> Result<(), BatchRewriteError> {
        self.rewrite_guarded_v4(items, None, None, precondition, admit, commit)
            .await
    }

    async fn rewrite_guarded_v4(
        &mut self,
        items: &HistoryItems,
        version_floor_override: Option<u32>,
        watermark_override: Option<&crate::IdentityWatermark>,
        precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
        admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
        commit: Option<crate::commands::HistoryCommit>,
    ) -> Result<(), BatchRewriteError> {
        match self {
            Self::File {
                path,
                writer,
                format,
                version_floor,
                watermark,
                prepend_record_separator,
                skipped_raw_lines,
            } => {
                writer
                    .verify_history_path(path)
                    .map_err(|err| BatchRewriteError::Uncommitted(err.into()))?;
                let commit = writer
                    .guard_history_commit(commit)
                    .map_err(|err| BatchRewriteError::Uncommitted(err.into()))?;
                let effective_floor = version_floor_override.unwrap_or(*version_floor);
                let effective_wm = watermark_override.or(watermark.as_ref());
                let tool_batches = items.tool_batches_vec();
                let tool_result_bindings = items.tool_result_bindings_vec();
                let v4_view = persist::V4WriteView {
                    version_floor: effective_floor,
                    watermark: effective_wm,
                    tool_batches: &tool_batches,
                    tool_result_bindings: &tool_result_bindings,
                };
                let effective_version = v4_view.effective_version(items);
                // Compact, rewind, and the first sample commit replace items.
                // These lines are not items, so keep them instead of guessing
                // that they belonged to the dropped prefix.
                let (replacement, rewritten_tail) =
                    persist::write_jsonl_file_atomic_keeping_raw_and_tail_if_v4(
                        path,
                        items,
                        skipped_raw_lines,
                        writer.raw_tail().map(|span| (&*writer, span)),
                        precondition,
                        admit,
                        commit,
                        Some(v4_view),
                    )
                    .await
                    .map_err(BatchRewriteError::Uncommitted)?;
                *format = persist::PersistenceFormat::from_schema_version(effective_version);
                if effective_version == persist::JSONL_SCHEMA_VERSION {
                    skipped_raw_lines.clear();
                }
                *prepend_record_separator = false;
                if let Some(replacement) = replacement {
                    *writer = replacement;
                    crate::lease::pause_waiting_writer_installed(path).await;
                    return Ok(());
                }
                if persist::take_fail_reopen_after_rewrite(path) {
                    return Err(BatchRewriteError::Committed(
                        ChatError::PersistenceFailed("injected reopen after rewrite".into()),
                        rewritten_tail,
                    ));
                }
                match persist::open_private_append_with_tail(path, rewritten_tail).await {
                    Ok(file) => {
                        *writer = file;
                        Ok(())
                    }
                    Err(err) => Err(BatchRewriteError::Committed(err, rewritten_tail)),
                }
            }
            Self::Poisoned { .. } => Err(BatchRewriteError::Uncommitted(
                ChatError::PersistenceFailed("session persistence writer is closed".into()),
            )),
            Self::Injected(_) => Err(BatchRewriteError::Uncommitted(
                ChatError::AtomicBatchUnsupported,
            )),
        }
    }

    async fn reopen_file_writer_with_tail(
        &mut self,
        tail: Option<persist::RawTailSpan>,
    ) -> ChatResult<()> {
        match self {
            Self::File { path, writer, .. } => {
                if persist::take_fail_reopen_after_rewrite(path) {
                    return Err(ChatError::PersistenceFailed(
                        "injected reopen after rewrite".into(),
                    ));
                }
                *writer = persist::open_private_append_with_tail(path, tail).await?;
                Ok(())
            }
            Self::Poisoned { .. } => Err(ChatError::PersistenceFailed(
                "session persistence writer is closed".into(),
            )),
            Self::Injected(_) => Err(ChatError::PersistenceFailed(
                "cannot reopen an injected append-only writer".into(),
            )),
        }
    }

    fn session_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::File { path, .. } | Self::Poisoned { path } => Some(path),
            Self::Injected(_) => None,
        }
    }
}

fn close_and_drain_close_waiters(cmd_rx: &mut mpsc::UnboundedReceiver<ChatCommand>) {
    cmd_rx.close();
    while let Ok(queued) = cmd_rx.try_recv() {
        match queued {
            ChatCommand::CloseWriter { reply } => {
                let _ = reply.send(Ok(()));
            }
            _ => drop(queued),
        }
    }
}

pub(crate) async fn run(
    // Dropped after `persistence`, so the transcript fd closes before this lease clone.
    _writer_lease: Option<Arc<SessionWriteLease>>,
    mut persistence: ChatPersistence,
    state: WriterInitialState,
    mut cmd_rx: mpsc::UnboundedReceiver<ChatCommand>,
) {
    let WriterInitialState {
        archive_failed,
        mut legacy_archive,
        mut items,
        mut rewind_history,
        mut ledger,
        mut next_prompt_index,
        mut history_epoch,
        mut notices,
        cache_lineage,
    } = state;
    let mut deleting = false;
    let mut failed: Option<String> = None;
    let mut pending_native: Option<
        Arc<tokio::sync::Mutex<crate::native_append::NativeAppendState>>,
    > = None;
    let mut meta_state = MetaWriteState {
        cache_lineage,
        ..Default::default()
    };
    let mut pending_task_cache_key = None;
    let mut rewind_pause: Option<RewindPause> = None;
    let mut extension_context = RequestExtension::default();
    let mut compact_revision = 0u64;
    let mut fork_boundary: Option<crate::compact::ForkBoundary> = None;
    let mut boundary = persistence
        .session_path()
        .map(crate::model_context::ModelContextBoundary::load)
        .unwrap_or_default();

    let mut result_claims = ResultClaims::default();
    while let Some(cmd) = cmd_rx.recv().await {
        result_claims.retain(|id, _| notices.pending_results.contains_key(id));
        let funded = fund_results(&items, &notices, &mut result_claims);

        // A prepared delete is terminal for admission. Retain the actual writer
        // lease until the lifecycle owner confirms shutdown, including retries.
        if deleting
            && !matches!(
                &cmd,
                ChatCommand::PrepareDelete { .. } | ChatCommand::CloseWriter { .. }
            )
        {
            drop(cmd);
            continue;
        }
        let append_start = items.len();
        // Archives are published independently of the active transcript. Upgrade
        // only a known legacy archive, on demand, including after a restart.
        let mut ensure_archive = || -> ChatResult<()> {
            if legacy_archive && persistence.is_v4() {
                upgrade_legacy_archive(
                    &mut persistence,
                    &mut rewind_history,
                    &items,
                    history_epoch,
                )?;
                legacy_archive = false;
            }
            Ok(())
        };
        match cmd {
            ChatCommand::FreezeForFork {
                budget,
                release,
                reply,
            } => {
                let result = async {
                    if failed.is_some() || rewind_pause.is_some() {
                        return Err(ChatError::ConcurrentMutation);
                    }
                    persistence.flush_sync().await?;
                    let path = persistence
                        .session_path()
                        .ok_or_else(|| ChatError::PersistenceFailed("ephemeral history".into()))?;
                    crate::session_transactions::check_session_admission(path)?;
                    let content = crate::SessionTransactions::reserve_fork_history(path, &budget)?;
                    let transcript = persist::read_jsonl_transcript(path)?;
                    Ok((transcript.items, transcript.skipped_raw_lines, content))
                }
                .await;
                let frozen = result.is_ok();
                if reply.send(result).is_ok() && frozen {
                    let _ = release.await;
                }
            }
            ChatCommand::PrepareDelete { reply } => {
                let result = async {
                    if rewind_pause.is_some() || pending_native.is_some() {
                        return Err(ChatError::ConcurrentMutation);
                    }
                    let lease = _writer_lease.as_ref().ok_or_else(|| {
                        ChatError::PersistenceFailed("delete needs a persistent writer".into())
                    })?;
                    #[cfg(unix)]
                    let image_delete = (!deleting)
                        .then(|| lease.begin_image_delete())
                        .transpose()?;
                    persistence.flush_sync().await?;
                    let (result, published) =
                        crate::session_transactions::prepare_owned_delete(lease);
                    if published {
                        #[cfg(unix)]
                        if let Some(image_delete) = image_delete {
                            image_delete.commit();
                        }
                        deleting = true;
                    } else {
                        #[cfg(unix)]
                        drop(image_delete);
                    }
                    result?;
                    Ok(crate::DeleteGuard::from_writer(std::sync::Arc::clone(
                        lease,
                    )))
                }
                .await;
                let _ = reply.send(result);
            }
            ChatCommand::ReplayAllocationBound { limit, reply } => {
                if ensure_archive().is_err() {
                    let _ = reply.send(usize::MAX);
                    continue;
                }
                let items_batches = items.tool_batches_vec();
                let items_bindings = items.tool_result_bindings_vec();
                let rewind_batches = rewind_history.tool_batches_vec();
                let rewind_bindings = rewind_history.tool_result_bindings_vec();
                let bound = crate::projection::allocation_bound(
                    &(
                        &items[..],
                        &rewind_history[..],
                        &items_batches,
                        &items_bindings,
                        &rewind_batches,
                        &rewind_bindings,
                    ),
                    limit,
                );
                let _ = reply.send(bound);
            }
            ChatCommand::ClientSequence { reply } => {
                let sequence = items
                    .iter()
                    .chain(rewind_history.iter())
                    .filter_map(|item| {
                        let ConversationItem::User(user) = item else {
                            return None;
                        };
                        let id = &user.client_message.as_ref()?.message_id;
                        id.strip_prefix("p-")
                            .or_else(|| id.strip_prefix('u'))?
                            .parse::<u64>()
                            .ok()
                    })
                    .max()
                    .unwrap_or(0);
                let _ = reply.send(sequence);
            }
            ChatCommand::ForkSession {
                children,
                transactions,
                target,
                creation_source,
                reply,
            } => {
                let result = async {
                    if failed.is_some() || rewind_pause.is_some() {
                        return Err(ChatError::PersistenceFailed(
                            "history is not at a safe snapshot point".into(),
                        ));
                    }
                    persistence.flush_sync().await?;
                    let path = persistence.session_path().ok_or_else(|| {
                        ChatError::PersistenceFailed("ephemeral session cannot be forked".into())
                    })?;
                    let _content = crate::SessionTransactions::reserve_fork_history(
                        path,
                        &transactions.content_budget(),
                    )?;
                    let transcript = persist::read_jsonl_transcript(path)?;
                    transactions
                        .fork_prefix_tree_with_creation_source(
                            path,
                            transcript.items,
                            transcript.skipped_raw_lines,
                            target,
                            children,
                            creation_source,
                        )
                        .await
                }
                .await;
                let _ = reply.send(result);
            }
            ChatCommand::CloseWriter { reply } => {
                let result = if pending_native.is_some() {
                    Err(ChatError::PersistenceFailed(
                        "original native append awaiting recovery".into(),
                    ))
                } else {
                    persistence.flush_sync().await.and_then(|()| {
                        if let Some(message) = persistence
                            .session_path()
                            .and_then(persist::take_fail_history_close)
                        {
                            Err(std::io::Error::other(message).into())
                        } else {
                            Ok(())
                        }
                    })
                };
                let stop = result.is_ok();
                if stop {
                    if let Some(path) = persistence.session_path() {
                        crate::lease::pause_history_close(path);
                    }
                    close_and_drain_close_waiters(&mut cmd_rx);
                    let _ = reply.send(result);
                    break;
                }
                let _ = reply.send(result);
            }
            ChatCommand::ResumeNativeAppend { request, reply } => {
                let mut original = request.lock().await;
                let result = if let Some(receipt) = original.committed() {
                    Ok(receipt)
                } else if rewind_pause.is_some()
                    || pending_native
                        .as_ref()
                        .is_some_and(|pending| !Arc::ptr_eq(pending, &request))
                    || (failed.is_some() && pending_native.is_none())
                    || (pending_native.is_none() && persistence.verify_first_raw_append().is_err())
                    || items
                        .attach_native_budget(original.budget())
                        .and_then(|()| {
                            if items.funded_capacity() {
                                if let Some(credit) = original.take_history_credit() {
                                    items.supply_growth(credit)?;
                                }
                            }
                            items.prepare_capacity(1)
                        })
                        .is_err()
                {
                    Err(crate::NativeAppendError::Blocked)
                } else {
                    // Flush quiesces all existing Tokio file IO before a sync
                    // descriptor examines or completes the original row.
                    let result = match &mut persistence {
                        ChatPersistence::File { path, writer, .. } => {
                            use tokio::io::AsyncWriteExt;
                            crate::lease::pause_native_append(path).await;
                            match writer.flush().await {
                                Ok(()) => match writer.metadata().await {
                                    Ok(metadata) => {
                                        original.attempt(path, &metadata, history_epoch, &items)
                                    }
                                    Err(error) => Err(crate::NativeAppendError::Io {
                                        phase: crate::NativeAppendPhase::Unknown,
                                        kind: error.kind(),
                                    }),
                                },
                                Err(error) => Err(crate::NativeAppendError::Io {
                                    phase: crate::NativeAppendPhase::Unknown,
                                    kind: error.kind(),
                                }),
                            }
                        }
                        ChatPersistence::Injected(_) | ChatPersistence::Poisoned { .. } => {
                            Err(crate::NativeAppendError::Unavailable)
                        }
                    };
                    match result {
                        Ok(receipt) => {
                            if let ChatPersistence::File {
                                prepend_record_separator,
                                writer,
                                ..
                            } = &mut persistence
                            {
                                // The native append includes its own separator in
                                // the receipted byte range.
                                *prepend_record_separator = false;
                                writer.mark_raw_tail_sealed();
                            }
                            let (item, history_owner) = original.publish(receipt);
                            if !is_provider_output_item(&item) {
                                ledger.estimated_since_model =
                                    ledger.estimated_since_model.saturating_add(
                                        estimate_items_tokens(std::slice::from_ref(&item)),
                                    );
                            }
                            items.push_native(item, history_owner);
                            pending_native = None;
                            failed = None;
                            Ok(receipt)
                        }
                        Err(error) => {
                            pending_native = Some(Arc::clone(&request));
                            failed = Some("original native append awaiting recovery".into());
                            Err(error)
                        }
                    }
                };
                if let Some(path) = persistence.session_path() {
                    crate::lease::pause_native_append_result(path).await;
                }
                record_user_cuts(
                    append_start,
                    &persistence,
                    &items,
                    &ledger,
                    next_prompt_index,
                    &mut meta_state,
                    history_epoch,
                    &mut notices,
                );
                drop(original);
                drop(request);
                let _ = reply.send(result);
            }
            ChatCommand::Push { item, reply } => {
                let result = push(
                    &mut persistence,
                    &mut items,
                    &mut ledger,
                    &mut failed,
                    &rewind_pause,
                    history_epoch,
                    item,
                )
                .await;
                record_user_cuts(
                    append_start,
                    &persistence,
                    &items,
                    &ledger,
                    next_prompt_index,
                    &mut meta_state,
                    history_epoch,
                    &mut notices,
                );
                let _ = reply.send(result);
            }
            ChatCommand::PushAutoTitleIfUnset {
                title,
                expected_meta_count,
                expected_history_epoch,
                reply,
            } => {
                let _ = reply.send(
                    push_auto_title_if_unset(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &rewind_pause,
                        title,
                        expected_meta_count,
                        expected_history_epoch,
                        history_epoch,
                    )
                    .await,
                );
            }
            ChatCommand::PushToolResultWithBinding {
                mut item,
                binding,
                mark_live,
                reply,
            } => {
                // A tool row cannot change the trailing user index. Keep the
                // exclusion durable even if display history is later replayed.
                if !boundary.trailing_tool_is_visible(&items, history_epoch) {
                    if let Some(rows) = item
                        .display
                        .as_mut()
                        .and_then(|d| d.get_mut("task_delivery"))
                    {
                        *rows = serde_json::json!([]);
                    }
                }
                let _ = reply.send(
                    push_tool_result_with_binding(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &rewind_pause,
                        history_epoch,
                        item,
                        binding,
                    )
                    .await
                    .map(|()| {
                        let visible = boundary.trailing_tool_is_visible(&items, history_epoch);
                        if mark_live && visible {
                            items.mark_last_live_row(crate::LiveRequestRow::ObservedTool(
                                Default::default(),
                            ));
                        }
                        visible
                    }),
                );
            }
            ChatCommand::AppendClientUser {
                item,
                allocation_hold,
                prepared,
                meta,
                reply,
            } => {
                // Moving the item out frees the boxed queue storage before
                // returning its metadata reservation to the same budget.
                let item = *item;
                drop(allocation_hold);
                let result = append_client_user(
                    &mut persistence,
                    &mut items,
                    &mut ledger,
                    &mut failed,
                    &rewind_pause,
                    &mut next_prompt_index,
                    history_epoch,
                    &notices,
                    &mut meta_state,
                    item,
                    prepared,
                    meta,
                )
                .await;
                record_user_cuts(
                    append_start,
                    &persistence,
                    &items,
                    &ledger,
                    next_prompt_index,
                    &mut meta_state,
                    history_epoch,
                    &mut notices,
                );
                let _ = reply.send(result);
            }
            ChatCommand::SealUncertainReceipt { reply } => {
                if failed.is_none() {
                    failed = Some("uncertain prompt receipt".into());
                }
                let _ = reply.send(Ok(()));
            }
            ChatCommand::AppendRoute { item, reply } => {
                let _ = reply.send(
                    append_route(
                        &mut persistence,
                        &mut items,
                        &mut failed,
                        &rewind_pause,
                        item,
                    )
                    .await,
                );
            }
            ChatCommand::PrepareRouteUsage {
                item,
                decision,
                snapshot: values,
                committed,
            } => {
                let result = snapshot(&failed, || ()).and_then(|()| {
                    let indexes = boundary.applicable_indexes(&items, history_epoch);
                    rewind_blocked(&rewind_pause)?;
                    items.projected_usage_snapshot(persistence.is_v4(), &indexes, &ledger)
                });
                let prepared = result.is_ok();
                if values.send(result).is_err() || !prepared {
                    continue;
                }
                // Do not let an abandoned/stalled external estimator starve
                // the history owner. No durable work starts before the decision.
                if !matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), decision).await,
                    Ok(Ok(()))
                ) {
                    continue;
                }
                let result = if let Some(item) = item {
                    append_route(
                        &mut persistence,
                        &mut items,
                        &mut failed,
                        &rewind_pause,
                        item,
                    )
                    .await
                } else {
                    Ok(())
                };
                let _ = committed.send(result);
            }
            ChatCommand::PushBatch {
                commit,
                items: batch,
                steer_reads,
                reply,
            } => {
                let steer = if !steer_reads.is_empty()
                    && matches!(batch.last(), Some(ConversationItem::User(user)) if user.interjection)
                {
                    match crate::SteerReads::new(steer_reads, items.budget()) {
                        Ok(reads) => Some(crate::LiveRequestRow::Steer(reads)),
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    }
                } else {
                    None
                };
                let before = items.len();
                let result = push_batch(
                    &mut persistence,
                    &mut items,
                    &mut ledger,
                    &mut failed,
                    &rewind_pause,
                    history_epoch,
                    batch,
                    commit,
                )
                .await
                .map(|()| {
                    if items.len() > before {
                        if let Some(row) = steer {
                            items.mark_last_live_row(row);
                        }
                    }
                });
                record_user_cuts(
                    append_start,
                    &persistence,
                    &items,
                    &ledger,
                    next_prompt_index,
                    &mut meta_state,
                    history_epoch,
                    &mut notices,
                );
                let _ = reply.send(result);
            }
            ChatCommand::BindForkBoundary { boundary, reply } => {
                let result = (|| {
                    if fork_boundary.is_some() || boundary.locate(&items).is_none() {
                        return Err(ChatError::PreconditionRejected);
                    }
                    // The host has verified this child's boundary. Compaction
                    // can move it, so classify the original prefix only.
                    if let Some(id) = boundary.session_id().filter(|id| {
                        persistence
                            .session_path()
                            .and_then(|p| p.file_stem())
                            .and_then(|s| s.to_str())
                            == Some(id.as_str())
                    }) {
                        let original = if rewind_history.is_empty() {
                            &items
                        } else {
                            &rewind_history
                        };
                        let end = boundary
                            .locate(original)
                            .ok_or(ChatError::PreconditionRejected)?;
                        let mut next = None;
                        for item in &original[..end] {
                            if let ConversationItem::AgentMessage(row) = item {
                                if row.background_tasks.is_some()
                                    && row.recipient_session_id != id
                                    && !notices.is_inherited_result(row)
                                {
                                    next.get_or_insert_with(|| notices.clone())
                                        .mark_inherited_result(row);
                                }
                            }
                        }
                        if let Some(mut migrated) = next {
                            migrated.drop_inherited_claims();
                            persist_meta(
                                &persistence,
                                &items,
                                &ledger,
                                next_prompt_index,
                                &mut meta_state,
                                history_epoch,
                                &migrated,
                            )?;
                            notices = migrated;
                        }
                    }
                    fork_boundary = Some(boundary);
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            ChatCommand::BuildRequest {
                tools,
                provider_scope,
                extension_context: context,
                budget,
                reply,
            } => {
                if let Some(budget) = budget.as_ref() {
                    if let Err(error) = items.attach_native_budget(budget) {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                }
                extension_context = match RequestExtension::copy(&context, items.budget()) {
                    Ok(context) => context,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let _ = reply.send(
                    repair_and_build(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &rewind_pause,
                        history_epoch,
                        notices.high_water,
                        tools,
                        provider_scope,
                        context,
                        &boundary,
                        fork_boundary.as_ref(),
                    )
                    .await,
                );
            }
            ChatCommand::RecordTurnOutcome {
                prompt_id,
                outcome,
                reply,
            } => {
                let result = match persistence.session_path() {
                    Some(path) => boundary.record_outcome(path, &prompt_id, outcome),
                    None => Ok(()),
                };
                let _ = reply.send(result);
            }
            ChatCommand::AssociatePrompt {
                prompt_id,
                prompt_index,
                reply,
            } => {
                boundary.associate(&prompt_id, prompt_index);
                let result = match persistence.session_path() {
                    Some(path) => boundary.store(path),
                    None => Ok(()),
                };
                let _ = reply.send(result);
            }
            ChatCommand::PromptIndexForTurn {
                prompt_id,
                epoch,
                reply,
            } => {
                let result = if epoch == history_epoch {
                    Ok(boundary.associated_prompt_index_at_epoch(&prompt_id, epoch))
                } else {
                    Err(ChatError::ConcurrentMutation)
                };
                let _ = reply.send(result);
            }
            ChatCommand::ExcludeTurn { prompt_id, reply } => {
                boundary.exclude(&prompt_id, &items, history_epoch);
                let indexes = boundary.applicable_indexes(&items, history_epoch);
                let estimate = RequestProjection::estimate(
                    &items,
                    persistence.is_v4(),
                    &indexes,
                    &extension_context,
                );
                ledger.note_exclusion(&items, &indexes, estimate);
                let result = (|| -> ChatResult<()> {
                    if let Some(path) = persistence.session_path() {
                        boundary.store(path)?;
                    }
                    persist_meta(
                        &persistence,
                        &items,
                        &ledger,
                        next_prompt_index,
                        &mut meta_state,
                        history_epoch,
                        &notices,
                    )?;
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            ChatCommand::HistoryEpoch { reply } => {
                let _ = reply.send(snapshot(&failed, || history_epoch));
            }
            ChatCommand::ModelContextItems { reply } => {
                let indexes = boundary.applicable_indexes(&items, history_epoch);
                let result = snapshot(&failed, || ()).and_then(|()| {
                    items
                        .filtered_prepaid(&indexes, items.prepare_readonly_clone()?)?
                        .into_snapshot()
                });
                let _ = reply.send(result);
            }
            ChatCommand::ModelContextAndUsage { reply } => {
                let indexes = boundary.applicable_indexes(&items, history_epoch);
                let result = snapshot(&failed, || ()).and_then(|()| {
                    items.projected_usage_snapshot(persistence.is_v4(), &indexes, &ledger)
                });
                let _ = reply.send(result);
            }
            ChatCommand::ExcludedPromptIndexes { reply } => {
                let _ = reply.send(snapshot(&failed, || {
                    boundary.applicable_indexes(&items, history_epoch)
                }));
            }
            ChatCommand::AutoTitleContext {
                max_messages,
                reply,
            } => {
                let result = snapshot(&failed, || ()).and_then(|()| {
                    collect_auto_title_context(&items, &boundary, history_epoch, max_messages)
                });
                let _ = reply.send(result);
            }
            ChatCommand::Items { reply } => {
                let _ = reply.send(snapshot(&failed, || ()).and_then(|()| items.snapshot()));
            }
            ChatCommand::TaskHistory { reply } => {
                if archive_failed {
                    let _ = reply.send(Err(ChatError::PersistenceFailed(
                        "rewind archive unavailable for task recovery".into(),
                    )));
                    continue;
                }
                let result = snapshot(&failed, || ())
                    .and_then(|()| ensure_archive())
                    .and_then(|()| rewind_history.task_history_snapshot(&items, &notices))
                    .map(|history| (history, notices.observations.clone().unwrap_or_default()));
                let _ = reply.send(result);
            }
            ChatCommand::RewindHistory { reply } => {
                let result = snapshot(&failed, || ())
                    .and_then(|()| ensure_archive())
                    .and_then(|()| rewind_history.merged_snapshot(&items));
                let _ = reply.send(result);
            }
            ChatCommand::WorkingReplayBundle {
                visible_only,
                reply,
            } => {
                let indexes = boundary.applicable_indexes(&items, history_epoch);
                let result = snapshot(&failed, || ()).and_then(|()| {
                    let rows = if visible_only {
                        items
                            .filtered_prepaid(&indexes, items.prepare_readonly_clone()?)?
                            .into_snapshot()?
                    } else {
                        items.snapshot()?
                    };
                    Ok((rows.replay_bundle(persistence.is_v4())?, indexes))
                });
                let _ = reply.send(result);
            }
            ChatCommand::ArchivedReplayBundle { reply } => {
                let result = snapshot(&failed, || ())
                    .and_then(|()| ensure_archive())
                    .and_then(|()| {
                        if rewind_history.is_empty() {
                            return Ok(None);
                        }
                        rewind_history
                            .snapshot()?
                            .replay_bundle(persistence.is_v4())
                            .map(Some)
                    });
                let _ = reply.send(result);
            }
            ChatCommand::ReplayHistoryBundle { reply } => {
                let result = snapshot(&failed, || ())
                    .and_then(|()| ensure_archive())
                    .and_then(|()| {
                        rewind_history.merged_replay_bundle(&items, persistence.is_v4())
                    });
                let _ = reply.send(result);
            }
            ChatCommand::CaptureRewindHistory { live, reply } => {
                if let Err(error) = ensure_archive() {
                    let _ = reply.send(Err(error));
                    continue;
                }
                let history_path = persistence.session_path().map(persist::rewind_history_path);
                let admission = match items.budget() {
                    Some(budget) => rewind_history.attach_native_budget(budget),
                    None => Ok(()),
                };
                let result = match admission {
                    Err(error) => Err(error),
                    Ok(()) => {
                        capture_rewind_history(
                            history_path,
                            &mut rewind_history,
                            &items,
                            persistence.version_floor(),
                            persistence.watermark(),
                            &mut failed,
                            &rewind_pause,
                            live,
                        )
                        .await
                    }
                };
                if result.is_ok() {
                    legacy_archive = !persistence.is_v4();
                }
                let _ = reply.send(result);
            }
            ChatCommand::Delete { reply } => {
                if pending_native.is_some() {
                    let _ = reply.send(Err(ChatError::ConcurrentMutation));
                    continue;
                }
                let result =
                    delete_session(&mut persistence, &rewind_pause, _writer_lease.as_deref()).await;
                let busy = matches!(result, Err(ChatError::ConcurrentMutation));
                // Retirement may request CloseWriter as soon as delete replies.
                // Close admission first and acknowledge any already queued closes
                // only after the writer was successfully flushed and deleted.
                if result.is_ok() {
                    close_and_drain_close_waiters(&mut cmd_rx);
                } else if !busy {
                    cmd_rx.close();
                }
                let _ = reply.send(result);
                if !busy {
                    break;
                }
            }
            ChatCommand::ConsumeWaitingQuestions {
                precondition,
                admit,
                commit,
                reply,
            } => {
                // Copy and rewrite under the actor mailbox: an append may occur
                // before or after this operation, but never between its snapshot
                // and replacement. The copy carries the same content budget.
                let pending = items.iter().any(|item| {
                    matches!(item,
                    ConversationItem::ToolResult(result)
                        if result.control.as_ref().is_some_and(|control| !control.consumed))
                });
                let result = match snapshot(&failed, || ()) {
                    Err(error) => Err(error),
                    Ok(()) if !pending => {
                        if precondition.as_ref().is_some_and(|check| {
                            !std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check()))
                                .unwrap_or(false)
                        }) || admit.as_ref().is_some_and(|claim| {
                            !std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| claim()))
                                .unwrap_or(false)
                        }) {
                            Err(ChatError::PreconditionRejected)
                        } else {
                            Ok(None)
                        }
                    }
                    Ok(()) => match items.try_clone() {
                        Err(error) => Err(error),
                        Ok(next) => {
                            let mut next = crate::history_items::OwnedHistory(next);
                            let changed = next.consume_waiting_questions();
                            debug_assert!(changed);
                            let result = replace(
                                &mut persistence,
                                &mut items,
                                &ledger,
                                &mut failed,
                                &mut meta_state,
                                &rewind_pause,
                                &mut history_epoch,
                                &mut notices,
                                &rewind_history,
                                next_prompt_index,
                                next.0,
                                precondition.as_deref(),
                                admit.as_deref(),
                                commit,
                            )
                            .await;
                            if result.is_ok() {
                                store_boundary(&mut boundary, &persistence, &items, history_epoch);
                            }
                            result.map(|()| Some(history_epoch))
                        }
                    },
                };
                let _ = reply.send(result);
            }
            ChatCommand::Replace { items: next, reply } => {
                let result = replace(
                    &mut persistence,
                    &mut items,
                    &ledger,
                    &mut failed,
                    &mut meta_state,
                    &rewind_pause,
                    &mut history_epoch,
                    &mut notices,
                    &rewind_history,
                    next_prompt_index,
                    next,
                    None,
                    None,
                    None,
                )
                .await;
                if result.is_ok() {
                    store_boundary(&mut boundary, &persistence, &items, history_epoch);
                }
                let _ = reply.send(result);
            }
            ChatCommand::UpdateSystemPrompt {
                system_prompt,
                reply,
            } => {
                let result = if pending_native.is_some() {
                    Err(ChatError::ConcurrentMutation)
                } else {
                    update_system_prompt_impl(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &mut meta_state,
                        &rewind_pause,
                        history_epoch,
                        &notices,
                        next_prompt_index,
                        &mut boundary,
                        system_prompt,
                    )
                    .await
                };
                let _ = reply.send(result);
            }
            ChatCommand::DiscardUnacceptedPrompt {
                prompt_index,
                previous_items,
                previous_ledger,
                reply,
            } => {
                let is_tail = matches!(items.last(), Some(ConversationItem::User(user))
                    if user.prompt_index == Some(prompt_index))
                    && previous_items
                        .matches_repaired_prefix(&items[..items.len().saturating_sub(1)]);
                let result = if is_tail {
                    let result = replace(
                        &mut persistence,
                        &mut items,
                        &previous_ledger,
                        &mut failed,
                        &mut meta_state,
                        &rewind_pause,
                        &mut history_epoch,
                        &mut notices,
                        &rewind_history,
                        next_prompt_index,
                        previous_items,
                        None,
                        None,
                        None,
                    )
                    .await;
                    if result.is_ok() {
                        ledger = previous_ledger;
                        store_boundary(&mut boundary, &persistence, &items, history_epoch);
                    }
                    result
                } else {
                    Err(ChatError::PersistenceFailed(
                        "unaccepted prompt is no longer at the transcript tail".into(),
                    ))
                };
                let _ = reply.send(result);
            }
            ChatCommand::RecordUsage { usage, reply } => {
                let _ = reply.send(update_usage_baseline(
                    &persistence,
                    &items,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_state,
                    &rewind_pause,
                    history_epoch,
                    &notices,
                    usage,
                    &extension_context,
                    &boundary,
                ));
            }
            ChatCommand::CacheLineage { reply } => {
                let _ = reply.send(snapshot(&failed, || meta_state.cache_lineage.clone()));
            }
            ChatCommand::InitCacheLineage {
                inherited,
                candidate,
                reply,
            } => {
                let result = (|| {
                    cache_lineage_mutation_allowed(
                        &persistence,
                        &failed,
                        &rewind_pause,
                        pending_native.is_some(),
                    )?;
                    if meta_state.cache_lineage != inherited {
                        if meta_state.cache_lineage != CacheLineage::default() {
                            return Err(ChatError::ConcurrentMutation);
                        }
                        meta_state.write(
                            &persistence,
                            items.len() as u64,
                            &ledger,
                            next_prompt_index,
                            history_epoch,
                            &notices,
                            Some(inherited),
                        )?;
                    }
                    pending_task_cache_key = candidate;
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            ChatCommand::AttachPendingTaskCacheKey { candidate, reply } => {
                let result = cache_lineage_mutation_allowed(
                    &persistence,
                    &failed,
                    &rewind_pause,
                    pending_native.is_some(),
                )
                .map(|()| pending_task_cache_key = Some(candidate));
                let _ = reply.send(result);
            }
            ChatCommand::ResolveCacheLineage {
                shared,
                promote,
                reply,
            } => {
                let result = (|| {
                    snapshot(&failed, || ())?;
                    let saved = &meta_state.cache_lineage;
                    if let Some(key) = saved.task_prompt_cache_key.as_ref().filter(|_| shared) {
                        return Ok(Some(key.clone()));
                    }
                    // The shared slot is unlocked before starting disk I/O.
                    let promotion = pending_task_cache_key
                        .as_ref()
                        .filter(|_| shared && promote)
                        .and_then(|candidate| candidate.get().map(|key| (candidate, key)));
                    if let Some((candidate, key)) = promotion {
                        cache_lineage_mutation_allowed(
                            &persistence,
                            &failed,
                            &rewind_pause,
                            pending_native.is_some(),
                        )?;
                        if persistence.session_path().is_none() {
                            return Err(ChatError::PersistenceFailed(
                                "shared cache lineage needs a persistent session".into(),
                            ));
                        }
                        let next = CacheLineage {
                            inherited_prompt_cache_key: saved.inherited_prompt_cache_key.clone(),
                            task_prompt_cache_key: Some(key.clone()),
                        };
                        meta_state.write(
                            &persistence,
                            items.len() as u64,
                            &ledger,
                            next_prompt_index,
                            history_epoch,
                            &notices,
                            Some(next),
                        )?;
                        candidate.consume();
                        return Ok(Some(key));
                    }
                    Ok(saved
                        .inherited_prompt_cache_key
                        .clone()
                        .or_else(|| persistence.session_path().and_then(crate::session_file_id)))
                })();
                let _ = reply.send(result);
            }
            ChatCommand::UsageSnapshot { reply } => {
                let _ = reply.send(snapshot(&failed, || ledger.clone()));
            }
            ChatCommand::ReseedAfterCompaction { items: next, reply } => {
                let _ = reply.send(reseed_after_compaction(
                    &persistence,
                    &items,
                    next,
                    &boundary,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_state,
                    &rewind_pause,
                    history_epoch,
                    &notices,
                    &extension_context,
                ));
            }
            ChatCommand::ReseedForRewind { items: next, reply } => {
                let _ = reply.send(reseed_for_rewind(
                    &persistence,
                    &next,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_state,
                    &rewind_pause,
                    history_epoch,
                    &notices,
                ));
            }
            ChatCommand::ReservePromptIndex { reply } => {
                let _ = reply.send(reserve_prompt_index(
                    &persistence,
                    &items,
                    &ledger,
                    &mut next_prompt_index,
                    &mut failed,
                    &mut meta_state,
                    &rewind_pause,
                    history_epoch,
                    &notices,
                ));
            }
            ChatCommand::PrepareRewind {
                task_origins,
                items: next,
                txn_id,
                reply,
            } => {
                if let Err(error) = ensure_archive() {
                    let _ = reply.send(Err(error));
                    continue;
                }
                let _ = reply.send(
                    prepare_rewind(
                        &mut persistence,
                        &items,
                        &rewind_history,
                        &ledger,
                        next_prompt_index,
                        &mut failed,
                        &mut rewind_pause,
                        history_epoch,
                        &notices,
                        &meta_state.cache_lineage,
                        next,
                        txn_id,
                        task_origins,
                    )
                    .await,
                );
            }
            ChatCommand::CommitRewind { txn_id, reply } => {
                let result = commit_rewind(
                    &mut persistence,
                    &mut items,
                    &mut ledger,
                    &mut rewind_history,
                    &mut failed,
                    &mut rewind_pause,
                    &mut history_epoch,
                    &mut notices,
                    txn_id,
                )
                .await;
                if result.is_ok() {
                    legacy_archive = !persistence.is_v4();
                    meta_state.clear_tool_waits();
                    store_boundary(&mut boundary, &persistence, &items, history_epoch);
                }
                let _ = reply.send(result);
            }
            ChatCommand::AbortRewind { txn_id, reply } => {
                let result = abort_rewind(&mut rewind_pause, txn_id, &mut persistence, &mut failed)
                    .await
                    .and_then(|waits_changed| {
                        if waits_changed {
                            snapshot(&failed, || ())?;
                            persist_meta(
                                &persistence,
                                &items,
                                &ledger,
                                next_prompt_index,
                                &mut meta_state,
                                history_epoch,
                                &notices,
                            )?;
                        }
                        Ok(())
                    });
                let _ = reply.send(result);
            }
            ChatCommand::RestoreAfterRewindRollback { reply } => {
                if matches!(persistence, ChatPersistence::Poisoned { .. }) {
                    let _ = reply.send(Err(ChatError::PersistenceFailed(
                        failed
                            .clone()
                            .unwrap_or_else(|| "history writer is closed".into()),
                    )));
                    continue;
                }
                let result = restore_after_rewind_rollback(
                    &mut persistence,
                    &mut items,
                    &rewind_history,
                    &mut ledger,
                    &mut next_prompt_index,
                    &mut history_epoch,
                    &mut notices,
                    &mut failed,
                    &mut rewind_pause,
                )
                .await;
                if result.is_ok() {
                    meta_state.clear_tool_waits();
                }
                let _ = reply.send(result);
            }
            ChatCommand::RecordObservation {
                batch,
                lookup_only,
                mut reply,
                #[cfg(any(test, feature = "test-support"))]
                gate,
            } => {
                let state = rewind_blocked(&rewind_pause).and_then(|()| snapshot(&failed, || ()));
                let result = match state {
                    Err(error) => Err(error),
                    Ok(()) => {
                        record_observation(
                            persistence.session_path().map(meta_path_for),
                            &mut notices,
                            (&items, &rewind_history),
                            &mut meta_state,
                            SessionMeta::new(next_prompt_index, items.len() as u64, ledger.clone()),
                            history_epoch,
                            batch,
                            lookup_only,
                            &mut reply,
                            #[cfg(any(test, feature = "test-support"))]
                            gate,
                        )
                        .await
                    }
                };
                let _ = reply.send(result);
            }
            ChatCommand::LookupBackgroundTaskNotice {
                delivery_id,
                task_ids,
                reply,
            } => {
                let result = rewind_blocked(&rewind_pause)
                    .and_then(|()| snapshot(&failed, || ()))
                    .and_then(|()| {
                        lookup_background_task_notice(&mut notices, &delivery_id, &task_ids)
                    });
                let _ = reply.send(result);
            }
            ChatCommand::AppendBackgroundTaskNotice { notice, reply } => {
                let _ = reply.send(
                    append_background_task_notice(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &mut meta_state,
                        &rewind_pause,
                        &mut notices,
                        next_prompt_index,
                        history_epoch,
                        notice,
                    )
                    .await,
                );
            }
            ChatCommand::InspectResult { draft, reply } => {
                let _ = reply.send((|| {
                    rewind_blocked(&rewind_pause)?;
                    snapshot(&failed, || ())?;
                    let key = agent_message_dedup_key(
                        draft.kind,
                        &draft.message_id,
                        &draft.sender_session_id,
                        draft.turn_id.as_deref(),
                    );
                    let seq = notices.receipts.get(&key);
                    let inherited = notices.inherited_seq(&draft.message_id).is_some();
                    let saved = notices.result_receipts.get(&draft.message_id);
                    if let Some(receipt) = saved {
                        if seq != Some(&receipt.notice_seq)
                            || draft
                                .into_item(receipt.notice_seq)
                                .result_receipt()
                                .as_ref()
                                != Some(receipt)
                        {
                            return Err(ChatError::PreconditionRejected);
                        }
                    }
                    Ok(crate::usage::ResultInspection {
                        inherited,
                        has_key: inherited || seq.is_some(),
                        confirmed: !inherited && saved.is_some(),
                        budget: items.budget().cloned(),
                    })
                })());
            }
            ChatCommand::PendingResults { reply } => {
                let _ = reply.send((|| {
                    funded?;
                    rewind_blocked(&rewind_pause)?;
                    snapshot(&failed, || ())?;
                    let mut rows = Vec::new();
                    for (id, row) in &notices.pending_results {
                        if row.message_id != *id
                            || row.result_receipt().as_ref() != notices.result_receipts.get(id)
                        {
                            return Err(ChatError::PreconditionRejected);
                        }
                        rows.push(row.clone());
                    }
                    rows.sort_by_key(|row| row.notice_seq);
                    Ok(rows)
                })());
            }
            ChatCommand::ObserveResults { receipts, reply } => {
                let _ = reply.send((|| {
                    rewind_blocked(&rewind_pause)?;
                    snapshot(&failed, || ())?;
                    let mut next = notices.clone();
                    for receipt in receipts {
                        let id = &receipt.message_id;
                        if next.result_receipts.get(id) != Some(&receipt) {
                            return Err(ChatError::PreconditionRejected);
                        }
                        next.pending_results.remove(id);
                    }
                    persist_meta(
                        &persistence,
                        &items,
                        &ledger,
                        next_prompt_index,
                        &mut meta_state,
                        history_epoch,
                        &next,
                    )?;
                    notices = next;
                    result_claims.retain(|id, _| notices.pending_results.contains_key(id));
                    Ok(())
                })());
            }
            ChatCommand::AppendAgentMessage { message, reply } => {
                let _ = reply.send(
                    append_agent_message(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &mut meta_state,
                        &rewind_pause,
                        &mut notices,
                        next_prompt_index,
                        history_epoch,
                        &mut result_claims,
                        message,
                    )
                    .await,
                );
            }
            ChatCommand::SnapshotForCompact { reply } => {
                let _ = reply.send(
                    snapshot_for_compact(
                        &mut persistence,
                        &mut items,
                        &mut failed,
                        &rewind_pause,
                        history_epoch,
                        notices.high_water,
                        &mut compact_revision,
                    )
                    .await,
                );
            }
            ChatCommand::CommitCompact {
                snapshot,
                candidate,
                budget,
                reply,
            } => {
                if fork_boundary
                    .as_ref()
                    .is_some_and(|fork| fork.locate(&candidate).is_none())
                {
                    let _ = reply.send(Err(ChatError::PreconditionRejected));
                    continue;
                }
                // A crash after the row append but before the receipt leaves the
                // live row as the only authoritative copy until mail reconciliation.
                if items.iter().any(|item| match item {
                    ConversationItem::AgentMessage(row) => {
                        row.background_tasks.is_some()
                            && !notices.result_receipts.contains_key(&row.message_id)
                            && !notices.is_inherited_result(row)
                    }
                    _ => false,
                }) {
                    let _ = reply.send(Err(ChatError::PreconditionRejected));
                    continue;
                }
                let excluded_indexes = boundary.applicable_indexes(&items, history_epoch);
                let mut result = commit_compact(
                    &mut persistence,
                    &mut items,
                    &mut ledger,
                    &mut failed,
                    &mut meta_state,
                    &rewind_pause,
                    &mut history_epoch,
                    &mut notices,
                    &rewind_history,
                    next_prompt_index,
                    &extension_context,
                    snapshot,
                    candidate,
                    budget,
                    &excluded_indexes,
                )
                .await;
                if let Ok(receipt) = &mut result {
                    store_boundary(&mut boundary, &persistence, &items, history_epoch);
                    receipt.excluded_prompt_indexes =
                        boundary.applicable_indexes(&items, history_epoch);
                }
                let _ = reply.send(result);
            }
            ChatCommand::ToolWait {
                token,
                start,
                reply,
            } => {
                let result = (|| {
                    // A dropped future has no retry. Revoke its token even
                    // while paused, but never let a grant escape the barrier.
                    if let Some(pause) = &mut rewind_pause {
                        if start.is_none() {
                            meta_state.streamed_approvals.remove(&token);
                            pause.waits_changed |= meta_state.tool_waits.remove(&token).is_some();
                        }
                        return rewind_blocked(&rewind_pause);
                    }
                    snapshot(&failed, || ())?;
                    if let Some((call, reliable, phase)) = start {
                        let captured = match call.final_id() {
                            Some(id) => crate::tool_wait::PendingToolWait::capture(
                                &items, id, reliable, phase,
                            ),
                            None => Ok(None),
                        };
                        match captured {
                            Ok(Some(wait)) => {
                                meta_state.tool_waits.insert(token, wait);
                            }
                            Ok(None) if !reliable && matches!(phase, crate::ToolWait::Approval) => {
                                meta_state.streamed_approvals.insert(token, call);
                                return Ok(());
                            }
                            Ok(None) | Err(_) => return Ok(()),
                        }
                    } else {
                        meta_state.streamed_approvals.remove(&token);
                        if meta_state.tool_waits.remove(&token).is_none() {
                            return Ok(());
                        }
                    }
                    persist_meta(
                        &persistence,
                        &items,
                        &ledger,
                        next_prompt_index,
                        &mut meta_state,
                        history_epoch,
                        &notices,
                    )?;
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            ChatCommand::CommitSample {
                anchor,
                deferred_overflow,
                response_items,
                usage,
                extension_context: context,
                display_content,
                tool_batch_request,
                reply,
            } => {
                extension_context = match RequestExtension::copy(&context, items.budget()) {
                    Ok(context) => context,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let admission = match display_content.as_ref() {
                    Some(content) => items.attach_native_budget(content.budget()),
                    None => Ok(()),
                };
                let result = match admission {
                    Err(error) => Err(error),
                    Ok(()) => {
                        commit_sample(
                            &mut persistence,
                            &mut items,
                            &mut ledger,
                            &mut failed,
                            &mut meta_state,
                            &rewind_pause,
                            next_prompt_index,
                            history_epoch,
                            &notices,
                            &boundary,
                            anchor,
                            response_items,
                            usage,
                            &context,
                            tool_batch_request,
                            deferred_overflow,
                        )
                        .await
                    }
                };
                // The incoming preparation pays its own response/scratch. Each
                // independent installed/rollback/filtered copy owns a new claim.
                drop(display_content);
                let _ = reply.send(result);
            }
        }
    }
}

// Called on the serial writer before acknowledging a real user append.
// Failed writes keep the dirty flag. A missing cut on disk revokes observations.
#[allow(clippy::too_many_arguments)]
fn record_user_cuts(
    start: usize,
    persistence: &ChatPersistence,
    items: &HistoryItems,
    ledger: &TokenLedger,
    next_prompt_index: u64,
    meta_state: &mut MetaWriteState,
    history_epoch: u64,
    notices: &mut NoticeBook,
) {
    let mut changed = false;
    for user_id in items.iter().skip(start).filter_map(user_identity) {
        let book = notices.observations.get_or_insert_default();
        let cut = crate::usage::ObservationCut {
            branch_id: book.branch_id,
            user_id: user_id.clone(),
            submit_seq: book.high_water,
        };
        // Identical legacy rows are ambiguous. Never advance a cut on a collision.
        book.cuts.entry(user_id).or_insert(cut);
        changed = true;
    }
    if changed {
        let _ = persist_meta(
            persistence,
            items,
            ledger,
            next_prompt_index,
            meta_state,
            history_epoch,
            notices,
        );
    }
}

// Keep the original archive intact until the next normal capture. An
// archive-only batch gets a separate namespace so that allocating identities
// for old rows cannot reuse a live sequence or change live tool IDs.
fn upgrade_legacy_archive(
    persistence: &mut ChatPersistence,
    archive: &mut HistoryItems,
    live: &HistoryItems,
    history_epoch: u64,
) -> ChatResult<()> {
    if archive.is_empty() || archive.has_v4_metadata() {
        return Ok(());
    }
    let Some(path) = persistence.session_path() else {
        return Ok(());
    };
    let executor = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("legacy");
    let mut next = archive.try_clone()?;
    let mut hash = Sha256::new();
    hash.update(b"rewind-archive");
    // A live watermark can appear on a later rewrite. Base archive IDs
    // only on the persisted archive, so a live save cannot renumber them.
    serde_json::to_writer(&mut hash, &(executor, &archive[..]))?;
    let namespace = format!("{:x}", hash.finalize())[..32].to_owned();
    let watermark = crate::identity_batch::upgrade_legacy_observations(
        &mut next,
        executor,
        crate::IdentityWatermark::new(namespace, history_epoch),
    )?;
    if live.has_v4_metadata() {
        // A restart refreshes the system and environment before the next
        // capture. Require the entire archived conversation to be a prefix.
        let body = |rows: &[ConversationItem]| {
            rows.iter()
                .take_while(|row| crate::identity_batch::is_leading_envelope_item(row))
                .count()
        };
        if live[body(live)..].starts_with(&next[body(&next)..]) {
            attach_prefix_identities(live, &mut next)?;
        } else if let Some(overlap) = crate::compact::legacy_compaction_overlap(archive, live) {
            // Keep already-published live IDs for the copied rows. Leave
            // archive-only batches in their own namespace and never promote
            // a synthetic or unbound record to an observed result.
            let compatible = overlap.clone().all(|(a, l)| {
                let same_batch = match (next.tool_batch(a), live.tool_batch(l)) {
                    (Some(old), Some(retained)) => old.same_call_slots(retained),
                    (None, None) => true,
                    _ => false,
                };
                // Legacy observations have unique provider IDs per batch.
                // The shifted slot was checked on the batch above.
                same_batch
                    && next
                        .tool_result_binding(a)
                        .map(|r| (r.raw_index, &r.provider_call_id, r.source))
                        == live
                            .tool_result_binding(l)
                            .map(|r| (r.raw_index, &r.provider_call_id, r.source))
            });
            if compatible {
                for (a, l) in overlap {
                    if live.tool_batch(l).is_some() || live.tool_result_binding(l).is_some() {
                        next.set_identities_at(
                            a,
                            live.tool_batch(l).cloned(),
                            live.tool_result_binding(l).cloned(),
                        )?;
                    }
                }
                crate::identity_batch::validate_history_identities(
                    &next,
                    &next.tool_batches_vec(),
                    &next.tool_result_bindings_vec(),
                )?;
            }
        }
    }
    if watermark.is_some() && persistence.watermark().is_none() {
        // A marker-only V4 transcript may have no allocator yet. Its next
        // capture or rewind will need a watermark for the new bindings.
        persistence.advance_watermark(crate::IdentityWatermark::fresh(history_epoch));
    }
    *archive = next;
    Ok(())
}

async fn persist_rewind_history_sidecar(
    path: Option<PathBuf>,
    items: &HistoryItems,
    version_floor: u32,
    watermark: Option<&crate::IdentityWatermark>,
) -> ChatResult<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let tool_batches = items.tool_batches_vec();
    let tool_result_bindings = items.tool_result_bindings_vec();
    let v4 = persist::V4WriteView {
        version_floor,
        watermark,
        tool_batches: &tool_batches,
        tool_result_bindings: &tool_result_bindings,
    };
    persist::write_jsonl_file_atomic_keeping_raw_v4(&path, items, &[], v4).await
}

#[allow(clippy::too_many_arguments)]
async fn capture_rewind_history(
    history_path: Option<PathBuf>,
    rewind_history: &mut HistoryItems,
    live_items: &HistoryItems,
    version_floor: u32,
    watermark: Option<&crate::IdentityWatermark>,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    live: Vec<ConversationItem>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let merged = if live[..] == live_items[..] {
        rewind_history.merged(live_items, false)?
    } else {
        let live_adopted = HistoryItems::adopt(live, rewind_history.budget())?;
        rewind_history.merged(&live_adopted, false)?
    };
    persist_rewind_history_sidecar(history_path, &merged, version_floor, watermark).await?;
    *rewind_history = merged;
    Ok(())
}

async fn delete_session(
    persistence: &mut ChatPersistence,
    rewind_pause: &Option<RewindPause>,
    _lease: Option<&SessionWriteLease>,
) -> ChatResult<()> {
    if rewind_pause.is_some() {
        return Err(ChatError::PersistenceFailed("rewind in progress".into()));
    }
    let Some(session_path) = persistence.session_path().map(PathBuf::from) else {
        return Err(ChatError::PersistenceFailed(
            "cannot delete an injected append-only writer".into(),
        ));
    };
    #[cfg(unix)]
    let image_delete = _lease
        .map(SessionWriteLease::begin_image_delete)
        .transpose()?;
    persistence.flush_sync().await?;

    #[cfg(unix)]
    if let Some(image_delete) = image_delete {
        image_delete.commit();
    }
    let closed = std::mem::replace(
        persistence,
        ChatPersistence::Injected(Box::new(tokio::io::sink())),
    );
    drop(closed);

    persist::remove_session_artifacts(&session_path).await?;
    Ok(())
}

fn rewind_blocked(pause: &Option<RewindPause>) -> ChatResult<()> {
    if pause.is_some() {
        Err(ChatError::PersistenceFailed("rewind in progress".into()))
    } else {
        Ok(())
    }
}

enum BatchRewriteError {
    Uncommitted(ChatError),
    Committed(ChatError, Option<persist::RawTailSpan>),
}

async fn recover_committed_rewrite(
    persistence: &mut ChatPersistence,
    rewrite: Result<(), BatchRewriteError>,
    failed: &mut Option<String>,
) -> ChatResult<bool> {
    match rewrite {
        Ok(()) => Ok(true),
        Err(BatchRewriteError::Committed(err, tail)) => {
            if persistence
                .reopen_file_writer_with_tail(tail)
                .await
                .is_err()
            {
                *failed = Some(err.to_string());
                if let Some(path) = persistence.session_path().map(PathBuf::from) {
                    *persistence = ChatPersistence::Poisoned { path };
                } else {
                    *persistence = ChatPersistence::Injected(Box::new(tokio::io::sink()));
                }
            }
            Ok(true)
        }
        Err(BatchRewriteError::Uncommitted(err)) => Err(err),
    }
}

pub(crate) fn stamp_created_at(item: &mut ConversationItem) {
    if !matches!(&item, ConversationItem::User(u) if u.created_at.is_none())
        && !matches!(&item, ConversationItem::Assistant(a) if a.created_at.is_none())
    {
        return;
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    match item {
        ConversationItem::User(u) => u.created_at = Some(now),
        ConversationItem::Assistant(a) => a.created_at = Some(now),
        _ => unreachable!(),
    }
}

// Batch admission and the current epoch must share the writer's snapshot.
#[allow(clippy::too_many_arguments)]
async fn push_batch(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    batch: Vec<ConversationItem>,
    commit: Option<crate::commands::HistoryCommit>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    if batch.is_empty() {
        return Ok(());
    }
    if matches!(
        persistence,
        ChatPersistence::Injected(_) | ChatPersistence::Poisoned { .. }
    ) {
        return Err(ChatError::AtomicBatchUnsupported);
    }
    let batch = HistoryItems::adopt_stamped(batch, items.budget())?;
    persist::validate_jsonl_items(&batch)?;
    let mut next = items.try_clone()?;
    // The batch can close a legacy call and trigger the upgrade in the same write.
    next.try_extend(&batch)?;
    let watermark = if batch.iter().any(persist::requires_v4) {
        prepare_legacy_upgrade(persistence, &mut next, history_epoch, None)?
    } else {
        None
    };
    let rewrite = persistence
        .rewrite_guarded_v4(&next, None, watermark.as_ref(), None, None, commit)
        .await;
    if recover_committed_rewrite(persistence, rewrite, failed).await? {
        if let Some(wm) = watermark {
            persistence.advance_watermark(wm);
        }
        for item in &batch {
            if !is_provider_output_item(item) {
                ledger.estimated_since_model = ledger
                    .estimated_since_model
                    .saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
            }
        }
        *items = next;
    }
    if let Some(message) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(message.clone()));
    }
    Ok(())
}

fn starts_prompt_user(item: &ConversationItem) -> bool {
    matches!(item, ConversationItem::User(_)) && !item.is_environment_context()
}

fn route_file_needs_upgrade(persistence: &ChatPersistence) -> bool {
    match persistence {
        ChatPersistence::File { format, .. } => matches!(
            format,
            persist::PersistenceFormat::LegacyV1 | persist::PersistenceFormat::SchemaV2
        ),
        ChatPersistence::Poisoned { .. } | ChatPersistence::Injected(_) => false,
    }
}

fn v4_file_needs_upgrade(persistence: &ChatPersistence) -> bool {
    match persistence {
        ChatPersistence::File { format, .. } => matches!(
            format,
            persist::PersistenceFormat::LegacyV1
                | persist::PersistenceFormat::SchemaV2
                | persist::PersistenceFormat::SchemaV3
        ),
        ChatPersistence::Poisoned { .. } | ChatPersistence::Injected(_) => false,
    }
}

async fn append_route(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    item: RouteItem,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    if persistence
        .session_path()
        .is_some_and(persist::take_fail_route_save)
    {
        return Err(ChatError::PersistenceFailed(
            "injected route save failure before write".into(),
        ));
    }
    let route = ConversationItem::Route(item);
    if route_file_needs_upgrade(persistence) {
        let mut next = items.try_clone()?;
        next.try_push(route)?;
        let rewrite = persistence.rewrite(&next).await;
        if recover_committed_rewrite(persistence, rewrite, failed).await? {
            *items = next;
        }
        if let Some(message) = failed.as_ref() {
            return Err(ChatError::PersistenceFailed(message.clone()));
        }
        return Ok(());
    }
    let prepared_route = items.prepare_item(route, false)?;
    match persistence.append(prepared_route.item()).await {
        Ok(()) => {
            items.push_prepared(prepared_route);
            Ok(())
        }
        Err(err @ ChatError::OversizedJsonlItem { .. }) => Err(err),
        Err(err) => {
            // A short write on an existing v3/v4 file can leave a partial line.
            // The v1/v2 upgrade rewrites atomically and does not use this path.
            if matches!(
                persistence,
                ChatPersistence::File {
                    format: persist::PersistenceFormat::SchemaV3
                        | persist::PersistenceFormat::SchemaV4,
                    ..
                }
            ) {
                *failed = Some(err.to_string());
            }
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn append_client_user(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    next_prompt_index: &mut u64,
    history_epoch: u64,
    notices: &NoticeBook,
    meta_state: &mut MetaWriteState,
    mut item: UserItem,
    mut prepared: PreparedContent,
    mut meta: ClientMessageMeta,
) -> Result<PromptAccepted, PromptInsertError> {
    if rewind_pause.is_some() {
        return Err(client_content::reject_uncommitted(prepared));
    }
    if failed.is_some() {
        // This attempt has not written a user item. Reclaim only when the unlink works.
        return Err(client_content::reject_uncommitted(prepared));
    }
    let Some(session_path) = persistence.session_path().map(std::path::PathBuf::from) else {
        return Err(client_content::reject_uncommitted(prepared));
    };
    let store = match client_content::ClientContentStore::open(&session_path) {
        Ok(store) => store,
        Err(_) => {
            *failed = Some("client content store unavailable".into());
            let _ = prepared.disarm();
            return Err(PromptInsertError::CommitUnknown);
        }
    };
    if let Err(error) = store.load(prepared.content_ref()).await {
        let message = error.to_string();
        if message.contains("damaged") || message.contains("hash") {
            return Err(client_content::reject_uncommitted(prepared));
        }
        *failed = Some(message);
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    if meta.message_id.trim().is_empty() || meta.content_ref != *prepared.content_ref() {
        return Err(client_content::reject_uncommitted(prepared));
    }
    if client_content::take_append_fault(&session_path) {
        return Err(client_content::reject_uncommitted(prepared));
    }
    if item.prompt_index.is_none() {
        match reserve_prompt_index(
            persistence,
            items,
            ledger,
            next_prompt_index,
            failed,
            meta_state,
            rewind_pause,
            history_epoch,
            notices,
        ) {
            Ok(index) => item.prompt_index = Some(index),
            Err(_) => return Err(client_content::reject_uncommitted(prepared)),
        }
    }
    meta.history_epoch = history_epoch;
    let message_id = meta.message_id.clone();
    item.client_message = Some(meta);
    let stored = ConversationItem::User(item);
    let stored_prepared = match items.prepare_item(stored, true) {
        Ok(value) => value,
        Err(_) => return Err(client_content::reject_uncommitted(prepared)),
    };
    // Same interrupted-tool repair as `push`, before the client user is written.
    let repaired = match items.repair(1) {
        Ok(value) => value,
        Err(_) => return Err(client_content::reject_uncommitted(prepared)),
    };
    if repaired > 0 {
        let rewrite = persistence.rewrite(items).await;
        if let Err(err) = recover_committed_rewrite(persistence, rewrite, failed).await {
            *failed = Some(err.to_string());
            return Err(client_content::reject_uncommitted(prepared));
        }
        if failed.is_some() {
            // The repair replace committed, but the writer did not reopen.
            // The client user was never appended.
            return Err(client_content::reject_uncommitted(prepared));
        }
    }
    if let Err(error) = persistence.verify_first_raw_append() {
        *failed = Some(error.to_string());
        return Err(client_content::reject_uncommitted(prepared));
    }
    prepared.begin_append();
    if let Err(error) = persistence
        .append_after_tail_validation(stored_prepared.item(), None)
        .await
    {
        if matches!(error, ChatError::OversizedJsonlItem { .. }) {
            return Err(client_content::reject_uncommitted(prepared));
        }
        *failed = Some(error.to_string());
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    if client_content::take_flush_fault(&session_path) {
        *failed = Some("injected client content flush failure".into());
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    if let Err(error) = persistence.flush_sync().await {
        *failed = Some(error.to_string());
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    if !is_provider_output_item(stored_prepared.item()) {
        ledger.estimated_since_model =
            ledger
                .estimated_since_model
                .saturating_add(estimate_items_tokens(std::slice::from_ref(
                    stored_prepared.item(),
                )));
    }
    items.push_prepared(stored_prepared);
    if client_content::take_receipt_fault(&session_path) {
        *failed = Some("injected client content receipt failure".into());
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    client_content::pause_after_prefix(&session_path).await;
    let _ = prepared.confirm_committed();
    Ok(PromptAccepted {
        message_id: message_id.clone(),
        prompt_id: message_id,
        history_epoch,
    })
}

async fn push(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    item: ConversationItem,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    if starts_prompt_user(&item) && items.has_missing_tool_repairs(true) {
        let mut next = items.try_clone()?;
        if next.repair(1)? > 0 {
            let rewrite = persistence.rewrite(&next).await;
            if recover_committed_rewrite(persistence, rewrite, failed).await? {
                *items = next;
            }
            if let Some(msg) = failed.as_ref() {
                return Err(ChatError::PersistenceFailed(msg.clone()));
            }
        }
    }
    let prepared_item = items.prepare_item(item, true)?;
    append_prepared_item(
        persistence,
        items,
        ledger,
        failed,
        history_epoch,
        prepared_item,
        None,
    )
    .await
}

#[derive(Clone, Copy)]
enum AutoTitlePick {
    User {
        index: usize,
        include_raw_content: bool,
    },
    Assistant {
        index: usize,
    },
}

fn estimate_auto_title_pick_bytes(items: &HistoryItems, pick: AutoTitlePick) -> usize {
    let base = std::mem::size_of::<ConversationItem>();
    let heap = match pick {
        AutoTitlePick::User {
            index,
            include_raw_content,
        } => {
            let ConversationItem::User(user) = &items[index] else {
                return base;
            };
            let content_len = if include_raw_content {
                user.content.len()
            } else {
                0
            };
            let authored_len = user.user_authored_text.as_ref().map_or(0, String::len);
            let skill_len = user
                .skill_invocation
                .as_ref()
                .map_or(0, |s| s.name.len() + s.original_input.len());
            content_len + authored_len + skill_len
        }
        AutoTitlePick::Assistant { index } => {
            let ConversationItem::Assistant(assistant) = &items[index] else {
                return base;
            };
            assistant.content.len()
        }
    };
    base.saturating_add(heap)
}

fn collect_auto_title_context(
    items: &HistoryItems,
    boundary: &crate::model_context::ModelContextBoundary,
    history_epoch: u64,
    max_messages: usize,
) -> ChatResult<Option<crate::AutoTitleContext>> {
    let mut meta_count = 0usize;
    for item in items.iter() {
        if matches!(
            item,
            ConversationItem::SessionMeta(meta) if !meta.is_creation_source_only()
        ) {
            meta_count += 1;
        }
    }
    if meta_count > 0 || max_messages == 0 {
        return Ok(None);
    }
    let excluded = boundary.applicable_indexes(items, history_epoch);
    let mut skipping = false;
    let mut last_user: Option<(usize, bool)> = None;
    let mut recent: std::collections::VecDeque<AutoTitlePick> =
        std::collections::VecDeque::with_capacity(max_messages.min(items.len()));
    for (index, item) in items.iter().enumerate() {
        match item {
            ConversationItem::User(user) => {
                if item.is_environment_context() {
                    continue;
                }
                if !user.interjection {
                    skipping = user.prompt_index.is_some_and(|idx| excluded.contains(&idx));
                }
                if skipping {
                    continue;
                }
                let include_raw_content = user.skill_invocation.is_none()
                    && user.user_authored_text.is_none()
                    && user.client_message.is_none();
                if recent.len() == max_messages {
                    recent.pop_front();
                }
                last_user = Some((index, include_raw_content));
                recent.push_back(AutoTitlePick::User {
                    index,
                    include_raw_content,
                });
            }
            ConversationItem::Assistant(assistant) => {
                if skipping
                    || assistant.content.trim().is_empty()
                    || protocol::RequestBuilder::is_compaction_display_copy(items, index)
                {
                    continue;
                }
                if recent.len() == max_messages {
                    recent.pop_front();
                }
                recent.push_back(AutoTitlePick::Assistant { index });
            }
            _ => {}
        }
    }
    if !recent
        .iter()
        .any(|pick| matches!(pick, AutoTitlePick::User { .. }))
    {
        if let Some((index, include_raw_content)) = last_user {
            if recent.len() == max_messages {
                recent.pop_front();
            }
            recent.push_front(AutoTitlePick::User {
                index,
                include_raw_content,
            });
        }
    }
    if recent.is_empty() {
        return Ok(None);
    }
    let mut pre_bytes = 0usize;
    for &pick in &recent {
        pre_bytes = pre_bytes.saturating_add(estimate_auto_title_pick_bytes(items, pick));
    }
    let mut reservation = items
        .budget()
        .map(|budget| {
            budget
                .try_reserve(0, pre_bytes)
                .map_err(|_| ChatError::ContentBudgetExceeded)
        })
        .transpose()?;
    let mut dialog_items = Vec::with_capacity(recent.len());
    let mut exact_bytes = recent
        .len()
        .saturating_mul(std::mem::size_of::<ConversationItem>());
    for pick in recent {
        let projected = match pick {
            AutoTitlePick::User {
                index,
                include_raw_content,
            } => {
                let ConversationItem::User(user) = &items[index] else {
                    unreachable!("indexed user item");
                };
                ConversationItem::User(protocol::UserItem {
                    content: if include_raw_content {
                        user.content.clone()
                    } else {
                        String::new()
                    },
                    images: Vec::new(),
                    prompt_index: user.prompt_index,
                    skill_invocation: user.skill_invocation.clone(),
                    created_at: None,
                    interjection: user.interjection,
                    client_message: user.client_message.clone(),
                    user_authored_text: user.user_authored_text.clone(),
                })
            }
            AutoTitlePick::Assistant { index } => {
                let ConversationItem::Assistant(assistant) = &items[index] else {
                    unreachable!("indexed assistant item");
                };
                ConversationItem::Assistant(protocol::AssistantItem {
                    content: assistant.content.clone(),
                    tool_calls: Vec::new(),
                    created_at: None,
                    display: None,
                    phase: assistant.phase.clone(),
                    responses_tool_ids_paired: None,
                })
            }
        };
        exact_bytes = exact_bytes.saturating_add(protocol::item_heap_bytes(&projected, true));
        dialog_items.push(projected);
    }
    if let (Some(budget), Some(res)) = (items.budget(), reservation.as_mut()) {
        if let Some(extra) = exact_bytes.checked_sub(pre_bytes).filter(|&e| e > 0) {
            let mut extra_res = budget
                .try_reserve(0, extra)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            res.merge_same_owner(&mut extra_res)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        }
    }
    Ok(Some(crate::AutoTitleContext {
        history_epoch,
        meta_count,
        dialog_items,
        _budget_reservation: reservation.map(std::sync::Arc::new),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn push_auto_title_if_unset(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    title: String,
    expected_meta_count: usize,
    expected_history_epoch: u64,
    history_epoch: u64,
) -> ChatResult<bool> {
    rewind_blocked(rewind_pause)?;
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    if title.trim().is_empty() || history_epoch != expected_history_epoch {
        return Ok(false);
    }
    let meta_count = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::SessionMeta(meta) if !meta.is_creation_source_only()
            )
        })
        .count();
    if meta_count != expected_meta_count || meta_count > 0 {
        return Ok(false);
    }
    let prepared_item = items.prepare_item(
        ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some(title),
            manual: false,
            creation_source: None,
        }),
        true,
    )?;
    append_prepared_item(
        persistence,
        items,
        ledger,
        failed,
        history_epoch,
        prepared_item,
        None,
    )
    .await?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn push_tool_result_with_binding(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    item: protocol::ToolResultItem,
    binding: Option<crate::ToolResultBinding>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    if let Some(binding) = &binding {
        if binding.version != crate::identity_batch::TOOL_RESULT_BINDING_VERSION {
            return Err(ChatError::PersistenceFailed(
                "unsupported tool result binding version".into(),
            ));
        }
        if binding.provider_call_id != item.tool_call_id {
            return Err(ChatError::PersistenceFailed(
                "tool result binding provider_call_id mismatch".into(),
            ));
        }
        let batch_pos = items
            .iter()
            .rposition(|existing| {
                matches!(
                    existing,
                    ConversationItem::User(_) | ConversationItem::Assistant(_)
                )
            })
            .filter(|idx| matches!(items[*idx], ConversationItem::Assistant(_)))
            .ok_or_else(|| {
                ChatError::PersistenceFailed(
                    "tool result binding requires an active trailing assistant batch".into(),
                )
            })?;
        let Some(batch) = items.tool_batch(batch_pos) else {
            return Err(ChatError::PersistenceFailed(
                "active assistant has no tool_batch_identity".into(),
            ));
        };
        if batch.batch_id != binding.batch_id {
            return Err(ChatError::PersistenceFailed(
                "tool result binding batch_id does not match active batch".into(),
            ));
        }
        let Some(entry) = batch.entries.iter().find(|e| {
            e.assistant_offset == binding.assistant_offset && e.raw_index == binding.raw_index
        }) else {
            return Err(ChatError::PersistenceFailed(
                "tool result binding coordinates missing from batch".into(),
            ));
        };
        if !entry.selected
            || entry.display_id.as_deref() != Some(binding.display_id.as_str())
            || entry.provider_call_id != binding.provider_call_id
        {
            return Err(ChatError::PersistenceFailed(
                "tool result binding does not match selected batch entry".into(),
            ));
        }
        let already_occupied = (batch_pos + 1..items.len()).any(|idx| {
            items.tool_result_binding(idx).is_some_and(|existing| {
                existing.batch_id == binding.batch_id
                    && existing.assistant_offset == binding.assistant_offset
                    && existing.raw_index == binding.raw_index
            })
        });
        if already_occupied {
            return Err(ChatError::PersistenceFailed(
                "tool result binding slot already occupied".into(),
            ));
        }
        if matches!(persistence, ChatPersistence::File { .. }) && !persistence.is_v4() {
            return Err(ChatError::PersistenceFailed(
                "tool result binding requires v4 transcript".into(),
            ));
        }
    }
    let prepared_item =
        items.prepare_item_with_binding(ConversationItem::ToolResult(item), binding, true)?;
    append_prepared_item(
        persistence,
        items,
        ledger,
        failed,
        history_epoch,
        prepared_item,
        None,
    )
    .await
}

// V4 replay trusts only explicit bindings. Convert closed, unambiguous
// observations once, on the write that actually upgrades the transcript.
// Never infer bindings for an unbound row in an existing V4 log.
fn prepare_legacy_upgrade(
    persistence: &ChatPersistence,
    history: &mut HistoryItems,
    history_epoch: u64,
    planned: Option<crate::IdentityWatermark>,
) -> ChatResult<Option<crate::IdentityWatermark>> {
    if !v4_file_needs_upgrade(persistence) {
        return Ok(None);
    }
    let executor = persistence
        .session_path()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("legacy");
    let watermark = planned.unwrap_or_else(|| crate::IdentityWatermark::fresh(history_epoch));
    crate::identity_batch::upgrade_legacy_observations(history, executor, watermark)
}

async fn append_prepared_item(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    history_epoch: u64,
    prepared_item: crate::history_items::PreparedItem,
    workspace: Option<&Arc<protocol::ContentWorkspace>>,
) -> ChatResult<()> {
    if persist::requires_v4(prepared_item.item()) && v4_file_needs_upgrade(persistence) {
        persist::validate_jsonl_items(std::slice::from_ref(prepared_item.item()))?;
        let is_provider_output = is_provider_output_item(prepared_item.item());
        let estimated_tokens = estimate_items_tokens(std::slice::from_ref(prepared_item.item()));
        let mut next = items.try_clone()?;
        let watermark = prepare_legacy_upgrade(persistence, &mut next, history_epoch, None)?;
        next.try_push_prepared(prepared_item)?;
        let rewrite = persistence
            .rewrite_guarded_v4(&next, None, watermark.as_ref(), None, None, None)
            .await;
        if recover_committed_rewrite(persistence, rewrite, failed).await? {
            if let Some(wm) = watermark {
                persistence.advance_watermark(wm);
            }
            if !is_provider_output {
                ledger.estimated_since_model = ledger
                    .estimated_since_model
                    .saturating_add(estimated_tokens);
            }
            *items = next;
        }
        if let Some(message) = failed.as_ref() {
            return Err(ChatError::PersistenceFailed(message.clone()));
        }
        return Ok(());
    }
    let result = match workspace {
        Some(workspace) => {
            persistence
                .append_owned(
                    prepared_item.item(),
                    prepared_item.tool_result_binding(),
                    workspace,
                )
                .await
        }
        None => {
            persistence
                .append_with_binding(prepared_item.item(), prepared_item.tool_result_binding())
                .await
        }
    };
    match result {
        Ok(()) => {
            if !is_provider_output_item(prepared_item.item()) {
                ledger.estimated_since_model =
                    ledger
                        .estimated_since_model
                        .saturating_add(estimate_items_tokens(std::slice::from_ref(
                            prepared_item.item(),
                        )));
            }
            items.push_prepared(prepared_item);
            Ok(())
        }
        Err(err @ (ChatError::OversizedJsonlItem { .. } | ChatError::ContentBudgetExceeded)) => {
            Err(err)
        }
        Err(err) => {
            *failed = Some(err.to_string());
            Err(err)
        }
    }
}

fn apply_system_prompt_ledger_update(
    ledger: &mut TokenLedger,
    old_sys_tokens: u64,
    new_sys_tokens: u64,
    inserted: bool,
) {
    let delta = (new_sys_tokens as i128 - old_sys_tokens as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    if let Some(total) = ledger.authoritative_total {
        ledger.authoritative_total = Some(total.saturating_add_signed(delta));
        ledger.estimate_at_last_response = ledger
            .estimate_at_last_response
            .saturating_add_signed(delta);
        if inserted {
            ledger.usage_anchor_item_count = ledger.usage_anchor_item_count.saturating_add(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn update_system_prompt_impl(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
    next_prompt_index: u64,
    boundary: &mut crate::model_context::ModelContextBoundary,
    system_prompt: String,
) -> ChatResult<bool> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let Some(swap) = items.begin_update_system_prompt(system_prompt)? else {
        return Ok(false);
    };
    let new_sys_tokens = crate::usage::estimate_items_tokens(&items[..1]);
    match persistence {
        ChatPersistence::File { .. } => {
            let wm = persistence.watermark().cloned();
            let admit = || true;
            let rewrite = persistence
                .rewrite_guarded_v4(items, None, wm.as_ref(), None, Some(&admit), None)
                .await;
            match recover_committed_rewrite(persistence, rewrite, failed).await {
                Ok(true) => {
                    let (old_sys_tokens, inserted) = items.commit_system_prompt(swap);
                    apply_system_prompt_ledger_update(
                        ledger,
                        old_sys_tokens,
                        new_sys_tokens,
                        inserted,
                    );
                    let _ = persist_meta(
                        persistence,
                        items,
                        ledger,
                        next_prompt_index,
                        meta_state,
                        history_epoch,
                        notices,
                    );
                    store_boundary(boundary, persistence, items, history_epoch);
                    if let Some(message) = failed.as_ref() {
                        return Err(ChatError::PersistenceFailed(message.clone()));
                    }
                    Ok(true)
                }
                Ok(false) => {
                    items.rollback_system_prompt(swap);
                    Ok(false)
                }
                Err(err) => {
                    items.rollback_system_prompt(swap);
                    Err(err)
                }
            }
        }
        ChatPersistence::Injected(_) => {
            let (old_sys_tokens, inserted) = items.commit_system_prompt(swap);
            apply_system_prompt_ledger_update(ledger, old_sys_tokens, new_sys_tokens, inserted);
            Ok(true)
        }
        ChatPersistence::Poisoned { .. } => {
            items.rollback_system_prompt(swap);
            Err(ChatError::PersistenceFailed(
                "session persistence writer is closed".into(),
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn replace(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &TokenLedger,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: &mut u64,
    notices: &mut NoticeBook,
    rewind_history: &HistoryItems,
    next_prompt_index: u64,
    next: HistoryItems,
    precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
    admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
    commit: Option<crate::commands::HistoryCommit>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let next_epoch = history_epoch.saturating_add(1);
    let wm_next = persistence.watermark().cloned().map(|mut wm| {
        wm.history_epoch = next_epoch;
        wm
    });
    let rewrite = persistence
        .rewrite_guarded_v4(&next, None, wm_next.as_ref(), precondition, admit, commit)
        .await;
    match recover_committed_rewrite(persistence, rewrite, failed).await {
        Ok(true) => {
            meta_state.clear_tool_waits();
            *items = next;
            notices.retain_recoverable_members(rewind_history, items);
            *history_epoch = next_epoch;
            persistence.sync_watermark_epoch(next_epoch);
            let _ = persist_meta(
                persistence,
                items,
                ledger,
                next_prompt_index,
                meta_state,
                *history_epoch,
                notices,
            );
            if let Some(message) = failed.as_ref() {
                return Err(ChatError::PersistenceFailed(message.clone()));
            }
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(ChatError::PreconditionRejected) => Err(ChatError::PreconditionRejected),
        // A guarded waiting rewrite only modifies a sibling temporary file
        // before its atomic commit. An uncommitted error leaves the original
        // writer and pending question available for an explicit retry.
        Err(err) if admit.is_some() => Err(err),
        Err(err) => {
            *failed = Some(err.to_string());
            Err(err)
        }
    }
}

fn store_boundary(
    boundary: &mut crate::model_context::ModelContextBoundary,
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    history_epoch: u64,
) {
    boundary.rebind(items, history_epoch);
    if let Some(path) = persistence.session_path() {
        let _ = boundary.store(path);
    }
}

fn snapshot<T>(failed: &Option<String>, build: impl FnOnce() -> T) -> ChatResult<T> {
    if let Some(msg) = failed {
        Err(ChatError::PersistenceFailed(msg.clone()))
    } else {
        Ok(build())
    }
}

#[derive(Default)]
struct RequestExtension {
    text: String,
    _claim: Option<protocol::ContentReservation>,
}
impl RequestExtension {
    fn copy(source: &str, budget: Option<&Arc<protocol::ContentBudget>>) -> ChatResult<Self> {
        let claim = if source.is_empty() {
            None
        } else {
            budget
                .map(|b| b.try_reserve(0, source.len()))
                .transpose()
                .map_err(|_| ChatError::ContentBudgetExceeded)?
        };
        Ok(Self {
            text: source.to_owned(),
            _claim: claim,
        })
    }
}
impl std::ops::Deref for RequestExtension {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

#[allow(clippy::too_many_arguments)]
async fn repair_and_build(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notice_seq: u64,
    tools: Vec<protocol::ToolSpec>,
    provider_scope: protocol::ProviderScope,
    extension_context: String,
    boundary: &crate::model_context::ModelContextBoundary,
    fork_boundary: Option<&crate::compact::ForkBoundary>,
) -> ChatResult<ChatRequest> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    if persistence.is_v4() || items.has_v4_metadata() {
        let batches = items.tool_batches_vec();
        let bindings = items.tool_result_bindings_vec();
        crate::identity_batch::validate_history_identities(items, &batches, &bindings)?;
    }
    if items.has_missing_tool_repairs(true) {
        let mut next = items.try_clone()?;
        if next.repair(0)? > 0 {
            let rewrite = persistence.rewrite(&next).await;
            if recover_committed_rewrite(persistence, rewrite, failed).await? {
                *items = next;
            }
            if let Some(message) = failed.as_ref() {
                return Err(ChatError::PersistenceFailed(message.clone()));
            }
        }
    }
    let excluded = boundary.applicable_indexes(items, history_epoch);
    let selected = protocol::RequestBuilder::selected_indices(items, &excluded);
    let insert = !extension_context.is_empty()
        && !selected
            .clone()
            .next()
            .is_some_and(|index| matches!(items[index], ConversationItem::System(_)));
    let mut request = protocol::RequestBuilder::copy_model_context(
        items,
        &excluded,
        provider_scope,
        tools,
        &extension_context,
        persistence.session_path(),
        items.budget(),
    )
    .map_err(|_| ChatError::ContentBudgetExceeded)?;
    if let Some(fork) = fork_boundary {
        let row = fork
            .locate(&request.items)
            .ok_or(ChatError::PreconditionRejected)?;
        if fork.original != fork.projected {
            let mut projected = request.items.clone();
            let ConversationItem::SystemReminder(reminder) = &mut projected[row] else {
                unreachable!()
            };
            reminder.content.clone_from(&fork.projected);
            request
                .replace_projected_items(projected)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        }
    }
    let insert = usize::from(insert);
    let mut projection = RequestProjection::new(
        items,
        persistence.is_v4(),
        &excluded,
        ledger.usage_anchor_item_count,
    );
    for &(row, notice) in &projection.shortened {
        request.shorten_tool_result(row + insert, notice);
    }
    for row in &mut projection.search_rows {
        *row += insert;
    }
    let observed_tool_search_rows = crate::commands::ObservedResultRows::collect(
        std::mem::take(&mut projection.search_rows),
        items.budget(),
    )?;
    let live_rows = crate::commands::LiveRequestRows::collect(
        selected.enumerate().filter_map(|(row, index)| {
            Some((
                row + insert,
                projection.live_row(row, insert, items.live_row(index)?),
            ))
        }),
        items.budget(),
    )?;
    ledger.invalidate_if_generation_changed(extension_generation(&extension_context));
    let mut projected_ledger = projection.ledger(ledger);
    if projected_ledger
        .deferred_overflow
        .is_some_and(|pending| !pending.matches_prefix(&request))
    {
        // A changed system prompt or tool roster can remove the overflow.
        // Only invalidate this projection, leaving the source ledger intact.
        projected_ledger.clear_authoritative();
    }
    Ok(ChatRequest {
        live_rows,
        observed_tool_search_rows,
        request: request.freeze(),
        ledger: projected_ledger,
        anchor: RequestAnchor {
            history_epoch,
            item_count: items.len() as u64,
            notice_seq,
        },
    })
}

fn extension_generation(context: &str) -> u64 {
    if context.is_empty() {
        return 0;
    }
    let digest = Sha256::digest(context.as_bytes());
    u64::from_be_bytes(digest[..8].try_into().expect("sha256 is 32 bytes"))
}

#[allow(clippy::too_many_arguments)]
fn update_usage_baseline(
    persistence: &ChatPersistence,
    items: &HistoryItems,
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
    usage: TokenUsage,
    extension_context: &str,
    boundary: &crate::model_context::ModelContextBoundary,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let indexes = boundary.applicable_indexes(items, history_epoch);
    ledger.update_context_baseline(
        &usage,
        RequestProjection::estimate(items, persistence.is_v4(), &indexes, extension_context),
        items.len() as u64,
    );
    let _ = persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_state,
        history_epoch,
        notices,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reseed_after_compaction(
    persistence: &ChatPersistence,
    current: &HistoryItems,
    candidate: Vec<ConversationItem>,
    boundary: &crate::model_context::ModelContextBoundary,
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
    extension_context: &str,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let mut next;
    let items = if current[..] == candidate {
        current
    } else {
        next = HistoryItems::unbudgeted(candidate);
        attach_compact_identities(current, &mut next)?;
        &next
    };
    let indexes = boundary.applicable_indexes(items, history_epoch);
    ledger.reseed_after_compaction(
        RequestProjection::estimate(items, persistence.is_v4(), &indexes, extension_context),
        items.len() as u64,
    );
    ledger.authoritative_notice_seq = max_notice_seq(items);
    let _ = persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_state,
        history_epoch,
        notices,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reseed_for_rewind(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    *ledger = ledger.for_rewind(items);
    let _ = persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_state,
        history_epoch,
        notices,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reserve_prompt_index(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &TokenLedger,
    next_prompt_index: &mut u64,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
) -> ChatResult<u64> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let reserved = *next_prompt_index;
    *next_prompt_index = next_prompt_index.saturating_add(1);
    match persist_meta(
        persistence,
        items,
        ledger,
        *next_prompt_index,
        meta_state,
        history_epoch,
        notices,
    ) {
        Ok(()) => Ok(reserved),
        Err(error) => {
            *next_prompt_index = reserved;
            Err(error.into())
        }
    }
}

fn attach_prefix_identities(source: &HistoryItems, dest: &mut HistoryItems) -> ChatResult<()> {
    let limit = dest.len().min(source.len());
    let mut matched = 0usize;
    while matched < limit && dest[matched] == source[matched] {
        matched += 1;
    }
    for idx in 0..matched {
        let batch = source.tool_batch(idx).cloned();
        let binding = source.tool_result_binding(idx).cloned();
        if batch.is_some() || binding.is_some() {
            dest.set_identities_at(idx, batch, binding)?;
        }
    }
    let mut src_start = matched;
    while src_start < source.len()
        && crate::identity_batch::is_leading_envelope_item(&source[src_start])
    {
        src_start += 1;
    }
    let mut dst_start = matched;
    while dst_start < dest.len()
        && crate::identity_batch::is_leading_envelope_item(&dest[dst_start])
    {
        dst_start += 1;
    }
    if src_start != matched || dst_start != matched {
        let mut offset = 0usize;
        while src_start + offset < source.len()
            && dst_start + offset < dest.len()
            && source[src_start + offset] == dest[dst_start + offset]
        {
            let s_idx = src_start + offset;
            let d_idx = dst_start + offset;
            let batch = source.tool_batch(s_idx).cloned();
            let binding = source.tool_result_binding(s_idx).cloned();
            if batch.is_some() || binding.is_some() {
                dest.set_identities_at(d_idx, batch, binding)?;
            }
            offset += 1;
        }
    }
    sanitize_identities(dest)
}

fn sanitize_identities(dest: &mut HistoryItems) -> ChatResult<()> {
    let mut batches = dest.tool_batches_vec();
    let mut bindings = dest.tool_result_bindings_vec();
    crate::identity_batch::sanitize_history_identities(dest, &mut batches, &mut bindings)?;
    for idx in 0..dest.len() {
        if batches[idx].is_none() && dest.tool_batch(idx).is_some()
            || bindings[idx].is_none() && dest.tool_result_binding(idx).is_some()
        {
            dest.set_identities_at(idx, batches[idx].clone(), bindings[idx].clone())?;
        }
    }
    Ok(())
}

fn user_identity(item: &ConversationItem) -> Option<String> {
    use sha2::{Digest, Sha256};
    if !starts_prompt_user(item) {
        return None;
    }
    // Include the persisted timestamp and client identity, not the row's position.
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(item).ok()?)
    ))
}

fn launch_calls(
    items: &[ConversationItem],
) -> (
    std::collections::HashSet<&str>,
    std::collections::HashSet<String>,
) {
    let mut tasks = std::collections::HashSet::new();
    let mut calls = std::collections::HashSet::new();
    for item in items {
        match item {
            ConversationItem::Assistant(a) => calls.extend(
                a.tool_calls
                    .iter()
                    .filter(|c| matches!(c.name.as_str(), "bash" | "tool_call"))
                    .map(|c| c.id.as_str()),
            ),
            ConversationItem::ToolResult(r) => {
                if let Some(id) = crate::usage::background_launch(r).and_then(|d| d.task_id) {
                    tasks.insert(id);
                }
            }
            ConversationItem::BackendToolCall(c) => {
                calls.insert(c.id.as_str());
            }
            _ => {}
        }
    }
    (calls, tasks)
}

fn legacy_delivery(item: &ConversationItem, id: &str, task: &str) -> bool {
    matches!(item,ConversationItem::ToolResult(r) if r.tool_call_id==id && crate::usage::legacy_task_exit(r).is_some_and(|(found,_)|found==task))
}

fn rewind_notices(
    current: &NoticeBook,
    history: &[ConversationItem],
    kept: &[ConversationItem],
    origins: Vec<(String, String)>,
) -> ChatResult<NoticeBook> {
    let mut next = current.clone();
    let book = next.observations.get_or_insert_default();
    let mut users = history.iter().filter_map(user_identity);
    let mut retained = std::collections::HashSet::new();
    let prefix = kept
        .iter()
        .filter_map(user_identity)
        .all(|id| users.next().as_ref() == Some(&id) && retained.insert(id));
    let cut = users.next().and_then(|id| {
        book.cuts
            .get(&id)
            .filter(|cut| {
                prefix
                    && cut.user_id == id
                    && cut.branch_id <= book.branch_id
                    && cut.submit_seq <= book.high_water
            })
            .map(|c| c.submit_seq)
    });
    if cut.is_none() && !book.submissions.is_empty() {
        tracing::warn!("missing trustworthy rewind cut, revoking task observations");
    }
    book.cuts.retain(|id, _| retained.contains(id));
    let (before, launched) = launch_calls(history);
    let (after, surviving) = launch_calls(kept);
    book.discarded_tasks
        .extend(launched.difference(&surviving).cloned());
    for (id, call) in origins {
        if !surviving.contains(&id)
            && !call.is_empty()
            && before.contains(call.as_str())
            && !after.contains(call.as_str())
        {
            book.discarded_tasks.insert(id);
        }
    }
    let mut notices = std::collections::HashSet::new();
    let mut builtins = Vec::new();
    for item in kept {
        match item {
            ConversationItem::BackgroundTaskNotice(n) => {
                for entry in &n.entries {
                    notices.insert((&n.delivery_id, n.notice_seq, &entry.task_id));
                }
            }
            ConversationItem::ToolResult(r) => {
                if let Some(rows) = r.display.as_ref().and_then(|v| v.get("task_delivery")) {
                    builtins.extend(
                        serde_json::from_value::<Vec<tools::DeliveryProof>>(rows.clone())
                            .unwrap_or_default(),
                    );
                }
            }
            _ => {}
        }
    }
    book.submissions.retain(|id, batch| {
        let a = &batch.anchor;
        if a.request_id != *id
            || a.branch_id > book.branch_id
            || a.submit_seq == 0
            || a.submit_seq > cut.unwrap_or(0)
        {
            return false;
        }
        batch.deliveries.retain(|p| {
            !book.discarded_tasks.contains(&p.task_id)
                && match &p.kind {
                    tools::DeliveryProofKind::Notice {
                        delivery_id,
                        notice_seq,
                    } => notices.contains(&(delivery_id, *notice_seq, &p.task_id)),
                    tools::DeliveryProofKind::Builtin { .. } => builtins.contains(p),
                    tools::DeliveryProofKind::ToolResultCallId(id) => {
                        kept.iter().any(|i| legacy_delivery(i, id, &p.task_id))
                    }
                    _ => false,
                }
        });
        !batch.deliveries.is_empty()
    });
    book.branch_id = book
        .branch_id
        .checked_add(1)
        .ok_or(ChatError::PreconditionRejected)?;
    next.pending_results.retain(|id, row| {
        kept.iter().any(|item| match item {
            ConversationItem::AgentMessage(m) => {
                m.message_id == *id && m.notice_seq == row.notice_seq
            }
            _ => false,
        })
    });
    next.receipts.retain(|key, seq| {
        !(key.starts_with("bg_task\0") || key.starts_with("bg_members\0"))
            || notices.iter().any(|(_, s, _)| s == seq)
    });
    next.background_task_ids
        .retain(|id, _| next.receipts.contains_key(&bg_task_notice_key(id)));
    next.retain_recoverable_members(&[], kept);
    Ok(next)
}

#[allow(clippy::too_many_arguments)]
async fn prepare_rewind(
    persistence: &mut ChatPersistence,
    items: &HistoryItems,
    rewind_history: &HistoryItems,
    ledger: &TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    rewind_pause: &mut Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
    cache_lineage: &CacheLineage,
    new_items: Vec<ConversationItem>,
    txn_id: String,
    task_origins: Vec<(String, String)>,
) -> ChatResult<RewindPrepareInfo> {
    snapshot(failed, || ())?;
    rewind_blocked(rewind_pause)?;
    let Some(path) = persistence.session_path().map(PathBuf::from) else {
        return Err(ChatError::PersistenceFailed(
            "cannot rewind an injected append-only writer".into(),
        ));
    };
    let mut new_items = HistoryItems::adopt(new_items, items.budget())?;
    let merged = rewind_history.merged(items, true)?;
    let retained = rewind_notices(notices, &merged, &new_items, task_origins)?;
    if items.has_v4_metadata() || rewind_history.has_v4_metadata() {
        if new_items.len() <= items.len() && new_items[..] == items[..new_items.len()] {
            attach_prefix_identities(items, &mut new_items)?;
        } else {
            attach_prefix_identities(&merged, &mut new_items)?;
        }
    }
    crate::lease::pause_rewind(&path).await;
    persistence.flush_sync().await?;
    let next_epoch = history_epoch.saturating_add(1);
    let ChatPersistence::File {
        writer,
        version_floor,
        watermark,
        skipped_raw_lines,
        ..
    } = persistence
    else {
        unreachable!("validated file-backed rewind");
    };
    let wm_next = watermark.clone().map(|mut wm| {
        wm.history_epoch = next_epoch;
        wm
    });
    let tool_batches = new_items.tool_batches_vec();
    let tool_result_bindings = new_items.tool_result_bindings_vec();
    let v4_view = persist::V4WriteView {
        version_floor: *version_floor,
        watermark: wm_next.as_ref(),
        tool_batches: &tool_batches,
        tool_result_bindings: &tool_result_bindings,
    };
    let conversation_tmp = sidecar_suffix(&path, &format!(".rewind-{txn_id}.tmp"));
    writer.verify_history_path(&path)?;
    writer.verify_raw_tail(&path, writer.raw_tail())?;
    let rewritten_tail = persist::write_jsonl_file_keeping_raw_with_tail_v4(
        &conversation_tmp,
        &path,
        &new_items,
        skipped_raw_lines,
        writer.raw_tail().map(|span| (&*writer, span)),
        Some(&v4_view),
    )
    .await?;
    let meta_tmp = sidecar_suffix(
        &crate::usage::meta_path_for(&path),
        &format!(".rewind-{txn_id}.tmp"),
    );
    let new_ledger = ledger.for_rewind(&new_items);
    let meta = SessionMeta::new(
        next_prompt_index,
        new_items.len() as u64,
        new_ledger.clone(),
    )
    .with_book(next_epoch, &retained)
    .with_cache_lineage(cache_lineage.clone());
    crate::usage::write_meta_file(&meta_tmp, &meta).map_err(ChatError::from)?;
    let history_tmp = sidecar_suffix(
        &persist::rewind_history_path(&path),
        &format!(".rewind-{txn_id}.tmp"),
    );
    persist::write_jsonl_file_keeping_raw_with_tail_v4(
        &history_tmp,
        &path,
        &new_items,
        &[],
        None,
        Some(&v4_view),
    )
    .await?;
    let observations = retained.observations.clone().unwrap_or_default();
    *rewind_pause = Some(RewindPause {
        waits_changed: false,
        notices: retained,
        txn_id,
        conversation_tmp: conversation_tmp.clone(),
        meta_tmp: meta_tmp.clone(),
        history_tmp: history_tmp.clone(),
        new_items,
        new_ledger,
        malformed_tail: rewritten_tail,
    });
    Ok(RewindPrepareInfo {
        observations,
        conversation_tmp,
        meta_tmp,
        history_tmp,
    })
}

#[allow(clippy::too_many_arguments)]
async fn commit_rewind(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    rewind_history: &mut HistoryItems,
    failed: &mut Option<String>,
    rewind_pause: &mut Option<RewindPause>,
    history_epoch: &mut u64,
    notices: &mut NoticeBook,
    txn_id: String,
) -> ChatResult<()> {
    snapshot(failed, || ())?;
    let pause = rewind_pause.take().ok_or_else(|| {
        ChatError::PersistenceFailed("no rewind transaction is in progress".into())
    })?;
    if pause.txn_id != txn_id {
        *rewind_pause = Some(pause);
        return Err(ChatError::PersistenceFailed(
            "rewind transaction id mismatch".into(),
        ));
    }
    #[cfg(test)]
    if crate::rewind_txn::txn_fault::take_fail_conversation() {
        *rewind_pause = Some(pause);
        return Err(ChatError::PersistenceFailed(
            "injected conversation rename failure".into(),
        ));
    }
    let archive = match pause.new_items.try_clone() {
        Ok(value) => value,
        Err(error) => {
            *rewind_pause = Some(pause);
            return Err(error);
        }
    };
    let ChatPersistence::File {
        path,
        writer,
        format,
        version_floor,
        watermark,
        prepend_record_separator,
        skipped_raw_lines,
    } = persistence
    else {
        *rewind_pause = Some(pause);
        return Err(ChatError::PersistenceFailed(
            "cannot rewind an injected append-only writer".into(),
        ));
    };
    let session_path = path.clone();
    if let Err(error) = persist::recover_history_stage(&session_path) {
        *rewind_pause = Some(pause);
        return Err(error.into());
    }
    // This runs on the dedicated history thread. Keep the identity check and
    // rename together, without yielding to another task between them.
    if let Err(error) = writer.verify_history_path(&session_path) {
        *rewind_pause = Some(pause);
        *failed = Some(error.to_string());
        *persistence = ChatPersistence::Poisoned { path: session_path };
        return Err(error.into());
    }
    if let Err(error) = std::fs::rename(&pause.conversation_tmp, &session_path) {
        *rewind_pause = Some(pause);
        return Err(error.into());
    }
    #[cfg(test)]
    if crate::rewind_txn::txn_fault::take_fail_after_conversation() {
        *failed = Some("injected conversation failure after rename".into());
        return Err(ChatError::PersistenceFailed(
            "injected conversation rename failure after apply".into(),
        ));
    }
    if let Err(error) = crate::rewind_txn::persist_conversation_applied(&session_path) {
        *failed = Some("rewind journal update failed".into());
        return Err(ChatError::PersistenceFailed(error.to_string()));
    }
    persist::tighten_file_mode(&session_path)?;
    match persist::open_private_append_with_tail(&session_path, pause.malformed_tail).await {
        Ok(new_writer) => {
            *writer = new_writer;
            *prepend_record_separator = false;
            let effective_version = persist::effective_header_version(
                &pause.new_items,
                *version_floor,
                watermark.is_some() || pause.new_items.has_v4_metadata(),
            );
            *format = persist::PersistenceFormat::from_schema_version(effective_version);
            if effective_version == persist::JSONL_SCHEMA_VERSION {
                skipped_raw_lines.clear();
            }
        }
        Err(error) => {
            *failed = Some(error.to_string());
            return Err(error);
        }
    }
    #[cfg(test)]
    if crate::rewind_txn::txn_fault::take_fail_meta_rename() {
        *failed = Some("injected meta rename failure".into());
        return Err(ChatError::PersistenceFailed(
            "injected meta rename failure".into(),
        ));
    }
    if let Err(error) =
        tokio::fs::rename(&pause.meta_tmp, &crate::usage::meta_path_for(&session_path)).await
    {
        tracing::error!(error = %error, "rewind meta rename failed after conversation commit");
        *failed = Some(error.to_string());
        return Err(error.into());
    }
    if let Err(error) = crate::rewind_txn::persist_meta_applied(&session_path) {
        *failed = Some("rewind journal update failed".into());
        return Err(ChatError::PersistenceFailed(error.to_string()));
    }
    persist::tighten_file_mode(&crate::usage::meta_path_for(&session_path))?;
    #[cfg(test)]
    if crate::rewind_txn::txn_fault::take_fail_history_rename() {
        *failed = Some("injected history rename failure".into());
        return Err(ChatError::PersistenceFailed(
            "injected history rename failure".into(),
        ));
    }
    let history_path = persist::rewind_history_path(&session_path);
    if let Err(error) = tokio::fs::rename(&pause.history_tmp, &history_path).await {
        *failed = Some(error.to_string());
        return Err(error.into());
    }
    if let Err(error) = crate::rewind_txn::persist_history_applied(&session_path) {
        *failed = Some("rewind journal update failed".into());
        return Err(ChatError::PersistenceFailed(error.to_string()));
    }
    persist::tighten_file_mode(&history_path)?;
    persist::sync_parent_dir(&session_path)?;
    *notices = pause.notices;
    *items = pause.new_items;
    *ledger = pause.new_ledger;
    *history_epoch = history_epoch.saturating_add(1);
    persistence.sync_watermark_epoch(*history_epoch);
    *rewind_history = archive;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn restore_after_rewind_rollback(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    rewind_history: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: &mut u64,
    history_epoch: &mut u64,
    notices: &mut NoticeBook,
    failed: &mut Option<String>,
    rewind_pause: &mut Option<RewindPause>,
) -> ChatResult<()> {
    if let Some(pause) = rewind_pause.take() {
        let _ = tokio::fs::remove_file(&pause.conversation_tmp).await;
        let _ = tokio::fs::remove_file(&pause.meta_tmp).await;
        let _ = tokio::fs::remove_file(&pause.history_tmp).await;
    }
    let Some(session_path) = persistence.session_path().map(PathBuf::from) else {
        *failed = Some("rewind rollback restore failed".into());
        return Err(ChatError::PersistenceFailed(
            "cannot restore an injected append-only writer".into(),
        ));
    };
    let transcript = match persist::read_history_transcript(&session_path, true) {
        Ok(loaded) => loaded,
        Err(error) => {
            *failed = Some("rewind rollback restore failed".into());
            return Err(error);
        }
    };
    let loaded = match HistoryItems::adopt_with_identities(
        transcript.items,
        transcript.tool_batches,
        transcript.tool_result_bindings,
        items.budget(),
    ) {
        Ok(loaded) => loaded,
        Err(error) => {
            *failed = Some("rewind rollback restore failed".into());
            return Err(error);
        }
    };
    if let Err(error) = persistence
        .reopen_file_writer_with_tail(transcript.malformed_tail)
        .await
    {
        *failed = Some("rewind rollback restore failed".into());
        return Err(error);
    }
    let ChatPersistence::File {
        format,
        version_floor,
        watermark,
        prepend_record_separator,
        skipped_raw_lines,
        ..
    } = persistence
    else {
        unreachable!("the restored writer is file-backed");
    };
    *version_floor = (*version_floor)
        .max(transcript.version)
        .max(persist::ROUTE_FREE_SCHEMA_VERSION);
    *format =
        persist::PersistenceFormat::from_schema_version(transcript.version.max(*version_floor));
    match (watermark.as_mut(), transcript.watermark) {
        (Some(mem), Some(disk)) => {
            mem.next_sequence = mem.next_sequence.max(disk.next_sequence);
            mem.history_epoch = mem.history_epoch.max(disk.history_epoch);
        }
        (None, Some(disk)) => {
            *watermark = Some(disk);
        }
        (Some(_), None) | (None, None) => {}
    }
    *prepend_record_separator =
        transcript.separate_next_record || transcript.malformed_tail.is_some();
    *skipped_raw_lines = transcript.skipped_raw_lines;
    *items = loaded;
    *ledger = ledger_from_disk(&session_path, items);
    if let Ok(Some(meta)) = read_meta(&meta_path_for(&session_path)) {
        let (mut book, invalidate) = crate::usage::reconcile_notice_keys(&meta, items);
        book.repair_bg_memberships(rewind_history, items);
        *notices = book;
        *history_epoch = meta.history_epoch;
        if invalidate {
            ledger.authoritative_total = None;
            ledger.deferred_overflow = None;
            ledger.reported_zero = false;
            ledger.authoritative_notice_seq = 0;
        }
    }
    persistence.sync_watermark_epoch(*history_epoch);
    let jsonl_next = crate::rewind::next_index_from_items(items);
    *next_prompt_index = (*next_prompt_index).max(jsonl_next).max(1);
    *failed = None;
    Ok(())
}

fn ledger_from_disk(path: &std::path::Path, items: &[ConversationItem]) -> TokenLedger {
    match read_meta(&meta_path_for(path)) {
        Ok(Some(meta)) if meta.schema_version == persist::META_SCHEMA_VERSION => {
            let mut restored = meta.usage;
            restored.clear_incomplete_if_no_input_history();
            let boundary = crate::model_context::ModelContextBoundary::load(path);
            let indexes = boundary.applicable_indexes(items, meta.history_epoch);
            restored.restore_against_items_excluding(items, &indexes);
            restored
        }
        _ => TokenLedger::reseeded_for_items(items),
    }
}

async fn abort_rewind(
    rewind_pause: &mut Option<RewindPause>,
    txn_id: String,
    persistence: &mut ChatPersistence,
    failed: &mut Option<String>,
) -> ChatResult<bool> {
    let Some(pause) = rewind_pause.take() else {
        return Ok(false);
    };
    if pause.txn_id != txn_id && !txn_id.is_empty() {
        *rewind_pause = Some(pause);
        return Err(ChatError::PersistenceFailed(
            "rewind transaction id mismatch".into(),
        ));
    }
    // Once a journal exists, only the transaction may remove its staging
    // files. Rollback (including crash recovery) uses their presence to
    // distinguish an unpublished artifact from a completed rename.
    if let Some(path) = persistence.session_path() {
        if crate::rewind_txn::rewind_txn_path(path).try_exists()? {
            // The abort is complete, but a subsequent live rollback must
            // not adopt another session as the original writer's history.
            if let ChatPersistence::File { path, writer, .. } = persistence {
                if let Err(error) = writer.verify_history_path(path) {
                    *failed = Some(error.to_string());
                    *persistence = ChatPersistence::Poisoned { path: path.clone() };
                }
            }
            return Ok(pause.waits_changed);
        }
    }
    let _ = tokio::fs::remove_file(&pause.conversation_tmp).await;
    let _ = tokio::fs::remove_file(&pause.meta_tmp).await;
    let _ = tokio::fs::remove_file(&pause.history_tmp).await;
    Ok(pause.waits_changed)
}

fn sidecar_suffix(path: &std::path::Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn cache_lineage_mutation_allowed(
    persistence: &ChatPersistence,
    failed: &Option<String>,
    rewind_pause: &Option<RewindPause>,
    pending_native: bool,
) -> ChatResult<()> {
    snapshot(failed, || ())?;
    rewind_blocked(rewind_pause)?;
    if pending_native {
        return Err(ChatError::ConcurrentMutation);
    }
    if let Some(path) = persistence.session_path() {
        crate::session_transactions::check_session_admission(path)?;
    }
    Ok(())
}

fn persist_meta(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &TokenLedger,
    next_prompt_index: u64,
    meta_state: &mut MetaWriteState,
    history_epoch: u64,
    notices: &NoticeBook,
) -> std::io::Result<()> {
    meta_state.write(
        persistence,
        items.len() as u64,
        ledger,
        next_prompt_index,
        history_epoch,
        notices,
        None,
    )
}

impl MetaWriteState {
    fn clear_tool_waits(&mut self) {
        self.tool_waits.clear();
        self.streamed_approvals.clear();
    }

    fn with_writer_state(&self, mut meta: SessionMeta) -> SessionMeta {
        meta.tool_waits.clone_from(&self.tool_waits);
        meta.with_cache_lineage(self.cache_lineage.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        persistence: &ChatPersistence,
        item_count: u64,
        ledger: &TokenLedger,
        next_prompt_index: u64,
        history_epoch: u64,
        notices: &NoticeBook,
        new_lineage: Option<CacheLineage>,
    ) -> std::io::Result<()> {
        if let Some(path) = persistence.session_path() {
            let mut meta = self.with_writer_state(
                SessionMeta::new(next_prompt_index, item_count, ledger.clone())
                    .with_book(history_epoch, notices),
            );
            if let Some(lineage) = &new_lineage {
                meta.cache_lineage.clone_from(lineage);
            }
            if let Err(error) = write_meta_atomic(&meta_path_for(path), &meta) {
                tracing::error!(
                    error = %error,
                    already_dirty = self.dirty,
                    "failed to persist session meta sidecar"
                );
                self.dirty = true;
                return Err(error);
            }
            self.dirty = false;
        }
        if let Some(lineage) = new_lineage {
            self.cache_lineage = lineage;
        }
        Ok(())
    }
}

fn max_notice_seq(items: &[ConversationItem]) -> u64 {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::BackgroundTaskNotice(notice) => Some(notice.notice_seq),
            ConversationItem::AgentMessage(msg) => Some(msg.notice_seq),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn uncovered_notice_tokens(items: &[ConversationItem], covered_seq: u64) -> u64 {
    let mut total = 0u64;
    for item in items {
        let notice_seq = match item {
            ConversationItem::BackgroundTaskNotice(notice) => notice.notice_seq,
            ConversationItem::AgentMessage(msg) => msg.notice_seq,
            _ => continue,
        };
        if notice_seq > covered_seq {
            total = total.saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
        }
    }
    total
}

fn valid_native_sample_display(
    item: &ConversationItem,
    path: &std::path::Path,
    epoch: u64,
    sampled_items: &[ConversationItem],
    boundary: &crate::model_context::ModelContextBoundary,
) -> bool {
    let ConversationItem::Assistant(assistant) = item else {
        return true;
    };
    let Some(display) = &assistant.display else {
        return true;
    };
    if display.id.is_empty()
        || display.source.history_epoch != epoch
        || path.file_stem().and_then(|stem| stem.to_str())
            != Some(display.source.owner.session_id.as_str())
    {
        return false;
    }
    let execution_index = sampled_items.iter().rev().find_map(|item| match item {
        ConversationItem::User(user) if !user.interjection => user.prompt_index,
        _ => None,
    });
    let Some(execution_index) = execution_index else {
        // Compaction/legacy histories can have no indexed execution User.
        // Preserve their existing scope + full anchor transaction checks; this
        // compatibility branch does not provide an independent turn proof.
        return true;
    };
    display
        .source
        .owner
        .turn_id
        .as_deref()
        .and_then(|turn| boundary.associated_prompt_index(turn))
        == Some(execution_index)
}

pub(crate) fn valid_native_display(
    item: &ConversationItem,
    path: &std::path::Path,
    epoch: u64,
    items: &[ConversationItem],
) -> bool {
    let ConversationItem::Assistant(a) = item else {
        return true;
    };
    let Some(d) = &a.display else {
        return true;
    };
    if d.id.is_empty()
        || d.source.history_epoch != epoch
        || path.file_stem().and_then(|s| s.to_str()) != Some(d.source.owner.session_id.as_str())
    {
        return false;
    }
    let turn = items
        .iter()
        .rev()
        .find_map(|item| {
            if let ConversationItem::User(u) = item {
                Some(u.client_message.as_ref().map(|m| m.message_id.as_str()))
            } else {
                None
            }
        })
        .flatten();
    // An empty source turn is the event channel's idle/global identity. It
    // must not be attributed to the last persisted client prompt on resume.
    match d
        .source
        .owner
        .turn_id
        .as_deref()
        .filter(|turn| !turn.is_empty())
    {
        Some(source_turn) => turn.is_none_or(|turn| source_turn == turn),
        None => true,
    }
}

fn anchor_matches(items: &HistoryItems, anchor: &RequestAnchor, history_epoch: u64) -> bool {
    if anchor.history_epoch != history_epoch {
        return false;
    }
    let Ok(count) = usize::try_from(anchor.item_count) else {
        return false;
    };
    if count > items.len() {
        return false;
    }
    items[count..].iter().enumerate().all(|(offset, item)| {
        items.proves(history_epoch, count + offset, item)
            || matches!(
                item,
                ConversationItem::BackgroundTaskNotice(_)
                    | ConversationItem::AgentMessage(_)
                    | ConversationItem::Route(_)
                    | ConversationItem::SessionMeta(_)
            )
    })
}

fn live_matches_snapshot(snapshot: &[ConversationItem], live: &[ConversationItem]) -> bool {
    if live.len() < snapshot.len() {
        return false;
    }
    if live[..snapshot.len()] != snapshot[..] {
        return false;
    }
    live[snapshot.len()..].iter().all(|item| {
        matches!(
            item,
            ConversationItem::BackgroundTaskNotice(_)
                | ConversationItem::AgentMessage(_)
                | ConversationItem::Route(_)
                | ConversationItem::SessionMeta(_)
        )
    })
}

fn merge_compact_candidate(
    snapshot: &[ConversationItem],
    mut candidate: Vec<ConversationItem>,
    live: &[ConversationItem],
    excluded_indexes: &std::collections::BTreeSet<u64>,
) -> Vec<ConversationItem> {
    let suffix = &live[snapshot.len()..];
    let mut metas: Vec<ConversationItem> = snapshot
        .iter()
        .filter(|item| matches!(item, ConversationItem::SessionMeta(_)))
        .cloned()
        .collect();
    metas.extend(
        suffix
            .iter()
            .filter(|item| matches!(item, ConversationItem::SessionMeta(_)))
            .cloned(),
    );
    candidate.retain(|item| !matches!(item, ConversationItem::SessionMeta(_)));
    if !metas.is_empty() {
        let insert_at = candidate
            .iter()
            .position(ConversationItem::is_environment_context)
            .map(|index| index + 1)
            .unwrap_or_else(|| match candidate.first() {
                Some(ConversationItem::System(_)) => 1,
                _ => 0,
            });
        candidate.splice(insert_at..insert_at, metas);
    }
    let mut seen_seq = std::collections::BTreeSet::new();
    for item in &candidate {
        match item {
            ConversationItem::BackgroundTaskNotice(notice) => {
                seen_seq.insert(notice.notice_seq);
            }
            ConversationItem::AgentMessage(msg) => {
                seen_seq.insert(msg.notice_seq);
            }
            _ => {}
        }
    }
    let mut new_notices = Vec::new();
    for item in suffix {
        match item {
            ConversationItem::BackgroundTaskNotice(notice)
                if seen_seq.insert(notice.notice_seq) =>
            {
                new_notices.push(item.clone());
            }
            ConversationItem::AgentMessage(msg) if seen_seq.insert(msg.notice_seq) => {
                new_notices.push(item.clone());
            }
            _ => {}
        }
    }
    if !new_notices.is_empty() {
        let after_last_visible = candidate
            .iter()
            .rposition(|item| {
                matches!(
                    item,
                    ConversationItem::User(user)
                        if !user
                            .prompt_index
                            .is_some_and(|index| excluded_indexes.contains(&index))
                )
            })
            .map_or(0, |index| index + 1);
        let trailing_excluded_start = candidate[after_last_visible..]
            .iter()
            .position(|item| {
                matches!(
                    item,
                    ConversationItem::User(user)
                        if user
                            .prompt_index
                            .is_some_and(|index| excluded_indexes.contains(&index))
                )
            })
            .map(|rel| after_last_visible + rel);
        if let Some(pos) = trailing_excluded_start {
            candidate.splice(pos..pos, new_notices);
        } else {
            candidate.extend(new_notices);
        }
    }
    let route = suffix
        .iter()
        .rev()
        .find_map(|item| match item {
            ConversationItem::Route(_) => Some(item.clone()),
            _ => None,
        })
        .or_else(|| {
            snapshot.iter().rev().find_map(|item| match item {
                ConversationItem::Route(_) => Some(item.clone()),
                _ => None,
            })
        });
    candidate.retain(|item| !matches!(item, ConversationItem::Route(_)));
    if let Some(route) = route {
        candidate.push(route);
    }
    candidate
}

async fn snapshot_for_compact(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notice_seq: u64,
    compact_revision: &mut u64,
) -> ChatResult<CompactSnapshot> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    if items.has_missing_tool_repairs(false) {
        let mut next = items.try_clone()?;
        if next.repair_mid_conversation(0)? > 0 {
            let rewrite = persistence.rewrite(&next).await;
            if recover_committed_rewrite(persistence, rewrite, failed).await? {
                *items = next;
            }
            if let Some(message) = failed.as_ref() {
                return Err(ChatError::PersistenceFailed(message.clone()));
            }
        }
    }
    let snapshot_items = items.snapshot()?;
    *compact_revision = compact_revision.saturating_add(1);
    Ok(CompactSnapshot {
        revision: *compact_revision,
        history_epoch,
        items: snapshot_items,
        is_v4: persistence.is_v4() || items.has_v4_metadata(),
        notice_seq,
    })
}

// Observations can cover any subset of a batch. Older compacted receipts
// with only the digest need the complete ordered group once to recover it.
fn verify_notice_observations(
    notices: &NoticeBook,
    batch: &tools::ObservationBatch,
) -> ChatResult<std::collections::BTreeMap<String, Vec<String>>> {
    let mut recovered = std::collections::BTreeMap::new();
    for ((id, seq), tasks) in crate::usage::notice_groups(batch) {
        let Ok(Some((stored, digest))) = background_task_receipt(notices, id) else {
            return Err(ChatError::PreconditionRejected);
        };
        if stored != seq {
            return Err(ChatError::PreconditionRejected);
        }
        if let Some(members) = notices.background_task_ids.get(id) {
            if tasks.iter().any(|task| !members.contains(task)) {
                return Err(ChatError::PreconditionRejected);
            }
        } else if digest == crate::usage::bg_members_key(id, tasks.iter().copied()) {
            recovered.insert(id.to_owned(), tasks.into_iter().cloned().collect());
        } else {
            return Err(ChatError::PreconditionRejected);
        }
    }
    Ok(recovered)
}

#[allow(clippy::too_many_arguments)]
async fn record_observation(
    path: Option<std::path::PathBuf>,
    notices: &mut NoticeBook,
    history: (&HistoryItems, &HistoryItems),
    meta_state: &mut MetaWriteState,
    meta: SessionMeta,
    history_epoch: u64,
    mut batch: tools::ObservationBatch,
    lookup_only: bool,
    reply: &mut tokio::sync::oneshot::Sender<ChatResult<tools::SubmissionAnchor>>,
    #[cfg(any(test, feature = "test-support"))] gate: Option<tokio::sync::oneshot::Receiver<bool>>,
) -> ChatResult<tools::SubmissionAnchor> {
    let id = &batch.anchor.request_id;
    let recovered = verify_notice_observations(notices, &batch)?;
    if let Some(old) = notices
        .observations
        .as_ref()
        .and_then(|book| book.submissions.get(id))
    {
        batch.anchor.submit_seq = old.anchor.submit_seq;
        if old != &batch || old.anchor.submit_seq == 0 {
            return Err(ChatError::PreconditionRejected);
        }
        return Ok(old.anchor.clone());
    }
    let mut seen = std::collections::HashSet::new();
    if lookup_only
        || batch.anchor.branch_id
            != notices
                .observations
                .as_ref()
                .map_or(0, |book| book.branch_id)
        || id.is_empty()
        || batch.anchor.turn_id.is_empty()
        || batch.anchor.session_id.is_empty()
        || batch.deliveries.is_empty()
        || batch.deliveries.iter().any(|p| {
            p.task_id.is_empty()
                || p.branch > batch.anchor.branch_id
                || notices
                    .observations
                    .as_ref()
                    .is_some_and(|b| b.discarded_tasks.contains(&p.task_id))
                || !seen.insert(&p.task_id)
                || p.owner_session_id
                    .as_ref()
                    .is_some_and(|owner| owner != &batch.anchor.session_id)
                || match &p.kind {
                    tools::DeliveryProofKind::Notice { .. } => false,
                    tools::DeliveryProofKind::Builtin {
                        batch_id,
                        result_id,
                        ..
                    } => batch_id.is_empty() || result_id.is_empty(),
                    tools::DeliveryProofKind::ToolResultCallId(id) => !history
                        .0
                        .iter()
                        .chain(history.1.iter())
                        .any(|item| legacy_delivery(item, id, &p.task_id)),
                    _ => true,
                }
        })
    {
        return Err(ChatError::PreconditionRejected);
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(gate) = gate {
        let proceed = tokio::select! {
            result=gate=>result.unwrap_or(false),
            _=reply.closed()=>false,
        };
        if !proceed {
            return Err(ChatError::PersistenceFailed(
                "injected observation failure".into(),
            ));
        }
    }

    let mut candidate = notices.clone();
    candidate.background_task_ids.extend(recovered);
    let book = candidate.observations.get_or_insert_default();
    book.high_water = book
        .high_water
        .checked_add(1)
        .ok_or(ChatError::PreconditionRejected)?;
    batch.anchor.submit_seq = book.high_water;
    let anchor = batch.anchor.clone();
    book.submissions.insert(id.clone(), batch);
    if let Some(path) = path {
        let base = meta_state.with_writer_state(meta);
        let meta = base.clone().with_book(history_epoch, &candidate);
        // A late blocking worker may finish staging but cannot publish over
        // another turn. The actor alone owns the commit and its sequence.
        let dest = path.clone();
        let prepare = tokio::task::spawn_blocking(move || {
            crate::usage::StagedObservation::prepare(&dest, &meta)
        });
        let staged = tokio::select! {
            biased;
            _=reply.closed()=>return Err(ChatError::ActorClosed),
            result=prepare=>result.map_err(|e|ChatError::PersistenceFailed(e.to_string()))??,
        };
        if let Err(error) = staged.publish(&path) {
            // Readback can identify a completed rename, but cannot confirm
            // that the directory entry survived a crash.
            if !matches!(read_meta(&path), Ok(Some(saved)) if saved.observations == candidate.observations)
            {
                return Err(error.into());
            }
            if let Err(sync_error) = crate::persist::sync_parent_dir(&path) {
                // Avoid exposing the unacknowledged batch on a normal reopen.
                // The actor keeps the previous book even if rollback also fails.
                if let Err(rollback_error) =
                    write_meta_atomic(&path, &base.with_book(history_epoch, notices))
                {
                    meta_state.dirty = true;
                    tracing::warn!(%rollback_error, "failed to restore previous observation metadata");
                }
                return Err(sync_error.into());
            }
        }
        meta_state.dirty = false;
    }
    *notices = candidate;
    Ok(anchor)
}

fn background_task_receipt<'a>(
    notices: &'a NoticeBook,
    delivery_id: &str,
) -> ChatResult<Option<(u64, &'a str)>> {
    let seq = notices
        .receipts
        .get(&bg_task_notice_key(delivery_id))
        .copied();
    let mut proofs = notices.bg_memberships(delivery_id);
    match (seq, proofs.next()) {
        // A compacted legacy key alone cannot confirm any tasks. Leave the
        // batch pending until append writes the actual entries with a new seq.
        (None | Some(1..), None) => Ok(None),
        (Some(seq), Some((key, proof_seq)))
            if seq != 0 && seq == proof_seq && proofs.next().is_none() =>
        {
            Ok(Some((seq, key)))
        }
        _ => Err(ChatError::PersistenceFailed(
            "background notice membership mismatch".into(),
        )),
    }
}

fn lookup_background_task_notice(
    notices: &mut NoticeBook,
    delivery_id: &str,
    task_ids: &[String],
) -> ChatResult<Option<u64>> {
    let Some((seq, members)) = background_task_receipt(notices, delivery_id)? else {
        return Ok(None);
    };
    if members != crate::usage::bg_members_key(delivery_id, task_ids) {
        return Err(ChatError::PersistenceFailed(
            "background notice membership mismatch".into(),
        ));
    }
    // An exact retry also proves the original group for a subsequent
    // partial observation. Cache it without writing or advancing a sequence.
    if !notices.background_task_ids.contains_key(delivery_id) {
        notices
            .background_task_ids
            .insert(delivery_id.to_owned(), task_ids.to_vec());
    }
    Ok(Some(seq))
}

#[allow(clippy::too_many_arguments)]
async fn append_background_task_notice(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    notices: &mut NoticeBook,
    next_prompt_index: u64,
    history_epoch: u64,
    draft: BackgroundTaskNoticeDraft,
) -> ChatResult<BackgroundTaskNoticeReceipt> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let key = bg_task_notice_key(&draft.delivery_id);
    let task_ids: Vec<_> = draft
        .entries
        .iter()
        .map(|entry| entry.task_id.clone())
        .collect();
    let delivery_id = draft.delivery_id.clone();
    if let Some(notice_seq) = lookup_background_task_notice(notices, &delivery_id, &task_ids)? {
        return Ok(BackgroundTaskNoticeReceipt {
            delivery_id,
            task_ids,
            notice_seq,
        });
    }
    let notice_seq = notices
        .high_water
        .max(notices.receipts.get(&key).copied().unwrap_or_default())
        .checked_add(1)
        .ok_or(ChatError::PreconditionRejected)?;
    let item = ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem {
        notice_seq,
        delivery_id: draft.delivery_id,
        entries: draft.entries,
        remaining_pending: draft.remaining_pending,
        summary: draft.summary,
    });
    push(
        persistence,
        items,
        ledger,
        failed,
        rewind_pause,
        history_epoch,
        item,
    )
    .await?;
    notices.high_water = notice_seq;
    notices.receipts.insert(key, notice_seq);
    notices.receipts.insert(
        crate::usage::bg_members_key(&delivery_id, &task_ids),
        notice_seq,
    );
    notices
        .background_task_ids
        .insert(delivery_id.clone(), task_ids.clone());
    persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_state,
        history_epoch,
        notices,
    )?;
    Ok(BackgroundTaskNoticeReceipt {
        delivery_id,
        task_ids,
        notice_seq,
    })
}

type ResultClaims = std::collections::HashMap<String, protocol::ContentReservation>;

fn reserve_result(
    items: &HistoryItems,
    row: &AgentMessageItem,
    receipt: &protocol::ResultReceipt,
) -> ChatResult<Option<protocol::ContentReservation>> {
    let Some(budget) = items.budget() else {
        return Ok(None);
    };
    let encoded = serde_json::to_vec(&(receipt, row))
        .map_err(|_| ChatError::PreconditionRejected)?
        .len();
    let bytes = encoded
        .max(protocol::agent_message_fragment(row).len())
        .max(
            protocol::item_heap_bytes(&ConversationItem::AgentMessage(row.clone()), true)
                + std::mem::size_of::<AgentMessageItem>()
                + std::mem::size_of::<protocol::ResultReceipt>(),
        );
    budget
        .try_reserve(1, bytes)
        .map(Some)
        .map_err(|_| ChatError::ContentBudgetExceeded)
}

fn fund_results(
    items: &HistoryItems,
    notices: &NoticeBook,
    claims: &mut ResultClaims,
) -> ChatResult<()> {
    if items.budget().is_none() {
        return Ok(());
    }
    for (id, row) in &notices.pending_results {
        if !claims.contains_key(id) {
            let receipt = notices
                .result_receipts
                .get(id)
                .ok_or(ChatError::PreconditionRejected)?;
            if let Some(claim) = reserve_result(items, row, receipt)? {
                claims.insert(id.clone(), claim);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn append_agent_message(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    notices: &mut NoticeBook,
    next_prompt_index: u64,
    history_epoch: u64,
    claims: &mut ResultClaims,
    payload: protocol::AgentMessagePayload,
) -> ChatResult<AgentMessageReceipt> {
    let protocol::AgentMessagePayload {
        mut draft,
        content,
        workspace,
    } = payload;
    let report = draft.background_tasks.take();
    let draft = draft.with_background_tasks(report);
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let key = agent_message_dedup_key(
        draft.kind,
        &draft.message_id,
        &draft.sender_session_id,
        draft.turn_id.as_deref(),
    );
    if notices.inherited_seq(&draft.message_id).is_some() {
        return Err(ChatError::PreconditionRejected);
    }
    let prior = notices.receipts.get(&key).copied();
    let notice_seq = prior.unwrap_or_else(|| notices.high_water.saturating_add(1));
    let row = draft.into_item(notice_seq);
    let mut protected = None;
    if row.background_tasks.is_some() {
        let receipt = row
            .result_receipt()
            .ok_or(ChatError::PreconditionRejected)?;
        if let Some(saved) = notices.result_receipts.get(&row.message_id) {
            if saved != &receipt || prior != Some(notice_seq) {
                return Err(ChatError::PreconditionRejected);
            }
            return Ok(AgentMessageReceipt { notice_seq });
        }
        if prior.is_some()
            && !items
                .iter()
                .any(|i| matches!(i,ConversationItem::AgentMessage(m) if m==&row))
        {
            return Err(ChatError::PreconditionRejected);
        }
        fund_results(items, notices, claims)?;
        let claim = reserve_result(items, &row, &receipt)?;
        let mut next = notices.clone();
        next.high_water = next.high_water.max(notice_seq);
        next.receipts.insert(key.clone(), notice_seq);
        next.pending_results
            .insert(row.message_id.clone(), row.clone());
        next.result_receipts.insert(row.message_id.clone(), receipt);
        // Size the exact sidecar we will publish, including pending waits
        // and the token estimate after a newly appended message.
        let mut next_ledger = ledger.clone();
        if prior.is_none() {
            let tokens = protocol::agent_message_fragment(&row).len().div_ceil(4) as u64;
            next_ledger.estimated_since_model =
                next_ledger.estimated_since_model.saturating_add(tokens);
        }
        let meta = meta_state.with_writer_state(
            SessionMeta::new(
                next_prompt_index,
                (items.len() + usize::from(prior.is_none())) as u64,
                next_ledger,
            )
            .with_book(history_epoch, &next),
        );
        crate::usage::encoded_meta(&meta).map_err(|_| ChatError::ContentBudgetExceeded)?;
        protected = Some((next, row.message_id.clone(), claim));
    } else if prior.is_some() {
        return Ok(AgentMessageReceipt { notice_seq });
    }
    let item = ConversationItem::AgentMessage(row);
    if prior.is_none() {
        if let Some(content) = content {
            let workspace = workspace.as_ref().ok_or(ChatError::ContentBudgetExceeded)?;
            let prepared = items.prepare_owned_item(item, content, workspace)?;
            append_prepared_item(
                persistence,
                items,
                ledger,
                failed,
                history_epoch,
                prepared,
                Some(workspace),
            )
            .await?;
        } else {
            push(
                persistence,
                items,
                ledger,
                failed,
                rewind_pause,
                history_epoch,
                item,
            )
            .await?;
        }
    }
    notices.high_water = notices.high_water.max(notice_seq);
    notices.receipts.insert(key, notice_seq);
    if let Some((next, id, claim)) = protected {
        persistence.flush_sync().await?;
        persist_meta(
            persistence,
            items,
            ledger,
            next_prompt_index,
            meta_state,
            history_epoch,
            &next,
        )?;
        if let Some(claim) = claim {
            claims.insert(id, claim);
        }
        *notices = next;
        return Ok(AgentMessageReceipt { notice_seq });
    }
    persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_state,
        history_epoch,
        notices,
    )?;
    Ok(AgentMessageReceipt { notice_seq })
}

fn commit_persistence_error(error: ChatError) -> ChatError {
    match error {
        ChatError::PersistenceFailed(message) => ChatError::PersistenceFailed(message),
        other => ChatError::PersistenceFailed(other.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_sample(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    next_prompt_index: u64,
    history_epoch: u64,
    notices: &NoticeBook,
    boundary: &crate::model_context::ModelContextBoundary,
    anchor: RequestAnchor,
    response_items: Vec<ConversationItem>,
    usage: TokenUsage,
    extension_context: &str,
    tool_batch_request: Option<crate::SampleToolBatch>,
    deferred_overflow: Option<crate::usage::DeferredOverflow>,
) -> ChatResult<crate::CommittedSample> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    if !anchor_matches(items, &anchor, history_epoch) {
        return Err(ChatError::ConcurrentMutation);
    }
    if let Some(path) = persistence.session_path() {
        // The anchor was checked above. Appended receipted native occurrences
        // cannot replace the execution User that this actual sample observed.
        let sampled_items =
            &items[..usize::try_from(anchor.item_count).expect("checked sample anchor")];
        if response_items.iter().any(|item| {
            !valid_native_sample_display(item, path, history_epoch, sampled_items, boundary)
        }) {
            return Err(ChatError::ConcurrentMutation);
        }
    }
    let turn_start = items
        .iter()
        .rposition(|item| matches!(item, ConversationItem::User(_)))
        .map_or(0, |i| i + 1);
    let next_ordinal = items[turn_start..]
        .iter()
        .chain(response_items.iter())
        .filter(|item| matches!(item, ConversationItem::Assistant(_)))
        .count() as u64;

    let request = match tool_batch_request {
        Some(crate::SampleToolBatch::Required(request)) => Some(request),
        Some(crate::SampleToolBatch::ExistingV4(request)) if persistence.is_v4() => Some(request),
        _ => None,
    };
    let has_response_items = !response_items.is_empty();
    let (planned_batch, mut candidate_watermark) = match request {
        Some(request) if has_response_items => {
            let existing_batches = items.tool_batches_vec();
            let existing_bindings = items.tool_result_bindings_vec();
            let (maybe_batch, wm) = crate::identity_batch::plan_tool_batch(
                items,
                &existing_batches,
                &existing_bindings,
                &response_items,
                &request,
                history_epoch,
                persistence.watermark(),
                persistence.session_path(),
                items.budget(),
            )?;
            if maybe_batch.is_some() {
                (maybe_batch, Some(wm))
            } else {
                (None, None)
            }
        }
        _ => (None, None),
    };
    let committed_batch = planned_batch.as_ref().map(|(record, _)| record.clone());

    let previous_items = items.try_clone()?;
    let previous_ledger = ledger.clone();
    let mut filtered_copy = None;
    // This migration allocates no externally visible identities until
    // the sample commits. Keep the old format floor for a metadata rollback.
    let mut migration_watermark = None;
    if has_response_items {
        let upgrade = v4_file_needs_upgrade(persistence)
            && (candidate_watermark.is_some() || response_items.iter().any(persist::requires_v4));
        let batch =
            HistoryItems::adopt_stamped_with_batch(response_items, planned_batch, items.budget())?;
        let batch_batches = batch.tool_batches_vec();
        let batch_bindings = batch.tool_result_bindings_vec();
        if let Err(error) =
            persist::validate_jsonl_items_v4(&batch, &batch_batches, &batch_bindings)
        {
            return Err(commit_persistence_error(error));
        }
        let mut next = items.try_clone()?;
        if upgrade {
            // The new sample already reserved its IDs. Allocate the prefix
            // after that range without changing the sample's published slots.
            migration_watermark = prepare_legacy_upgrade(
                persistence,
                &mut next,
                history_epoch,
                candidate_watermark.take(),
            )?;
        }
        next.try_extend(&batch)?;
        filtered_copy = Some(next.prepare_readonly_clone()?);
        let rewrite = match candidate_watermark
            .as_ref()
            .or(migration_watermark.as_ref())
        {
            Some(wm) => {
                persistence
                    .rewrite_guarded_v4(
                        &next,
                        Some(persist::JSONL_SCHEMA_VERSION),
                        Some(wm),
                        None,
                        None,
                        None,
                    )
                    .await
            }
            None => persistence.rewrite(&next).await,
        };
        match recover_committed_rewrite(persistence, rewrite, failed).await {
            Ok(true) => {
                if let Some(wm) = candidate_watermark {
                    persistence.advance_watermark(wm);
                }
                for item in &batch {
                    if !is_provider_output_item(item) {
                        ledger.estimated_since_model = ledger
                            .estimated_since_model
                            .saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
                    }
                }
                *items = next;
            }
            Ok(false) => {
                if let Some(wm) = candidate_watermark {
                    persistence.advance_watermark(wm);
                }
            }
            Err(error) => {
                // The rewrite did not commit. Drop poison from this attempt so a
                // receipted notice stays readable and the same anchor can retry.
                *items = previous_items;
                *ledger = previous_ledger;
                *failed = None;
                return Err(commit_persistence_error(error));
            }
        }
    }
    {
        let delta = uncovered_notice_tokens(items, anchor.notice_seq);
        let indexes = boundary.applicable_indexes(items, history_epoch);
        let permit = match filtered_copy {
            Some(permit) => permit,
            None => items.prepare_readonly_clone()?,
        };
        let projection = RequestProjection::new(items, persistence.is_v4(), &indexes, u64::MAX);
        let filtered = items.projected_prepaid(&indexes, permit, &projection)?;
        let estimate =
            crate::estimate_items_tokens_with_extension_context(&filtered, extension_context);
        let item_count = items.len() as u64;
        if has_response_items {
            ledger.record_usage(&usage, estimate, item_count);
            ledger.deferred_overflow = deferred_overflow;
        } else {
            ledger.update_context_baseline(&usage, estimate, item_count);
        }
        ledger.authoritative_notice_seq = anchor.notice_seq;
        ledger.estimated_since_model = delta;
        // Bind only to this sample, before writing its first metadata snapshot.
        // A cancelled prompt or discarded stream removes its token via the guard.
        for (&token, call) in &meta_state.streamed_approvals {
            let Some(id) = call.final_id() else { continue };
            if let Some(wait) =
                crate::tool_wait::PendingToolWait::capture_streamed(items, previous_items.len(), id)
            {
                meta_state.tool_waits.insert(token, wait);
            }
        }
        if let Err(error) = persist_meta(
            persistence,
            items,
            ledger,
            next_prompt_index,
            meta_state,
            history_epoch,
            notices,
        ) {
            // These bindings belong to the uncommitted candidate. Preserve
            // the original stream tokens so a retry can compute new bindings.
            for token in meta_state.streamed_approvals.keys() {
                meta_state.tool_waits.remove(token);
            }
            if failed.is_none() {
                let rollback = persistence.rewrite(&previous_items).await;
                match recover_committed_rewrite(persistence, rollback, failed).await {
                    Ok(true) => {
                        *items = previous_items;
                        *ledger = previous_ledger;
                    }
                    Ok(false) => {
                        *ledger = previous_ledger;
                    }
                    Err(_) => {
                        *ledger = previous_ledger;
                        if failed.is_none() {
                            *failed = Some(error.to_string());
                        }
                    }
                }
            } else {
                *ledger = previous_ledger;
            }
            return Err(ChatError::PersistenceFailed(error.to_string()));
        }
    }
    if let Some(wm) = migration_watermark {
        persistence.advance_watermark(wm);
    }
    meta_state.streamed_approvals.clear();
    if let Some(message) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(message.clone()));
    }
    Ok(crate::CommittedSample {
        next_assistant_ordinal: next_ordinal,
        tool_batch: committed_batch,
    })
}

pub(crate) fn attach_compact_identities(
    snapshot_items: &HistoryItems,
    next: &mut HistoryItems,
) -> ChatResult<()> {
    if !snapshot_items.has_v4_metadata() {
        return Ok(());
    }
    let src_tail_start = crate::compact::last_user_index(snapshot_items).map_or(0, |i| i + 1);
    let dst_tail_start = crate::compact::last_user_index(next).map_or(0, |i| i + 1);
    let mut matched_src: Vec<Option<usize>> = vec![None; next.len()];
    let mut src_cursor = snapshot_items.len();
    for dst_idx in (dst_tail_start..next.len()).rev() {
        if !matches!(
            next[dst_idx],
            ConversationItem::Assistant(_) | ConversationItem::ToolResult(_)
        ) {
            continue;
        }
        if let Some(src_idx) = (src_tail_start..src_cursor)
            .rev()
            .find(|&i| crate::compact::same_retained_item(snapshot_items, i, next, dst_idx))
        {
            matched_src[dst_idx] = Some(src_idx);
            src_cursor = src_idx;
        }
    }

    let mut surviving_batches = std::collections::HashMap::new();
    for (dst_idx, maybe_src) in matched_src.iter().enumerate() {
        let Some(src_idx) = *maybe_src else {
            continue;
        };
        let Some(batch) = snapshot_items.tool_batch(src_idx) else {
            continue;
        };
        let Ok(src_window) = crate::identity_batch::batch_assistant_indices(
            snapshot_items,
            |p| p < src_idx && snapshot_items.tool_batch(p).is_some(),
            src_idx,
            batch.assistant_count,
        ) else {
            continue;
        };
        // Preserve all call-bearing rows. If compaction only removed leading
        // commentary, rebase the surviving window and every bound slot together.
        let intact = |skip: usize| {
            crate::identity_batch::batch_assistant_indices(
                next,
                |p| p < dst_idx && next.tool_batch(p).is_some(),
                dst_idx,
                batch.assistant_count - skip,
            )
            .is_ok_and(|window| {
                window
                    .into_iter()
                    .zip(&src_window[skip..])
                    .all(|(d, &s)| matched_src[d] == Some(s))
            })
        };
        let mut retained = batch.clone();
        let mut shift = 0;
        if !intact(0) {
            let Some(first) = batch.entries.first() else {
                continue;
            };
            shift = first.assistant_offset;
            if shift == 0 || shift >= batch.assistant_count || !intact(shift) {
                continue;
            }
            retained.assistant_count -= shift;
            for entry in &mut retained.entries {
                entry.assistant_offset -= shift;
            }
        }
        next.set_identities_at(dst_idx, Some(retained), None)?;
        surviving_batches.insert(batch.batch_id.as_str(), (dst_idx, shift));
    }

    for (dst_idx, maybe_src) in matched_src.iter().enumerate() {
        let Some(src_idx) = *maybe_src else {
            continue;
        };
        let Some(binding) = snapshot_items.tool_result_binding(src_idx) else {
            continue;
        };
        let Some(&(batch_dst_idx, shift)) = surviving_batches.get(binding.batch_id.as_str()) else {
            continue;
        };
        if batch_dst_idx < dst_idx
            && !next[batch_dst_idx + 1..dst_idx].iter().any(|item| {
                matches!(
                    item,
                    ConversationItem::User(_) | ConversationItem::Assistant(_)
                )
            })
        {
            let mut retained = binding.clone();
            retained.assistant_offset -= shift;
            next.set_identities_at(dst_idx, None, Some(retained))?;
        }
    }

    sanitize_identities(next)
}

#[allow(clippy::too_many_arguments)]
async fn commit_compact(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_state: &mut MetaWriteState,
    rewind_pause: &Option<RewindPause>,
    history_epoch: &mut u64,
    notices: &mut NoticeBook,
    rewind_history: &HistoryItems,
    next_prompt_index: u64,
    extension_context: &str,
    snapshot_value: CompactSnapshot,
    candidate: Vec<ConversationItem>,
    budget: CompactCommitBudget,
    excluded_indexes: &std::collections::BTreeSet<u64>,
) -> ChatResult<CommittedCompaction> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    if snapshot_value.history_epoch != *history_epoch
        || !live_matches_snapshot(&snapshot_value.items, items)
    {
        return Err(ChatError::ConcurrentMutation);
    }
    let merged = merge_compact_candidate(&snapshot_value.items, candidate, items, excluded_indexes);
    if (budget.estimate)(&merged) > budget.context_window {
        return Err(ChatError::SizeExceeded);
    }
    let mut next = HistoryItems::copy_slice(&merged, items.budget())?;
    let snapshot_history = snapshot_value.items.try_to_mutable()?;
    attach_compact_identities(&snapshot_history.0, &mut next)?;
    next.restore_compact_live_rows(&snapshot_history.0);
    let next_epoch = history_epoch.saturating_add(1);
    let wm_next = persistence.watermark().cloned().map(|mut wm| {
        wm.history_epoch = next_epoch;
        wm
    });
    // Both possible return allocations and their claims are admitted before
    // the first rewrite. The confirmed branch only moves its prepared result.
    let committed_receipt = CommittedCompaction {
        applied: true,
        is_v4: persistence.is_v4(),
        excluded_prompt_indexes: Default::default(),
        epoch: next_epoch,
        items: next.snapshot()?,
        retained_summary: retained_compaction_summary(&next),
    };
    let unchanged_receipt = CommittedCompaction {
        applied: false,
        is_v4: persistence.is_v4(),
        excluded_prompt_indexes: Default::default(),
        epoch: *history_epoch,
        items: items.snapshot()?,
        retained_summary: retained_compaction_summary(items),
    };
    let rewrite = persistence
        .rewrite_guarded_v4(&next, None, wm_next.as_ref(), None, None, None)
        .await;
    match recover_committed_rewrite(persistence, rewrite, failed).await {
        Ok(true) => {
            meta_state.clear_tool_waits();
            *items = next;
            notices.retain_recoverable_members(rewind_history, items);
            *history_epoch = next_epoch;
            persistence.sync_watermark_epoch(next_epoch);
            ledger.reseed_after_compaction(
                RequestProjection::estimate(
                    items,
                    persistence.is_v4(),
                    excluded_indexes,
                    extension_context,
                ),
                merged.len() as u64,
            );
            ledger.authoritative_notice_seq = max_notice_seq(&merged);
            let _ = persist_meta(
                persistence,
                items,
                ledger,
                next_prompt_index,
                meta_state,
                *history_epoch,
                notices,
            );
            if let Some(message) = failed.as_ref() {
                return Err(ChatError::PersistenceFailed(message.clone()));
            }
            Ok(committed_receipt)
        }
        Ok(false) => Ok(unchanged_receipt),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::AsyncWrite;

    use crate::handle::ChatStateHandle;
    use crate::ChatError;

    #[tokio::test]
    async fn bg_contract_observation_fix_parent_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let meta = super::meta_path_for(&path);
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
        let batch = tools::ObservationBatch {
            anchor: tools::SubmissionAnchor {
                session_id: "s".into(),
                branch_id: 0,
                turn_id: "turn".into(),
                request_id: "first".into(),
                submit_seq: 0,
            },
            deliveries: vec![tools::DeliveryProof {
                owner_session_id: Some("s".into()),
                task_id: "b-42".into(),
                branch: 0,
                prompt_index: None,
                kind: tools::DeliveryProofKind::Builtin {
                    operation: tools::TaskOperation::GetTaskOutput,
                    bridged: false,
                    batch_id: "batch".into(),
                    assistant_offset: 0,
                    raw_index: 0,
                    tool_call_id: "get".into(),
                    result_id: "row".into(),
                },
            }],
        };
        // Fail both publication and its one allowed sync retry after rename.
        for _ in 0..2 {
            crate::persist::fault::fail_parent_sync_for(meta.clone());
        }
        let result = chat.record_observation(batch.clone()).await;
        assert!(matches!(result, Err(ChatError::Io(_))), "{result:?}");
        assert!(chat.lookup_observation(batch.clone()).await.is_err());
        assert!(super::read_meta(&meta)
            .unwrap()
            .unwrap()
            .observations
            .is_none());
        assert!(!crate::persist::fault::take_fail_parent_sync(&meta));
        crate::persist::fault::fail_parent_sync_for(meta.clone());
        let anchor = chat.record_observation(batch.clone()).await.unwrap();
        assert_eq!(anchor.submit_seq, 1);
        assert_eq!(chat.lookup_observation(batch).await.unwrap(), anchor);
        assert_eq!(
            super::read_meta(&meta)
                .unwrap()
                .unwrap()
                .observations
                .unwrap()
                .high_water,
            1
        );
        chat.shutdown_history().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_intent_sync_failure_keeps_image_admission_closed_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.jsonl", uuid::Uuid::now_v7()));
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let store = chat.image_store().unwrap();
        let intent = path.with_file_name(format!(
            "{}.delete-intent",
            path.file_name().unwrap().to_string_lossy()
        ));
        crate::persist::fault::fail_parent_sync_for(intent.clone());
        assert!(
            matches!(chat.prepare_delete().await, Err(ChatError::Io(ref e)) if e.to_string() == "injected parent directory sync failure")
        );
        assert!(crate::session_transactions::session_deletion_pending(&path));
        let budget = protocol::ContentBudget::new(1, 4096);
        let mut images = crate::StagedImages::new(store).with_cleanup_budget(budget.clone());
        let fitted = protocol::FittedImage {
            bytes: vec![1],
            mime: "image/png",
            width: 1,
            height: 1,
            decoded_width: 1,
            decoded_height: 1,
        };
        assert!(
            images.store(&fitted).is_err(),
            "published delete must exclude new images"
        );
        assert_eq!(budget.snapshot().bytes, 0);
        crate::persist::fault::fail_parent_sync_for(intent);
        assert!(
            matches!(chat.prepare_delete().await, Err(ChatError::Io(ref e)) if e.to_string() == "injected parent directory sync failure")
        );
        assert!(crate::session_transactions::session_deletion_pending(&path));
        assert!(
            images.store(&fitted).is_err(),
            "retry failure must keep image admission closed"
        );
        assert_eq!(budget.snapshot().bytes, 0);
        let mut guard = chat.prepare_delete().await.unwrap();
        chat.shutdown_history().await.unwrap();
        guard.finish().await.unwrap();
        assert!(!path.exists());
    }

    struct FailAfterNWriter {
        remaining_ok: usize,
    }

    impl AsyncWrite for FailAfterNWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.remaining_ok == 0 {
                return Poll::Ready(Err(std::io::Error::other("injected write failure")));
            }
            self.remaining_ok -= 1;
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.remaining_ok == 0 {
                return Poll::Ready(Err(std::io::Error::other("injected flush failure")));
            }
            self.remaining_ok -= 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_or_flush_failure_is_returned_to_caller() {
        let writer = FailAfterNWriter { remaining_ok: 2 };
        let chat = ChatStateHandle::spawn_with_writer(
            PathBuf::from("/tmp/unused.jsonl"),
            writer,
            "sys".into(),
        )
        .await
        .unwrap();
        let err = chat
            .push_user_message("must fail".into())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ChatError::Io(_) | ChatError::PersistenceFailed(_)
        ));
        assert!(chat
            .build_request(
                vec![],
                protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "m",),
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn file_session_sets_image_root_and_injected_writer_leaves_it_unset() {
        let fresh = protocol::ConversationRequest::new(
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "m"),
            vec![],
            vec![],
        );
        assert_eq!(fresh.image_root, None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let built = chat
            .build_request(
                vec![],
                protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "m"),
            )
            .await
            .unwrap()
            .request;
        let file_name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            built.image_root,
            Some(path.with_file_name(format!("{file_name}.images")))
        );

        let injected_path = dir.path().join("injected.jsonl");
        let injected = ChatStateHandle::spawn_with_writer(
            injected_path.clone(),
            tokio::io::sink(),
            "sys".into(),
        )
        .await
        .unwrap();
        assert_eq!(injected.path(), injected_path);
        let built = injected
            .build_request(
                vec![],
                protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "m"),
            )
            .await
            .unwrap()
            .request;
        assert_eq!(built.image_root, None);
    }

    #[tokio::test]
    async fn commit_compact_sets_applied_true_and_errors_on_rewrite_faults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compact-applied.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("u1".into(), 1)
            .await
            .unwrap();
        chat.push_assistant(protocol::AssistantItem {
            content: "a1".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
        chat.push_indexed_user_message("u2".into(), 2)
            .await
            .unwrap();

        let snap = chat.snapshot_for_compact().await.unwrap();
        let candidate = vec![
            protocol::ConversationItem::system("sys"),
            protocol::ConversationItem::indexed_user("u2", 2),
            protocol::ConversationItem::SystemReminder(protocol::SystemReminderItem {
                content: format!("{}summary body", crate::CONTINUATION_PREFIX),
                compaction_summary: true,
                fork_file_invalidations: Vec::new(),
            }),
        ];
        let budget = || crate::CompactCommitBudget {
            context_window: 100_000,
            estimate: std::sync::Arc::new(|_| 100),
        };
        let receipt = chat
            .commit_compact(snap.clone(), candidate.clone(), budget())
            .await
            .expect("normal commit_compact must succeed");
        assert!(receipt.applied);
        assert!(receipt.epoch > snap.history_epoch);

        // Pre-rename fault fails before commit without advancing epoch or mutating items.
        let snap_pre = chat.snapshot_for_compact().await.unwrap();
        let items_before_pre = chat.items().await.unwrap();
        crate::persist::fault::fail_atomic_replace_for(path.clone());
        let pre_err = chat
            .commit_compact(snap_pre.clone(), candidate.clone(), budget())
            .await
            .expect_err("pre-rename rewrite fault must return Err");
        assert!(
            matches!(pre_err, ChatError::PersistenceFailed(_)),
            "{pre_err:?}"
        );
        assert_eq!(chat.history_epoch().await.unwrap(), snap_pre.history_epoch);
        assert_eq!(chat.items().await.unwrap(), items_before_pre);

        // Post-rename double reopen failure surfaces Err(PersistenceFailed(_)).
        let snap_reopen = chat.snapshot_for_compact().await.unwrap();
        crate::persist::fault::fail_reopen_after_rewrite_for(path.clone());
        crate::persist::fault::fail_reopen_after_rewrite_for(path);
        let reopen_err = chat
            .commit_compact(snap_reopen, candidate, budget())
            .await
            .expect_err("double post-rename reopen failure must return Err");
        assert!(
            matches!(reopen_err, ChatError::PersistenceFailed(_)),
            "{reopen_err:?}"
        );
    }

    #[tokio::test]
    async fn commit_compact_splices_concurrent_notices_before_trailing_excluded_turns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compact-concurrent-notices.jsonl");
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();

        let p1 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("u1".into(), p1)
            .await
            .unwrap();
        chat.push_assistant(protocol::AssistantItem {
            content: "a1".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();

        let p2 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("u2".into(), p2)
            .await
            .unwrap();
        chat.push_assistant(protocol::AssistantItem {
            content: "a2".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();

        let p3 = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("u3-excl".into(), p3)
            .await
            .unwrap();
        chat.push_assistant(protocol::AssistantItem {
            content: "a3-excl".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
        chat.associate_prompt_id("turn-p3", p3).await.unwrap();
        chat.exclude_turn_from_model_context("turn-p3")
            .await
            .unwrap();

        let snap = chat.snapshot_for_compact().await.unwrap();
        let candidate = vec![
            protocol::ConversationItem::system("sys"),
            protocol::ConversationItem::SystemReminder(protocol::SystemReminderItem {
                content: format!("{}summary body", crate::CONTINUATION_PREFIX),
                compaction_summary: true,
                fork_file_invalidations: Vec::new(),
            }),
            protocol::ConversationItem::indexed_user("u2", p2),
            protocol::ConversationItem::assistant("a2", vec![]),
            protocol::ConversationItem::indexed_user("u3-excl", p3),
            protocol::ConversationItem::assistant("a3-excl", vec![]),
        ];

        // Concurrent BackgroundTaskNotice and AgentMessage arrive after snapshot_for_compact.
        chat.append_background_task_notice(protocol::BackgroundTaskNoticeDraft {
            delivery_id: "bg-concurrent".into(),
            entries: Vec::new(),
            remaining_pending: 0,
            summary: format!("concurrent bg {}", "b".repeat(400)),
        })
        .await
        .unwrap();
        chat.append_agent_message(protocol::AgentMessageDraft {
            message_id: "agent-concurrent".into(),
            sender_session_id: "sess-worker".into(),
            sender_path: "/root/worker".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("t-1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: format!("concurrent agent {}", "c".repeat(400)),
            background_tasks: None,
            truncated: false,
        })
        .await
        .unwrap();

        let excluded_set = std::collections::BTreeSet::from([p3]);
        let baseline_visible_tokens = crate::usage::estimate_items_tokens(
            &crate::omit_excluded_turns(&candidate, &excluded_set),
        );
        let excluded_for_strict = excluded_set.clone();
        let strict_budget = crate::CompactCommitBudget {
            context_window: baseline_visible_tokens,
            estimate: std::sync::Arc::new(move |merged| {
                let visible = crate::omit_excluded_turns(merged, &excluded_for_strict);
                crate::usage::estimate_items_tokens(&visible)
            }),
        };
        let overflow_err = chat
            .commit_compact(snap.clone(), candidate.clone(), strict_budget)
            .await
            .expect_err("concurrent notices before trailing excluded turn must be counted against strict budget");
        assert!(
            matches!(overflow_err, ChatError::SizeExceeded),
            "expected SizeExceeded, got {overflow_err:?}"
        );

        let excluded_for_accept = excluded_set.clone();
        let generous_budget = crate::CompactCommitBudget {
            context_window: 100_000,
            estimate: std::sync::Arc::new(move |merged| {
                let visible = crate::omit_excluded_turns(merged, &excluded_for_accept);
                crate::usage::estimate_items_tokens(&visible)
            }),
        };
        let receipt = chat
            .commit_compact(snap, candidate, generous_budget)
            .await
            .expect("commit_compact must succeed when budget covers concurrent notices");
        assert!(receipt.applied);
        assert_eq!(receipt.excluded_prompt_indexes, excluded_set);

        let bg_pos = receipt
            .items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == "bg-concurrent"))
            .expect("concurrent background notice in committed items");
        let agent_pos = receipt
            .items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::AgentMessage(m) if m.message_id == "agent-concurrent"))
            .expect("concurrent agent message in committed items");
        let excl_pos = receipt
            .items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(p3)))
            .expect("trailing excluded turn in committed items");
        assert!(
            bg_pos < agent_pos && agent_pos < excl_pos,
            "concurrent notices must preserve order and appear before trailing excluded user turn (bg={bg_pos}, agent={agent_pos}, excl={excl_pos})"
        );

        let visible = chat.model_context_items().await.unwrap();
        assert!(visible.iter().any(|item| matches!(
            item,
            protocol::ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == "bg-concurrent"
        )));
        assert!(visible.iter().any(|item| matches!(
            item,
            protocol::ConversationItem::AgentMessage(m) if m.message_id == "agent-concurrent"
        )));
        assert!(visible.iter().all(|item| match item {
            protocol::ConversationItem::User(u) => u.prompt_index != Some(p3),
            protocol::ConversationItem::Assistant(a) => a.content != "a3-excl",
            _ => true,
        }));
    }
}

#[cfg(test)]
mod idle_native_display_identity_tests {
    use super::valid_native_display;
    use protocol::{
        ClientMessageMeta, ConversationItem, DisplaySource, ExecutionOwner, NativeAssistantDisplay,
        StoredContentRef,
    };

    #[test]
    fn idle_display_does_not_inherit_the_last_client_turn() {
        let mut user = ConversationItem::user("prior input");
        if let ConversationItem::User(user) = &mut user {
            user.client_message = Some(ClientMessageMeta {
                message_id: "current-turn".into(),
                content_ref: StoredContentRef {
                    relative_path: "content.json".into(),
                    sha256: "a".repeat(64),
                    bytes: 1,
                },
                history_epoch: 7,
            });
        }
        let make = |turn: Option<&str>, epoch: u64, session: &str| {
            let mut item = ConversationItem::assistant("notice", vec![]);
            if let ConversationItem::Assistant(assistant) = &mut item {
                assistant.display = Some(NativeAssistantDisplay {
                    fallback: None,
                    stream: None,
                    id: "fallback-id".into(),
                    source: DisplaySource {
                        owner: ExecutionOwner {
                            session_id: session.into(),
                            executor_id: Some(session.into()),
                            turn_id: turn.map(str::to_owned),
                        },
                        history_epoch: epoch,
                    },
                });
            }
            item
        };
        let path = std::path::Path::new("/tmp/owner.jsonl");
        let items = [user];
        for turn in [None, Some("")] {
            assert!(
                valid_native_display(&make(turn, 7, "owner"), path, 7, &items),
                "a global idle notice is independent of the preceding client turn"
            );
        }
        assert!(valid_native_display(
            &make(Some("current-turn"), 7, "owner"),
            path,
            7,
            &items
        ));
        assert!(!valid_native_display(
            &make(Some("old-turn"), 7, "owner"),
            path,
            7,
            &items
        ));
        assert!(!valid_native_display(
            &make(None, 8, "owner"),
            path,
            7,
            &items
        ));
        assert!(!valid_native_display(
            &make(None, 7, "other"),
            path,
            7,
            &items
        ));
    }

    #[tokio::test]
    async fn v4_watermark_remains_monotonic_across_rewind_compact_replace_and_rollbacks() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wm.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user("u1")).await.unwrap();
        let snap = chat.snapshot_for_compact().await.unwrap();
        let anchor = crate::RequestAnchor {
            history_epoch: snap.history_epoch,
            item_count: snap.items.len() as u64,
            notice_seq: snap.notice_seq,
        };
        let committed = chat
            .commit_sample_with_batch(
                anchor,
                vec![ConversationItem::assistant(
                    "",
                    vec![
                        protocol::ToolCall {
                            id: "a".into(),
                            name: "t1".into(),
                            arguments: "{}".into(),
                        },
                        protocol::ToolCall {
                            id: "b".into(),
                            name: "t2".into(),
                            arguments: "{}".into(),
                        },
                    ],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "sess".into(),
                }),
            )
            .await
            .unwrap();
        let batch = committed.tool_batch.unwrap();
        for (i, id) in ["a", "b"].iter().enumerate() {
            chat.push_tool_result_with_binding(
                protocol::ToolResultItem {
                    ok: Some(true),
                    tool_call_id: (*id).into(),
                    content: "ok".into(),
                    images: vec![],
                    display: None,
                    outcome: None,
                    control: None,
                },
                Some(crate::ToolResultBinding {
                    version: crate::TOOL_RESULT_BINDING_VERSION,
                    batch_id: batch.batch_id.clone(),
                    assistant_offset: 0,
                    raw_index: i,
                    display_id: batch.entries[i].display_id.clone().unwrap(),
                    provider_call_id: (*id).into(),
                    source: crate::ToolResultSource::Observed,
                }),
            )
            .await
            .unwrap();
        }
        let wm_after_sample = crate::persist::read_jsonl_transcript(&path)
            .unwrap()
            .watermark
            .unwrap();
        assert_eq!(wm_after_sample.next_sequence, 3);

        // Prepare rewind + abort + rollback must keep watermark >= 3.
        let rewind_items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
        ];
        let prep = chat
            .prepare_rewind(rewind_items.clone(), "txn-1".into())
            .await
            .unwrap();
        prep.abort().await.unwrap();
        chat.restore_after_rewind_rollback().await.unwrap();
        assert_eq!(
            crate::persist::read_jsonl_transcript(&path)
                .unwrap()
                .watermark
                .unwrap()
                .next_sequence,
            3
        );

        // Actual rewind to before the batch drops the batch items, but watermark must NOT regress.
        let prep2 = chat
            .prepare_rewind(rewind_items, "txn-2".into())
            .await
            .unwrap();
        let mut txn2 = crate::rewind_txn::prepare_rewind_transaction(
            &path,
            dir.path(),
            "txn-2".into(),
            1,
            &[],
            &[],
            prep2.conversation_tmp().to_path_buf(),
            prep2.meta_tmp().to_path_buf(),
            prep2.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn2.set_phase(crate::rewind::RewindPhase::Applying)
            .await
            .unwrap();
        prep2.commit().await.unwrap();
        let wm_after_rewind = crate::persist::read_jsonl_transcript(&path)
            .unwrap()
            .watermark
            .unwrap();
        assert!(wm_after_rewind.next_sequence >= 3, "{wm_after_rewind:?}");
        assert_eq!(wm_after_rewind.namespace, wm_after_sample.namespace);

        // Compact commit keeps watermark monotonic and increments epoch.
        let c_snap = chat.snapshot_for_compact().await.unwrap();
        chat.commit_compact(
            c_snap,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("u1"),
            ],
            crate::CompactCommitBudget {
                context_window: 100_000,
                estimate: std::sync::Arc::new(|_| 100),
            },
        )
        .await
        .unwrap();
        let wm_after_compact = crate::persist::read_jsonl_transcript(&path)
            .unwrap()
            .watermark
            .unwrap();
        assert!(wm_after_compact.next_sequence >= 3, "{wm_after_compact:?}");

        // Replace items keeps watermark monotonic and v4 header intact.
        chat.replace_items(vec![ConversationItem::system("sys")])
            .await
            .unwrap();
        let wm_after_replace = crate::persist::read_jsonl_transcript(&path)
            .unwrap()
            .watermark
            .unwrap();
        assert!(wm_after_replace.next_sequence >= 3, "{wm_after_replace:?}");

        // Commit sample failure on persist_fault preserves previous watermark & does not corrupt disk.
        chat.push_item(ConversationItem::user("u2")).await.unwrap();
        let snap2 = chat.snapshot_for_compact().await.unwrap();
        let anchor2 = crate::RequestAnchor {
            history_epoch: snap2.history_epoch,
            item_count: snap2.items.len() as u64,
            notice_seq: snap2.notice_seq,
        };
        crate::persist_fault::fail_atomic_replace_for(path.clone());
        let err = chat
            .commit_sample_with_batch(
                anchor2,
                vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c".into(),
                        name: "t3".into(),
                        arguments: "{}".into(),
                    }],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p2".into(),
                    executor_id: "exec".into(),
                    session_id: "sess".into(),
                }),
            )
            .await
            .unwrap_err();
        assert!(!err.to_string().is_empty());
        let wm_after_fail = crate::persist::read_jsonl_transcript(&path)
            .unwrap()
            .watermark
            .unwrap();
        assert!(wm_after_fail.next_sequence >= 3, "{wm_after_fail:?}");
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn v4_sequence_exhaustion_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exhausted.jsonl");
        let wm = crate::IdentityWatermark {
            version: crate::IDENTITY_WATERMARK_VERSION,
            namespace: "0123456789abcdef0123456789abcdef".into(),
            history_epoch: 0,
            next_sequence: u64::MAX,
        };
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
        ];
        crate::persist::write_jsonl_file_atomic_keeping_raw_v4(
            &path,
            &items,
            &[],
            crate::persist::V4WriteView {
                version_floor: crate::persist::JSONL_SCHEMA_VERSION,
                watermark: Some(&wm),
                tool_batches: &[None, None],
                tool_result_bindings: &[None, None],
            },
        )
        .await
        .unwrap();
        let before = std::fs::read(&path).unwrap();

        let chat = crate::handle::ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let snap = chat.snapshot_for_compact().await.unwrap();
        let anchor = crate::RequestAnchor {
            history_epoch: snap.history_epoch,
            item_count: snap.items.len() as u64,
            notice_seq: snap.notice_seq,
        };
        let err = chat
            .commit_sample_with_batch(
                anchor,
                vec![ConversationItem::assistant(
                    "",
                    vec![
                        protocol::ToolCall {
                            id: "a".into(),
                            name: "t1".into(),
                            arguments: "{}".into(),
                        },
                        protocol::ToolCall {
                            id: "b".into(),
                            name: "t2".into(),
                            arguments: "{}".into(),
                        },
                    ],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "sess".into(),
                }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exhausted"), "{err}");
        chat.shutdown_history().await.unwrap();
        drop(chat);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn v4_prepare_rewind_preserves_identities_when_env_or_session_meta_changes() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rewind_env.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_item(ConversationItem::user(format!(
            "{}\ncwd=/old\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG,
        )))
        .await
        .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("old-title".into()),
            manual: true,
            creation_source: None,
        }))
        .await
        .unwrap();
        chat.push_item(ConversationItem::indexed_user("u1", 1))
            .await
            .unwrap();
        let snap = chat.snapshot_for_compact().await.unwrap();
        let committed = chat
            .commit_sample_with_batch(
                crate::RequestAnchor {
                    history_epoch: snap.history_epoch,
                    item_count: snap.items.len() as u64,
                    notice_seq: snap.notice_seq,
                },
                vec![ConversationItem::assistant(
                    "",
                    vec![
                        protocol::ToolCall {
                            id: "".into(),
                            name: "t_empty".into(),
                            arguments: "{}".into(),
                        },
                        protocol::ToolCall {
                            id: "dup".into(),
                            name: "t_dup1".into(),
                            arguments: "{}".into(),
                        },
                        protocol::ToolCall {
                            id: "dup".into(),
                            name: "t_dup2".into(),
                            arguments: "{}".into(),
                        },
                    ],
                )],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(crate::ToolBatchRequest {
                    mode: crate::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "sess".into(),
                }),
            )
            .await
            .unwrap();
        let batch = committed.tool_batch.unwrap();
        for (raw_idx, id) in [(0usize, ""), (1usize, "dup")] {
            chat.push_tool_result_with_binding(
                protocol::ToolResultItem {
                    ok: Some(true),
                    tool_call_id: id.into(),
                    content: format!("ok-{raw_idx}"),
                    images: vec![],
                    display: None,
                    outcome: None,
                    control: None,
                },
                Some(crate::ToolResultBinding {
                    version: crate::TOOL_RESULT_BINDING_VERSION,
                    batch_id: batch.batch_id.clone(),
                    assistant_offset: 0,
                    raw_index: raw_idx,
                    display_id: batch.entries[raw_idx].display_id.clone().unwrap(),
                    provider_call_id: id.into(),
                    source: crate::ToolResultSource::Observed,
                }),
            )
            .await
            .unwrap();
        }
        let snap_turn1 = chat.snapshot_for_compact().await.unwrap();
        chat.push_item(ConversationItem::indexed_user("u2", 2))
            .await
            .unwrap();

        // System("sys") matches index 0 (matched >= 1), while EnvironmentContext & SessionMeta changed.
        let mut rewind_items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user(format!(
                "{}\ncwd=/new\n{}",
                protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
                protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG,
            )),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("new-title".into()),
                manual: true,
                creation_source: None,
            }),
        ];
        rewind_items.extend(snap_turn1.items[3..].iter().cloned());
        let prep = chat
            .prepare_rewind(rewind_items, "txn-env".into())
            .await
            .unwrap();
        let staged = crate::persist::read_jsonl_transcript(prep.conversation_tmp()).unwrap();
        assert_eq!(
            staged.tool_batches.iter().flatten().count(),
            1,
            "v4 batch identity must be preserved across env/session_meta changes"
        );
        assert_eq!(
            staged.tool_result_bindings.iter().flatten().count(),
            2,
            "v4 tool result bindings (including empty/dup) must be preserved across env/session_meta changes"
        );
        prep.abort().await.unwrap();
        chat.restore_after_rewind_rollback().await.unwrap();
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn v4_append_prepared_item_with_workspace_preserves_tool_result_binding() {
        use tokio::io::AsyncReadExt;

        let (mut reader, writer) = tokio::io::duplex(8192);
        let mut persistence = super::ChatPersistence::Injected(Box::new(writer));
        let budget = protocol::ContentBudget::new(64, 1024 * 1024);
        let workspace = protocol::ContentWorkspace::reserve(&budget, 64 * 1024).unwrap();
        let mut items = crate::history_items::HistoryItems::adopt(
            vec![ConversationItem::system("sys")],
            Some(&budget),
        )
        .unwrap();
        let mut ledger = crate::usage::TokenLedger::default();
        let mut failed = None;
        let binding = crate::ToolResultBinding {
            version: crate::TOOL_RESULT_BINDING_VERSION,
            batch_id: "b:0123456789abcdef0123456789abcdef:1".into(),
            assistant_offset: 0,
            raw_index: 0,
            display_id: "tool:v4:0123456789abcdef0123456789abcdef:4:exec:0:1".into(),
            provider_call_id: "c1".into(),
            source: crate::ToolResultSource::Observed,
        };
        let prepared = items
            .prepare_item_with_binding(
                ConversationItem::tool_result("c1", "ok"),
                Some(binding.clone()),
                true,
            )
            .unwrap();
        super::append_prepared_item(
            &mut persistence,
            &mut items,
            &mut ledger,
            &mut failed,
            0,
            prepared,
            Some(&workspace),
        )
        .await
        .unwrap();
        drop(persistence);
        let mut out = String::new();
        reader.read_to_string(&mut out).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(
            parsed.get("acp_identity"),
            Some(&serde_json::to_value(&binding).unwrap()),
            "append_owned via workspace must persist acp_identity: {out}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_history_cancellation_retry_drains_queued_close_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = crate::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let gate =
            crate::lease::arm_writer_pause_for_test(&path, crate::lease::WriterPause::HistoryClose);

        let first = tokio::spawn({
            let chat = chat.clone();
            async move { chat.shutdown_history().await }
        });
        gate.wait_entered().await;
        first.abort();
        let _ = first.await;

        let second = tokio::spawn({
            let chat = chat.clone();
            async move { chat.shutdown_history().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        gate.release();

        tokio::time::timeout(std::time::Duration::from_secs(3), second)
            .await
            .expect("second shutdown_history timed out")
            .unwrap()
            .expect("queued retry after cancelled CloseWriter must succeed");
        drop(chat);
        assert!(
            crate::SessionWriteLease::acquire(&path).is_ok(),
            "writer lease must be released after shutdown_history retry"
        );
    }

    #[tokio::test]
    async fn update_system_prompt_file_noop_and_preserves_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = crate::ChatStateHandle::spawn(path.clone(), "sys-v1".into())
            .await
            .unwrap();
        let epoch_before = chat.history_epoch().await.unwrap();
        assert!(!chat.update_system_prompt("sys-v1".into()).await.unwrap());
        assert!(chat.update_system_prompt("sys-v2".into()).await.unwrap());
        assert_eq!(chat.history_epoch().await.unwrap(), epoch_before);
        let items = chat.items().await.unwrap();
        assert_eq!(
            items.first(),
            Some(&ConversationItem::system("sys-v2".to_string()))
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let (_ver, persisted) = crate::persist::read_jsonl(&path).unwrap();
        assert_eq!(
            persisted.first(),
            Some(&ConversationItem::system("sys-v2".to_string()))
        );
    }

    #[tokio::test]
    async fn update_system_prompt_write_failure_rolls_back_without_poisoning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = crate::ChatStateHandle::spawn(path.clone(), "sys-old".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("hello".into(), 1)
            .await
            .unwrap();

        crate::persist::fault::fail_atomic_replace_for(path.clone());
        let err = chat
            .update_system_prompt("sys-new".into())
            .await
            .expect_err("injected write failure must surface");
        assert!(
            matches!(err, crate::ChatError::PersistenceFailed(_)),
            "{err:?}"
        );

        // Memory + disk stay on sys-old and writer is NOT poisoned so retry succeeds.
        assert_eq!(
            chat.items().await.unwrap().first(),
            Some(&ConversationItem::system("sys-old".to_string()))
        );
        assert!(chat.update_system_prompt("sys-new".into()).await.unwrap());
        assert_eq!(
            chat.items().await.unwrap().first(),
            Some(&ConversationItem::system("sys-new".to_string()))
        );
    }

    #[tokio::test]
    async fn update_system_prompt_injected_and_token_ledger_anchor_sync() {
        let dir = tempfile::tempdir().unwrap();
        let injected_path = dir.path().join("injected.jsonl");
        let injected =
            crate::ChatStateHandle::spawn_with_writer(injected_path, Vec::new(), "sys-1".into())
                .await
                .unwrap();
        assert!(injected
            .update_system_prompt("sys-injected".into())
            .await
            .unwrap());
        assert_eq!(
            injected.items().await.unwrap().first(),
            Some(&ConversationItem::system("sys-injected".to_string()))
        );

        // Missing System[0] insertion increments usage_anchor_item_count and updates authoritative_total.
        let mut persistence = super::ChatPersistence::Injected(Box::new(tokio::io::sink()));
        let mut items =
            crate::history_items::HistoryItems::unbudgeted(vec![ConversationItem::indexed_user(
                "u1", 1,
            )]);
        let mut ledger = crate::usage::TokenLedger {
            authoritative_total: Some(100),
            estimate_at_last_response: 80,
            usage_anchor_item_count: 1,
            ..Default::default()
        };
        let mut failed = None;
        let mut meta_state = super::MetaWriteState::default();
        let rewind_pause = None;
        let notices = super::NoticeBook::default();
        let mut boundary = crate::model_context::ModelContextBoundary::default();
        assert!(super::update_system_prompt_impl(
            &mut persistence,
            &mut items,
            &mut ledger,
            &mut failed,
            &mut meta_state,
            &rewind_pause,
            0,
            &notices,
            2,
            &mut boundary,
            "x".repeat(400),
        )
        .await
        .unwrap());
        assert_eq!(ledger.usage_anchor_item_count, 2);
        assert!(ledger.authoritative_total.unwrap() > 100);
        assert!(ledger.estimate_at_last_response > 80);

        // File-backed delta when replacing existing System[0] with authoritative_total.
        let file_path = dir.path().join("file_ledger.jsonl");
        let chat = crate::ChatStateHandle::spawn(file_path, "tiny".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("hello".into(), 1)
            .await
            .unwrap();
        chat.push_assistant(protocol::AssistantItem {
            content: "ok".into(),
            tool_calls: Vec::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
        chat.record_usage(Some(protocol::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            total_tokens: Some(110),
            completeness: protocol::UsageCompleteness::Complete,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert!(chat.update_system_prompt("y".repeat(400)).await.unwrap());
        let updated = chat.usage_snapshot().await.unwrap();
        assert!(updated.authoritative_total.unwrap() > 110);
        assert!(updated.estimate_at_last_response > 0);
    }
}
