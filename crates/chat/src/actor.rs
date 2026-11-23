use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use protocol::{
    ClientMessageMeta, ConversationItem, RouteItem, SubagentNoticeItem, SubagentNoticeReceipt,
    TokenUsage, UserItem,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use crate::client_content::{
    self, fault as client_fault, PreparedContent, PromptAccepted, PromptInsertError,
};
use crate::commands::{ChatCommand, ChatRequest, RewindPrepareInfo};
use crate::compact::merge_rewind_history;
use crate::history_items::HistoryItems;
use crate::lease::SessionWriteLease;
use crate::persist;
use crate::usage::{
    estimate_items_tokens, estimate_items_tokens_with_extension_context, is_provider_output_item,
    meta_path_for, notice_key, read_meta, write_meta_atomic, NoticeBook, SessionMeta, TokenLedger,
};
use crate::{
    retained_compaction_summary, ChatError, ChatResult, CommittedCompaction, CompactCommitBudget,
    CompactSnapshot, RequestAnchor,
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
        if persist::fault::take_fail_history_reaper_start() {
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

    pub(crate) fn join_raw(&self) -> Result<(), &'static str> {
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
                crate::lease::pause_if_armed_blocking(
                    lease.session_path(),
                    crate::lease::WriterPause::HistoryJoin,
                );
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

pub(crate) struct WriterInitialState {
    pub(crate) items: HistoryItems,
    pub(crate) rewind_history: HistoryItems,
    pub(crate) ledger: TokenLedger,
    pub(crate) next_prompt_index: u64,
    pub(crate) history_epoch: u64,
    pub(crate) notices: NoticeBook,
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
        if persist::fault::take_fail_history_sync(path) {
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
        ChatPersistence::Injected(_) => unreachable!("validated file writer"),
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
        prepend_record_separator: bool,
        /// Newline-terminated lines `read_jsonl` could not parse. Not items.
        skipped_raw_lines: Vec<Vec<u8>>,
    },
    Injected(Box<dyn AsyncWrite + Unpin + Send>),
}

struct RewindPause {
    txn_id: String,
    conversation_tmp: PathBuf,
    meta_tmp: PathBuf,
    history_tmp: PathBuf,
    new_items: HistoryItems,
    new_ledger: TokenLedger,
    malformed_tail: Option<persist::RawTailSpan>,
}

impl ChatPersistence {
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
            Self::Injected(_) => Ok(()),
        }
    }

    async fn append_owned(
        &mut self,
        item: &ConversationItem,
        workspace: &Arc<protocol::ContentWorkspace>,
    ) -> ChatResult<()> {
        use tokio::io::AsyncWriteExt;
        let encoded = persist::serialize_jsonl_item_owned(item, workspace)?;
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
                if persist::fault::take_short_append(path) {
                    writer
                        .write_all(&encoded.line[..encoded.line.len() / 2])
                        .await?;
                    writer.flush().await?;
                    return Err(ChatError::Io(std::io::Error::other("injected short write")));
                }
                writer.write_all(&encoded.line).await?;
                crate::lease::pause_if_armed_blocking(
                    path,
                    crate::lease::WriterPause::HistoryWrite,
                );
                writer.flush().await?;
                *prepend_record_separator = false;
                writer.mark_raw_tail_sealed();
            }
            Self::Injected(writer) => {
                writer.write_all(&encoded.line).await?;
                writer.flush().await?;
            }
        }
        Ok(())
    }

    async fn append(&mut self, item: &ConversationItem) -> ChatResult<()> {
        self.verify_first_raw_append()?;
        self.append_after_tail_validation(item).await
    }

    async fn append_after_tail_validation(&mut self, item: &ConversationItem) -> ChatResult<()> {
        match self {
            Self::File {
                path,
                writer,
                prepend_record_separator,
                ..
            } => {
                if persist::fault::take_short_append(path) {
                    return persist::write_file_short_item(writer, item, *prepend_record_separator)
                        .await;
                }
                persist::write_file_item(path, writer, item, *prepend_record_separator).await?;
                *prepend_record_separator = false;
                writer.mark_raw_tail_sealed();
                Ok(())
            }
            Self::Injected(writer) => persist::write_item(writer.as_mut(), item).await,
        }
    }

    async fn rewrite(&mut self, items: &[ConversationItem]) -> Result<(), BatchRewriteError> {
        self.rewrite_guarded(items, None, None, None).await
    }

    async fn rewrite_guarded(
        &mut self,
        items: &[ConversationItem],
        precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
        admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
        commit: Option<crate::commands::WaitingCommit>,
    ) -> Result<(), BatchRewriteError> {
        match self {
            Self::File {
                path,
                writer,
                format,
                prepend_record_separator,
                skipped_raw_lines,
            } => {
                // Compact, rewind, and the first sample commit replace items.
                // These lines are not items, so keep them instead of guessing
                // that they belonged to the dropped prefix.
                let (replacement, rewritten_tail) =
                    persist::write_jsonl_file_atomic_keeping_raw_and_tail_if(
                        path,
                        items,
                        skipped_raw_lines,
                        writer.raw_tail().map(|span| (&*writer, span)),
                        precondition,
                        admit,
                        commit,
                    )
                    .await
                    .map_err(BatchRewriteError::Uncommitted)?;
                *format = persist::PersistenceFormat::from_schema_version(
                    persist::jsonl_header_for_items(items),
                );
                *prepend_record_separator = false;
                if let Some(replacement) = replacement {
                    *writer = replacement;
                    crate::lease::pause_if_armed(
                        path,
                        crate::lease::WriterPause::WaitingWriterInstalled,
                    )
                    .await;
                    return Ok(());
                }
                if persist::fault::take_fail_reopen_after_rewrite(path) {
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
                if persist::fault::take_fail_reopen_after_rewrite(path) {
                    return Err(ChatError::PersistenceFailed(
                        "injected reopen after rewrite".into(),
                    ));
                }
                *writer = persist::open_private_append_with_tail(path, tail).await?;
                Ok(())
            }
            Self::Injected(_) => Err(ChatError::PersistenceFailed(
                "cannot reopen an injected append-only writer".into(),
            )),
        }
    }

    fn session_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::File { path, .. } => Some(path),
            Self::Injected(_) => None,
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
        mut items,
        mut rewind_history,
        mut ledger,
        mut next_prompt_index,
        mut history_epoch,
        mut notices,
    } = state;
    let mut deleting = false;
    let mut failed: Option<String> = None;
    let mut pending_native: Option<
        Arc<tokio::sync::Mutex<crate::native_append::NativeAppendState>>,
    > = None;
    let mut meta_dirty = false;
    let mut rewind_pause: Option<RewindPause> = None;
    let mut extension_context = RequestExtension::default();
    let mut compact_revision = 0u64;
    let mut boundary = persistence
        .session_path()
        .map(crate::model_context::ModelContextBoundary::load)
        .unwrap_or_default();

    while let Some(cmd) = cmd_rx.recv().await {
        // A prepared delete is terminal for admission. Retain the actual writer
        // lease until the lifecycle owner confirms shutdown, including retries.
        if deleting
            && !matches!(
                &cmd,
                ChatCommand::PrepareDelete { .. }
                    | ChatCommand::CloseWriter { .. }
                    | ChatCommand::CloseWriterOwned { .. }
            )
        {
            drop(cmd);
            continue;
        }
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
                let bound =
                    crate::projection::allocation_bound(&(&items[..], &rewind_history[..]), limit);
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
                        .fork_prefix_tree(
                            path,
                            transcript.items,
                            transcript.skipped_raw_lines,
                            target,
                            children,
                        )
                        .await
                }
                .await;
                let _ = reply.send(result);
            }
            ChatCommand::CloseWriterOwned { prepared, reply } => {
                // Keep the original OS/static source. Do not create a Custom IO
                // error (String + boxes) or stringify it on this connected path.
                let result = if pending_native.is_some() {
                    Err(prepared.static_error("original native append awaiting recovery"))
                } else {
                    match &mut persistence {
                        ChatPersistence::File { writer, path, .. } => {
                            let flushed = match writer {
                                persist::PrivateFile::Direct { file, .. } => {
                                    std::io::Write::flush(file).and_then(|()| file.sync_data())
                                }
                                persist::PrivateFile::Async(_) => {
                                    let _ = reply.send(Err(prepared.static_error(
                                        "owned close requires the supervised direct history writer",
                                    )));
                                    continue;
                                }
                            };
                            match flushed {
                                Err(error) => Err(prepared.os_error(error).unwrap_or_else(|(_, error)| {
                                    // std::fs::File::sync_data on supported Unix
                                    // is the OS fdatasync/fsync wrapper; it creates
                                    // only last_os_error, never a Custom payload.
                                    panic!("std File sync_data violated its OS-error contract: {:?}", error.kind())
                                })),
                                Ok(()) => match persist::fault::take_fail_history_close(path) {
                                    Some(message) => Err(prepared.static_error(message)),
                                    None => Ok(prepared),
                                },
                            }
                        }
                        ChatPersistence::Injected(_) => Ok(prepared),
                    }
                };
                let stop = result.is_ok();
                if stop {
                    if let Some(path) = persistence.session_path() {
                        crate::lease::pause_if_armed_blocking(
                            path,
                            crate::lease::WriterPause::HistoryClose,
                        );
                    }
                }
                let _ = reply.send(result);
                if stop {
                    break;
                }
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
                            .and_then(persist::fault::take_fail_history_close)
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
                        crate::lease::pause_if_armed_blocking(
                            path,
                            crate::lease::WriterPause::HistoryClose,
                        );
                    }
                }
                let _ = reply.send(result);
                if stop {
                    break;
                }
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
                            crate::lease::pause_if_armed(
                                path,
                                crate::lease::WriterPause::NativeAppend,
                            )
                            .await;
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
                        ChatPersistence::Injected(_) => Err(crate::NativeAppendError::Unavailable),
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
                    crate::lease::pause_if_armed(
                        path,
                        crate::lease::WriterPause::NativeAppendResult,
                    )
                    .await;
                }
                let _ = reply.send(result);
            }
            ChatCommand::Push { item, reply } => {
                let _ = reply.send(
                    push(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &rewind_pause,
                        item,
                    )
                    .await,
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
                let _ = reply.send(
                    append_client_user(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &rewind_pause,
                        &mut next_prompt_index,
                        history_epoch,
                        &notices,
                        &mut meta_dirty,
                        item,
                        prepared,
                        meta,
                    )
                    .await,
                );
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
                    let context = items
                        .filtered_prepaid(&indexes, items.prepare_readonly_clone()?)?
                        .into_snapshot()?;
                    Ok((context, ledger.clone()))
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
                items: batch,
                reply,
            } => {
                let _ = reply.send(
                    push_batch(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &rewind_pause,
                        batch,
                    )
                    .await,
                );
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
                    )
                    .await,
                );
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
                let filtered = crate::model_context::omit_excluded_turns(&items, &indexes);
                // Anchor is the full on-disk history. The estimate is the filtered
                // context, so a reload does not put the refused user text back.
                ledger.note_exclusion(&items, &indexes, estimate_items_tokens(&filtered));
                let result = (|| -> ChatResult<()> {
                    if let Some(path) = persistence.session_path() {
                        boundary.store(path)?;
                    }
                    persist_meta(
                        &persistence,
                        &items,
                        &ledger,
                        next_prompt_index,
                        &mut meta_dirty,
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
                    let context = items
                        .filtered_prepaid(&indexes, items.prepare_readonly_clone()?)?
                        .into_snapshot()?;
                    Ok((context, ledger.clone()))
                });
                let _ = reply.send(result);
            }
            ChatCommand::ExcludedPromptIndexes { reply } => {
                let _ = reply.send(snapshot(&failed, || {
                    boundary.applicable_indexes(&items, history_epoch)
                }));
            }
            ChatCommand::Items { reply } => {
                let _ = reply.send(snapshot(&failed, || ()).and_then(|()| items.snapshot()));
            }
            ChatCommand::RewindHistory { reply } => {
                let result =
                    snapshot(&failed, || ()).and_then(|()| rewind_history.merged_snapshot(&items));
                let _ = reply.send(result);
            }
            ChatCommand::CaptureRewindHistory { live, reply } => {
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
                            &mut failed,
                            &rewind_pause,
                            live,
                        )
                        .await
                    }
                };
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
                                &mut meta_dirty,
                                &rewind_pause,
                                &mut history_epoch,
                                &notices,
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
            ChatCommand::Replace {
                items: next,
                keep_last_route,
                reply,
            } => {
                let next = if keep_last_route {
                    match install_last_recorded_route(next, &items) {
                        Ok(next) => next,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    }
                } else {
                    next
                };
                let result = replace(
                    &mut persistence,
                    &mut items,
                    &ledger,
                    &mut failed,
                    &mut meta_dirty,
                    &rewind_pause,
                    &mut history_epoch,
                    &notices,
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
                        &mut meta_dirty,
                        &rewind_pause,
                        &mut history_epoch,
                        &notices,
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
                let _ = reply.send(record_usage(
                    &persistence,
                    &items,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_dirty,
                    &rewind_pause,
                    history_epoch,
                    &notices,
                    usage,
                    &extension_context,
                    &boundary,
                ));
            }
            ChatCommand::UsageSnapshot { reply } => {
                let _ = reply.send(snapshot(&failed, || ledger.clone()));
            }
            ChatCommand::ReseedAfterCompaction { items: next, reply } => {
                let _ = reply.send(reseed_after_compaction(
                    &persistence,
                    &next,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_dirty,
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
                    &mut meta_dirty,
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
                    &mut meta_dirty,
                    &rewind_pause,
                    history_epoch,
                    &notices,
                ));
            }
            ChatCommand::PrepareRewind {
                items: next,
                ledger: next_ledger,
                txn_id,
                reply,
            } => {
                let _ = reply.send(
                    prepare_rewind(
                        &mut persistence,
                        &items,
                        &ledger,
                        next_prompt_index,
                        &mut failed,
                        &mut rewind_pause,
                        history_epoch,
                        &notices,
                        next,
                        next_ledger,
                        txn_id,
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
                    txn_id,
                )
                .await;
                if result.is_ok() {
                    store_boundary(&mut boundary, &persistence, &items, history_epoch);
                }
                let _ = reply.send(result);
            }
            ChatCommand::AbortRewind { txn_id, reply } => {
                let _ = reply.send(abort_rewind(&mut rewind_pause, txn_id).await);
            }
            ChatCommand::RestoreAfterRewindRollback { reply } => {
                let _ = reply.send(
                    restore_after_rewind_rollback(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut next_prompt_index,
                        &mut history_epoch,
                        &mut notices,
                        &mut failed,
                        &mut rewind_pause,
                    )
                    .await,
                );
            }
            ChatCommand::AppendSubagentNotice { notice, reply } => {
                let _ = reply.send(
                    append_subagent_notice(
                        &mut persistence,
                        &mut items,
                        &mut ledger,
                        &mut failed,
                        &mut meta_dirty,
                        &rewind_pause,
                        &mut notices,
                        next_prompt_index,
                        history_epoch,
                        notice,
                    )
                    .await,
                );
            }
            ChatCommand::SnapshotForCompact { reply } => {
                let _ = reply.send(snapshot_for_compact(
                    &items,
                    &failed,
                    &rewind_pause,
                    history_epoch,
                    notices.high_water,
                    &mut compact_revision,
                ));
            }
            ChatCommand::CommitCompact {
                snapshot,
                candidate,
                budget,
                reply,
            } => {
                let result = commit_compact(
                    &mut persistence,
                    &mut items,
                    &mut ledger,
                    &mut failed,
                    &mut meta_dirty,
                    &rewind_pause,
                    &mut history_epoch,
                    &notices,
                    next_prompt_index,
                    &extension_context,
                    snapshot,
                    candidate,
                    budget,
                )
                .await;
                if result.is_ok() {
                    store_boundary(&mut boundary, &persistence, &items, history_epoch);
                }
                let _ = reply.send(result);
            }
            ChatCommand::CommitSample {
                anchor,
                response_items,
                usage,
                extension_context: context,
                display_content,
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
                            &mut meta_dirty,
                            &rewind_pause,
                            next_prompt_index,
                            history_epoch,
                            &notices,
                            &boundary,
                            anchor,
                            response_items,
                            usage,
                            &context,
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

async fn persist_rewind_history_sidecar(
    path: Option<PathBuf>,
    items: &[ConversationItem],
) -> ChatResult<()> {
    let Some(path) = path else {
        return Ok(());
    };
    persist::write_jsonl_file_atomic(&path, items).await
}

async fn capture_rewind_history(
    history_path: Option<PathBuf>,
    rewind_history: &mut HistoryItems,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    live: Vec<ConversationItem>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let merged = HistoryItems::adopt(
        merge_rewind_history(rewind_history, &live),
        rewind_history.budget(),
    )?;
    persist_rewind_history_sidecar(history_path, &merged).await?;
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
                *persistence = ChatPersistence::Injected(Box::new(tokio::io::sink()));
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

async fn push_batch(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    rewind_pause: &Option<RewindPause>,
    batch: Vec<ConversationItem>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    if batch.is_empty() {
        return Ok(());
    }
    if matches!(persistence, ChatPersistence::Injected(_)) {
        return Err(ChatError::AtomicBatchUnsupported);
    }
    let batch = HistoryItems::adopt_stamped(batch, items.budget())?;
    persist::validate_jsonl_items(&batch)?;
    let mut next = items.try_clone()?;
    next.try_extend(&batch)?;
    let rewrite = persistence.rewrite(&next).await;
    if recover_committed_rewrite(persistence, rewrite, failed).await? {
        for item in &batch {
            if !is_provider_output_item(item) {
                ledger.estimated_since_model = ledger
                    .estimated_since_model
                    .saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
            }
        }
        *items = next;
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
        ChatPersistence::Injected(_) => false,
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
        .is_some_and(persist::fault::take_fail_route_save)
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
            // A short write on an existing v3 file can leave a partial line.
            // The v1/v2 upgrade rewrites atomically and does not use this path.
            if matches!(
                persistence,
                ChatPersistence::File {
                    format: persist::PersistenceFormat::SchemaV3,
                    ..
                }
            ) {
                *failed = Some(err.to_string());
            }
            Err(err)
        }
    }
}

fn install_last_recorded_route(
    mut next: HistoryItems,
    current: &HistoryItems,
) -> ChatResult<HistoryItems> {
    // Reserve and clone before touching next; the prepared item carries its claim.
    let route = current
        .iter()
        .rev()
        .find(|item| matches!(item, ConversationItem::Route(_)));
    if let Some(route) = route {
        let mut paid = HistoryItems::copy_slice(std::slice::from_ref(route), next.budget())?;
        next.retain(|item| !matches!(item, ConversationItem::Route(_)));
        next.try_append_owned(&mut paid)?;
    } else {
        next.retain(|item| !matches!(item, ConversationItem::Route(_)));
    }
    Ok(next)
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
    meta_dirty: &mut bool,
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
    if client_fault::take(&session_path, client_fault::InsertPoint::Append) {
        return Err(client_content::reject_uncommitted(prepared));
    }
    if item.prompt_index.is_none() {
        match reserve_prompt_index(
            persistence,
            items,
            ledger,
            next_prompt_index,
            failed,
            meta_dirty,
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
        .append_after_tail_validation(stored_prepared.item())
        .await
    {
        if matches!(error, ChatError::OversizedJsonlItem { .. }) {
            return Err(client_content::reject_uncommitted(prepared));
        }
        *failed = Some(error.to_string());
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    if client_fault::take(&session_path, client_fault::InsertPoint::Flush) {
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
    if client_fault::take(&session_path, client_fault::InsertPoint::Receipt) {
        *failed = Some("injected client content receipt failure".into());
        let _ = prepared.disarm();
        return Err(PromptInsertError::CommitUnknown);
    }
    client_fault::pause_after_prefix(&session_path).await;
    let _ = prepared.disarm();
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
    item: ConversationItem,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    let prepared_item = items.prepare_item(item, true)?;
    if starts_prompt_user(prepared_item.item()) {
        let repaired = items.repair(1)?;
        if repaired > 0 {
            let rewrite = persistence.rewrite(items).await;
            if let Err(err) = recover_committed_rewrite(persistence, rewrite, failed).await {
                *failed = Some(err.to_string());
                return Err(err);
            }
            if let Some(msg) = failed.as_ref() {
                return Err(ChatError::PersistenceFailed(msg.clone()));
            }
        }
    }
    append_prepared_item(persistence, items, ledger, failed, prepared_item, None).await
}

async fn append_prepared_item(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    prepared_item: crate::history_items::PreparedItem,
    workspace: Option<&Arc<protocol::ContentWorkspace>>,
) -> ChatResult<()> {
    let result = match workspace {
        Some(workspace) => {
            persistence
                .append_owned(prepared_item.item(), workspace)
                .await
        }
        None => persistence.append(prepared_item.item()).await,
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

#[allow(clippy::too_many_arguments)]
async fn replace(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &TokenLedger,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
    rewind_pause: &Option<RewindPause>,
    history_epoch: &mut u64,
    notices: &NoticeBook,
    next_prompt_index: u64,
    next: HistoryItems,
    precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
    admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
    commit: Option<crate::commands::WaitingCommit>,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let rewrite = persistence
        .rewrite_guarded(&next, precondition, admit, commit)
        .await;
    match recover_committed_rewrite(persistence, rewrite, failed).await {
        Ok(true) => {
            *items = next;
            *history_epoch = history_epoch.saturating_add(1);
            let _ = persist_meta(
                persistence,
                items,
                ledger,
                next_prompt_index,
                meta_dirty,
                *history_epoch,
                notices,
            );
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
) -> ChatResult<ChatRequest> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let repaired = items.repair(0)?;
    if repaired > 0 {
        let rewrite = persistence.rewrite(items).await;
        recover_committed_rewrite(persistence, rewrite, failed).await?;
    }
    let request = protocol::RequestBuilder::copy_model_context(
        items,
        &boundary.applicable_indexes(items, history_epoch),
        provider_scope,
        tools,
        &extension_context,
        persistence.session_path(),
        items.budget(),
    )
    .map_err(|_| ChatError::ContentBudgetExceeded)?
    .freeze();
    ledger.invalidate_if_generation_changed(extension_generation(&extension_context));
    Ok(ChatRequest {
        request,
        ledger: ledger.clone(),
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
fn record_usage(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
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
    let filtered = crate::model_context::omit_excluded_turns(items, &indexes);
    ledger.record_usage(
        &usage,
        estimate_items_tokens_with_extension_context(&filtered, extension_context),
        items.len() as u64,
    );
    let _ = persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_dirty,
        history_epoch,
        notices,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reseed_after_compaction(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
    extension_context: &str,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    ledger.reseed_after_compaction(
        estimate_items_tokens_with_extension_context(items, extension_context),
        items.len() as u64,
    );
    ledger.authoritative_notice_seq = max_notice_seq(items);
    let _ = persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_dirty,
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
    meta_dirty: &mut bool,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
) -> ChatResult<()> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    *ledger = TokenLedger::reseeded_for_items(items);
    let _ = persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_dirty,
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
    meta_dirty: &mut bool,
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
        meta_dirty,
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

#[allow(clippy::too_many_arguments)]
async fn prepare_rewind(
    persistence: &mut ChatPersistence,
    items: &HistoryItems,
    ledger: &TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    rewind_pause: &mut Option<RewindPause>,
    history_epoch: u64,
    notices: &NoticeBook,
    new_items: Vec<ConversationItem>,
    new_ledger: TokenLedger,
    txn_id: String,
) -> ChatResult<RewindPrepareInfo> {
    snapshot(failed, || ())?;
    rewind_blocked(rewind_pause)?;
    let Some(path) = persistence.session_path().map(PathBuf::from) else {
        return Err(ChatError::PersistenceFailed(
            "cannot rewind an injected append-only writer".into(),
        ));
    };
    let new_items = HistoryItems::adopt(new_items, items.budget())?;
    crate::lease::pause_if_armed(&path, crate::lease::WriterPause::Rewind).await;
    persistence.flush_sync().await?;
    let conversation_tmp = sidecar_suffix(&path, &format!(".rewind-{txn_id}.tmp"));
    let ChatPersistence::File {
        writer,
        skipped_raw_lines,
        ..
    } = persistence
    else {
        unreachable!("validated file-backed rewind");
    };
    writer.verify_raw_tail(&path, writer.raw_tail())?;
    let rewritten_tail = persist::write_jsonl_file_keeping_raw_with_tail(
        &conversation_tmp,
        &new_items,
        skipped_raw_lines,
        writer.raw_tail().map(|span| (&*writer, span)),
    )
    .await?;
    let meta_tmp = sidecar_suffix(
        &crate::usage::meta_path_for(&path),
        &format!(".rewind-{txn_id}.tmp"),
    );
    let meta = SessionMeta::new(
        next_prompt_index,
        new_items.len() as u64,
        new_ledger.clone(),
    )
    .with_notice_state(
        history_epoch.saturating_add(1),
        notices.high_water,
        notices.receipts.clone(),
    );
    crate::usage::write_meta_file(&meta_tmp, &meta).map_err(ChatError::from)?;
    let history_tmp = sidecar_suffix(
        &persist::rewind_history_path(&path),
        &format!(".rewind-{txn_id}.tmp"),
    );
    persist::write_jsonl_file(&history_tmp, &new_items).await?;
    *rewind_pause = Some(RewindPause {
        txn_id,
        conversation_tmp: conversation_tmp.clone(),
        meta_tmp: meta_tmp.clone(),
        history_tmp: history_tmp.clone(),
        new_items,
        new_ledger,
        malformed_tail: rewritten_tail,
    });
    let _ = items;
    let _ = ledger;
    Ok(RewindPrepareInfo {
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
        prepend_record_separator,
        ..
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
    if let Err(error) = tokio::fs::rename(&pause.conversation_tmp, &session_path).await {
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
            *format = persist::PersistenceFormat::from_schema_version(
                persist::jsonl_header_for_items(&pause.new_items),
            );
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
    *items = pause.new_items;
    *ledger = pause.new_ledger;
    *history_epoch = history_epoch.saturating_add(1);
    *rewind_history = archive;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn restore_after_rewind_rollback(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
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
    let loaded = match HistoryItems::adopt(transcript.items, items.budget()) {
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
        prepend_record_separator,
        skipped_raw_lines,
        ..
    } = persistence
    else {
        unreachable!("the restored writer is file-backed");
    };
    *format = persist::PersistenceFormat::from_schema_version(transcript.version);
    *prepend_record_separator =
        transcript.separate_next_record || transcript.malformed_tail.is_some();
    *skipped_raw_lines = transcript.skipped_raw_lines;
    *items = loaded;
    *ledger = ledger_from_disk(&session_path, items);
    if let Ok(Some(meta)) = read_meta(&meta_path_for(&session_path)) {
        let (book, invalidate) = crate::usage::reconcile_notice_book(&meta, items);
        *notices = book;
        *history_epoch = meta.history_epoch;
        if invalidate {
            ledger.authoritative_total = None;
            ledger.authoritative_notice_seq = 0;
        }
    }
    let jsonl_next = crate::rewind::next_index_from_items(items);
    *next_prompt_index = (*next_prompt_index).max(jsonl_next).max(1);
    *failed = None;
    Ok(())
}

fn ledger_from_disk(path: &std::path::Path, items: &[ConversationItem]) -> TokenLedger {
    match read_meta(&meta_path_for(path)) {
        Ok(Some(meta)) if meta.schema_version == persist::META_SCHEMA_VERSION => {
            let mut restored = meta.usage;
            let boundary = crate::model_context::ModelContextBoundary::load(path);
            let indexes = boundary.applicable_indexes(items, meta.history_epoch);
            restored.restore_against_items_excluding(items, &indexes);
            restored
        }
        _ => TokenLedger::reseeded_for_items(items),
    }
}

async fn abort_rewind(rewind_pause: &mut Option<RewindPause>, txn_id: String) -> ChatResult<()> {
    let Some(pause) = rewind_pause.take() else {
        return Ok(());
    };
    if pause.txn_id != txn_id && !txn_id.is_empty() {
        *rewind_pause = Some(pause);
        return Err(ChatError::PersistenceFailed(
            "rewind transaction id mismatch".into(),
        ));
    }
    let _ = tokio::fs::remove_file(&pause.conversation_tmp).await;
    let _ = tokio::fs::remove_file(&pause.meta_tmp).await;
    let _ = tokio::fs::remove_file(&pause.history_tmp).await;
    Ok(())
}

fn sidecar_suffix(path: &std::path::Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn persist_meta(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &TokenLedger,
    next_prompt_index: u64,
    meta_dirty: &mut bool,
    history_epoch: u64,
    notices: &NoticeBook,
) -> std::io::Result<()> {
    let Some(path) = persistence.session_path() else {
        return Ok(());
    };
    let meta = SessionMeta::new(next_prompt_index, items.len() as u64, ledger.clone())
        .with_notice_state(history_epoch, notices.high_water, notices.receipts.clone());
    match write_meta_atomic(&meta_path_for(path), &meta) {
        Ok(()) => {
            *meta_dirty = false;
            Ok(())
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                already_dirty = *meta_dirty,
                "failed to persist session meta sidecar"
            );
            *meta_dirty = true;
            Err(error)
        }
    }
}

fn max_notice_seq(items: &[ConversationItem]) -> u64 {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::SubagentNotice(notice) => Some(notice.notice_seq),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn uncovered_notice_tokens(items: &[ConversationItem], covered_seq: u64) -> u64 {
    let mut total = 0u64;
    for item in items {
        let ConversationItem::SubagentNotice(notice) = item else {
            continue;
        };
        if notice.notice_seq > covered_seq {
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
                ConversationItem::SubagentNotice(_)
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
            ConversationItem::SubagentNotice(_)
                | ConversationItem::Route(_)
                | ConversationItem::SessionMeta(_)
        )
    })
}

fn merge_compact_candidate(
    snapshot: &[ConversationItem],
    mut candidate: Vec<ConversationItem>,
    live: &[ConversationItem],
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
        if let ConversationItem::SubagentNotice(notice) = item {
            seen_seq.insert(notice.notice_seq);
        }
    }
    for item in suffix {
        if let ConversationItem::SubagentNotice(notice) = item {
            if seen_seq.insert(notice.notice_seq) {
                candidate.push(item.clone());
            }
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

fn snapshot_for_compact(
    items: &HistoryItems,
    failed: &Option<String>,
    rewind_pause: &Option<RewindPause>,
    history_epoch: u64,
    notice_seq: u64,
    compact_revision: &mut u64,
) -> ChatResult<CompactSnapshot> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let snapshot_items = items.snapshot()?;
    *compact_revision = compact_revision.saturating_add(1);
    Ok(CompactSnapshot {
        revision: *compact_revision,
        history_epoch,
        items: snapshot_items,
        notice_seq,
    })
}

#[allow(clippy::too_many_arguments)]
async fn append_subagent_notice(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
    rewind_pause: &Option<RewindPause>,
    notices: &mut NoticeBook,
    next_prompt_index: u64,
    history_epoch: u64,
    payload: protocol::SubagentNoticePayload,
) -> ChatResult<SubagentNoticeReceipt> {
    let protocol::SubagentNoticePayload {
        draft,
        content,
        workspace,
    } = payload;
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    let key = notice_key(&draft.agent_id, &draft.submission_id);
    if let Some(notice_seq) = notices.receipts.get(&key).copied() {
        return Ok(SubagentNoticeReceipt { notice_seq });
    }
    let notice_seq = notices.high_water.saturating_add(1);
    let submission_id = draft.submission_id;
    let item = ConversationItem::SubagentNotice(SubagentNoticeItem {
        notice_seq,
        agent_id: draft.agent_id,
        status: draft.status,
        submission_id,
        message: draft.message,
        result_truncated: draft.result_truncated,
    });
    if let Some(content) = content {
        let workspace = workspace.as_ref().ok_or(ChatError::ContentBudgetExceeded)?;
        let prepared = items.prepare_owned_item(item, content, workspace)?;
        append_prepared_item(
            persistence,
            items,
            ledger,
            failed,
            prepared,
            Some(workspace),
        )
        .await?;
    } else {
        push(persistence, items, ledger, failed, rewind_pause, item).await?;
    }
    notices.high_water = notice_seq;
    notices.receipts.insert(key, notice_seq);
    persist_meta(
        persistence,
        items,
        ledger,
        next_prompt_index,
        meta_dirty,
        history_epoch,
        notices,
    )?;
    Ok(SubagentNoticeReceipt { notice_seq })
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
    meta_dirty: &mut bool,
    rewind_pause: &Option<RewindPause>,
    next_prompt_index: u64,
    history_epoch: u64,
    notices: &NoticeBook,
    boundary: &crate::model_context::ModelContextBoundary,
    anchor: RequestAnchor,
    response_items: Vec<ConversationItem>,
    usage: TokenUsage,
    extension_context: &str,
) -> ChatResult<u64> {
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
    let previous_items = items.try_clone()?;
    let previous_ledger = ledger.clone();
    let mut filtered_copy = None;
    if !response_items.is_empty() {
        let batch = HistoryItems::adopt_stamped(response_items, items.budget())?;
        if let Err(error) = persist::validate_jsonl_items(&batch) {
            return Err(commit_persistence_error(error));
        }
        let mut next = items.try_clone()?;
        next.try_extend(&batch)?;
        filtered_copy = Some(next.prepare_readonly_clone()?);
        let rewrite = persistence.rewrite(&next).await;
        match recover_committed_rewrite(persistence, rewrite, failed).await {
            Ok(true) => {
                for item in &batch {
                    if !is_provider_output_item(item) {
                        ledger.estimated_since_model = ledger
                            .estimated_since_model
                            .saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
                    }
                }
                *items = next;
            }
            Ok(false) => {}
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
        let filtered = items.filtered_prepaid(&indexes, permit)?;
        ledger.record_usage(
            &usage,
            estimate_items_tokens_with_extension_context(&filtered, extension_context),
            items.len() as u64,
        );
        ledger.authoritative_notice_seq = anchor.notice_seq;
        ledger.estimated_since_model = delta;
        if let Err(error) = persist_meta(
            persistence,
            items,
            ledger,
            next_prompt_index,
            meta_dirty,
            history_epoch,
            notices,
        ) {
            if failed.is_none() {
                let rollback = persistence.rewrite(&previous_items).await;
                match recover_committed_rewrite(persistence, rollback, failed).await {
                    Ok(true) => {
                        *items = previous_items;
                        *ledger = previous_ledger;
                        if failed.is_none() {
                            *failed = None;
                        }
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
    Ok(next_ordinal)
}

fn compaction_receipt(epoch: u64, items: crate::HistorySnapshot) -> CommittedCompaction {
    let retained_summary = retained_compaction_summary(&items);
    CommittedCompaction {
        epoch,
        retained_summary,
        items,
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_compact(
    persistence: &mut ChatPersistence,
    items: &mut HistoryItems,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
    rewind_pause: &Option<RewindPause>,
    history_epoch: &mut u64,
    notices: &NoticeBook,
    next_prompt_index: u64,
    extension_context: &str,
    snapshot_value: CompactSnapshot,
    candidate: Vec<ConversationItem>,
    budget: CompactCommitBudget,
) -> ChatResult<CommittedCompaction> {
    rewind_blocked(rewind_pause)?;
    snapshot(failed, || ())?;
    if snapshot_value.history_epoch != *history_epoch
        || !live_matches_snapshot(&snapshot_value.items, items)
    {
        return Err(ChatError::ConcurrentMutation);
    }
    let merged = merge_compact_candidate(&snapshot_value.items, candidate, items);
    if (budget.estimate)(&merged) > budget.context_window {
        return Err(ChatError::SizeExceeded);
    }
    let next = HistoryItems::copy_slice(&merged, items.budget())?;
    // Both possible return allocations and their claims are admitted before
    // the first rewrite. The confirmed branch only moves its prepared result.
    let committed_receipt = compaction_receipt(history_epoch.saturating_add(1), next.snapshot()?);
    let unchanged_receipt = compaction_receipt(*history_epoch, items.snapshot()?);
    let rewrite = persistence.rewrite(&merged).await;
    match recover_committed_rewrite(persistence, rewrite, failed).await {
        Ok(true) => {
            *items = next;
            *history_epoch = history_epoch.saturating_add(1);
            ledger.reseed_after_compaction(
                estimate_items_tokens_with_extension_context(&merged, extension_context),
                merged.len() as u64,
            );
            ledger.authoritative_notice_seq = max_notice_seq(&merged);
            let _ = persist_meta(
                persistence,
                items,
                ledger,
                next_prompt_index,
                meta_dirty,
                *history_epoch,
                notices,
            );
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
}
