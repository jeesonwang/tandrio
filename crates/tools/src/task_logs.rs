#[path = "handoff_journal.rs"]
mod handoff;
use crate::TransferError;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::process_group::group_is_gone;
use crate::tasks::{LogAvailability, TaskPhase, TaskRecordSnapshot, TerminationReason};

pub const MAX_LOG_PAGE_BYTES: usize = 64 * 1024;
pub const DEFAULT_SAFE_LOG_PAGE_BYTES: usize = 8_192;
pub const DEFAULT_TASK_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_SESSION_LIMIT_BYTES: u64 = 256 * 1024 * 1024;
/// Retain more history than the live registry so recently retired tasks
/// remain queryable. Foreground spills have an independent window.
pub const MAX_DELIVERED_HISTORY: usize = 256;
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 1024;

const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

#[derive(Debug, Clone)]
pub struct TaskLogConfig {
    pub task_limit_bytes: u64,
    pub session_limit_bytes: u64,
    pub writer_queue_capacity: usize,
}

impl Default for TaskLogConfig {
    fn default() -> Self {
        Self {
            task_limit_bytes: DEFAULT_TASK_LIMIT_BYTES,
            session_limit_bytes: DEFAULT_SESSION_LIMIT_BYTES,
            writer_queue_capacity: DEFAULT_WRITER_QUEUE_CAPACITY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLogPage {
    pub task_id: String,
    pub offset: u64,
    pub next_offset: u64,
    pub total_log_bytes: u64,
    pub total_stream_bytes: u64,
    pub content: String,
    pub eof: bool,
    pub completed: bool,
    pub log_availability: LogAvailability,
    pub integrity_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLogRawPage {
    pub page: TaskLogPage,
    pub raw_buf: Vec<u8>,
    pub file_len: u64,
}

pub fn decode_log_prefix(buf: &[u8], allow_terminal_lossy_tail: bool) -> (String, usize, bool) {
    let mut cursor = 0usize;
    let mut content = String::new();
    let mut had_lossy = false;
    while cursor < buf.len() {
        match std::str::from_utf8(&buf[cursor..]) {
            Ok(valid) => {
                content.push_str(valid);
                cursor = buf.len();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    let valid = std::str::from_utf8(&buf[cursor..cursor + valid_up_to])
                        .expect("validated utf8 prefix");
                    content.push_str(valid);
                    cursor += valid_up_to;
                }
                match err.error_len() {
                    Some(bad_len) => {
                        content.push('\u{FFFD}');
                        had_lossy = true;
                        cursor += bad_len;
                    }
                    None => {
                        if allow_terminal_lossy_tail {
                            content.push('\u{FFFD}');
                            had_lossy = true;
                            cursor = buf.len();
                        }
                        break;
                    }
                }
            }
        }
    }
    (content, cursor, had_lossy)
}

pub fn first_decodable_unit_len(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    match std::str::from_utf8(buf) {
        Ok(valid) => valid
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(buf.len()),
        Err(err) => {
            if err.valid_up_to() > 0 {
                let valid =
                    std::str::from_utf8(&buf[..err.valid_up_to()]).expect("validated utf8 prefix");
                valid
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(err.valid_up_to())
            } else if let Some(bad_len) = err.error_len() {
                bad_len
            } else {
                buf.len()
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TaskLogError {
    #[error("Task {0} not found in this session")]
    NotFound(String),
    #[error("Task log unavailable")]
    Unavailable,
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

pub fn task_dir_for(session_path: &Path) -> PathBuf {
    let file_name = session_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    session_path.with_file_name(format!("{file_name}.tasks"))
}

pub fn tasks_meta_path_for(session_path: &Path) -> PathBuf {
    task_dir_for(session_path).join("tasks.meta.json")
}

fn is_utf8_char_boundary(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 || idx >= bytes.len() {
        return true;
    }
    (bytes[idx] & 0b1100_0000) != 0b1000_0000
}

fn sanitize_task_id(id: &str) -> Option<String> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        None
    } else {
        Some(id.to_string())
    }
}

fn log_file_path(sidecar_dir: &Path, task_id: &str) -> Option<PathBuf> {
    sanitize_task_id(task_id).map(|safe_id| sidecar_dir.join(format!("{safe_id}.log")))
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(DIR_MODE);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "sidecar path is symlink or not a dir",
                ));
            }
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(DIR_MODE))?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn open_log_file_append(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(not(unix))]
fn open_log_file_append(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

#[cfg(unix)]
fn open_log_file_read(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(not(unix))]
fn open_log_file_read(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().read(true).open(path)
}

#[cfg(unix)]
fn write_atomic_private(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    let tmp_name = format!(
        ".tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("meta"),
        uuid::Uuid::now_v7()
    );
    let tmp_path = parent.join(tmp_name);

    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)?;

    file.write_all(content)?;
    file.sync_all()?;
    drop(file);

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_atomic_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    let tmp_name = format!(
        ".tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("meta"),
        uuid::Uuid::now_v7()
    );
    let tmp_path = parent.join(tmp_name);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

pub fn remove_task_sidecar_dir(session_path: &Path) -> io::Result<()> {
    let dir = task_dir_for(session_path);
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return std::fs::remove_file(&dir);
    }
    if !meta.is_dir() {
        return std::fs::remove_file(&dir);
    }

    remove_dir_contents_safely(&dir)?;
    std::fs::remove_dir(&dir)
}

fn remove_dir_contents_safely(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || meta.is_file() {
            std::fs::remove_file(&path)?;
        } else if meta.is_dir() {
            remove_dir_contents_safely(&path)?;
            std::fs::remove_dir(&path)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedTasksMeta {
    pub tasks: Vec<TaskRecordSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum PersistedTasksFormat {
    Wrapped {
        tasks: Vec<TaskRecordSnapshot>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        local_groups: HashMap<String, i32>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        transfers: HashMap<String, TransferStamp>,
    },
    // Legacy maps have no insertion order. Break timestamp ties consistently
    // across independent list, read and reopen calls.
    Map(std::collections::BTreeMap<String, TaskRecordSnapshot>),
    List(Vec<TaskRecordSnapshot>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TransferStamp {
    commit_id: String,
    receiver: String,
    origin: crate::TaskOriginRef,
}

enum WriterMsg {
    Write {
        task_id: String,
        data: Vec<u8>,
    },
    RenameLog {
        from_id: String,
        to_id: String,
    },
    CloseAndUnlink {
        task_id: String,
        reserved_bytes: u64,
    },
    RetireLogs(Vec<(String, u64)>),
    SyncMeta {
        content: Vec<u8>,
        ack: oneshot::Sender<io::Result<()>>,
    },
    Flush {
        ack: oneshot::Sender<io::Result<()>>,
    },
    FlushAndStop {
        ack: oneshot::Sender<()>,
    },
}

#[derive(Debug, Clone)]
struct TaskEntry {
    transfer: Option<TransferStamp>,
    _task_id: String,
    local_group: Option<i32>,
    snapshot: Option<TaskRecordSnapshot>,
    foreground: bool,
    finished_at_ms: Option<u64>,
    total_log_bytes: u64,
    total_stream_bytes: u64,
    log_availability: LogAvailability,
    delivered: bool,
    recovering: bool,
    protected: bool,
    waiters: Option<Arc<std::sync::atomic::AtomicUsize>>,
    terminal: bool,
    termination_reason: Option<TerminationReason>,
    writer_stopped: bool,
}

impl TaskEntry {
    fn evictable(&self) -> bool {
        self.terminal
            && self.delivered
            && !self.recovering
            && !self.protected
            && self
                .waiters
                .as_ref()
                .is_none_or(|w| w.load(Ordering::Acquire) == 0)
    }
    fn new(task_id: &str, snapshot: Option<TaskRecordSnapshot>) -> Self {
        let delivered = snapshot.as_ref().is_some_and(|s| !s.needs_model_delivery);
        let finished_at_ms = snapshot.as_ref().and_then(|s| s.finished_at_ms);
        let (log_avail, terminal, term_reason) = if let Some(ref s) = snapshot {
            (
                s.log_availability.clone(),
                s.phase == TaskPhase::Terminal,
                s.termination.clone(),
            )
        } else {
            (LogAvailability::Available, false, None)
        };
        Self {
            recovering: false,
            protected: snapshot.as_ref().is_some_and(|s| s.origin_branch_active),
            waiters: None,
            transfer: None,
            _task_id: task_id.to_string(),
            local_group: None,
            snapshot,
            foreground: false,
            finished_at_ms,
            total_log_bytes: 0,
            total_stream_bytes: 0,
            log_availability: log_avail,
            delivered,
            terminal,
            termination_reason: term_reason,
            writer_stopped: false,
        }
    }
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// Preserve insertion order for equal timestamps, including across restart.
fn expired_ids<'a>(entries: impl Iterator<Item = (&'a String, Option<u64>, bool)>) -> Vec<String> {
    let mut finished: Vec<_> = entries.collect();
    finished.sort_by_key(|(_, time, _)| *time);
    let mut counts = [0, 0];
    finished
        .into_iter()
        .rev()
        .filter_map(|(id, _, foreground)| {
            let count = &mut counts[usize::from(foreground)];
            *count += 1;
            (*count > MAX_DELIVERED_HISTORY).then(|| id.clone())
        })
        .collect()
}

#[derive(Default)]
struct Ledger {
    pending: Vec<handoff::Pending>,
    // Charged until the FIFO accepts the deletion. Failed unlinks return here.
    pending_unlinks: Vec<(String, u64)>,
    tasks: HashMap<String, TaskEntry>,
    order: Vec<String>,
}

enum WriterTaskHandle {
    Tokio(tokio::task::JoinHandle<()>),
    Thread(std::thread::JoinHandle<()>),
}

enum StoreBackend {
    InMemory,
    Persistent {
        session_path: PathBuf,
        sidecar_dir: PathBuf,
        writer_tx: mpsc::Sender<WriterMsg>,
        writer_handle: Mutex<Option<WriterTaskHandle>>,
        simulate_slow: Arc<AtomicBool>,
        simulate_write_error: Arc<AtomicBool>,
    },
}

pub struct TaskLogStore {
    transfer_lock: Arc<tokio::sync::Mutex<()>>,
    config: TaskLogConfig,
    backend: StoreBackend,
    ledger: Arc<Mutex<Ledger>>,
    session_used: Arc<AtomicU64>,
    meta_sync_lock: tokio::sync::Mutex<()>,
    metadata_error: AtomicBool,
    append_lock: Mutex<()>,
    recovery_pending: AtomicBool,
    recovered_ids: Vec<String>,
}

/// File preparation runs on the worker before the actor takes its close locks.
/// The receiver cannot read the file until its ledger entry is published.
pub(crate) struct PreparedLogs {
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    journal: Option<(handoff::Pending, handoff::Pending)>,
    links: Vec<(PathBuf, PathBuf)>,
    lengths: Vec<(String, u64)>,
    committed: bool,
}

impl PreparedLogs {
    pub(crate) fn publisher(&self) -> impl FnOnce() -> io::Result<()> + Send + 'static {
        let decision = self.journal.as_ref().map(|(journal, _)| journal.clone());
        move || {
            if let Some(journal) = decision {
                journal.publish()
            } else {
                Ok(())
            }
        }
    }
}

impl Drop for PreparedLogs {
    fn drop(&mut self) {
        if self.links.is_empty() {
            return;
        }
        let committed = self.committed;
        let links = std::mem::take(&mut self.links);
        let guard = self.guard.take();
        let journal = self.journal.take();
        let cleanup = move || {
            let _guard = guard;
            if !committed {
                if let Some((a, b)) = journal {
                    let _ = std::fs::remove_file(a.path);
                    let _ = std::fs::remove_file(b.path);
                }
            }
            for (src, dst) in links {
                let _ = std::fs::remove_file(if committed { src } else { dst });
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

impl TaskLogStore {
    pub(crate) async fn prepare_transfer(
        self: &Arc<Self>,
        target: &Arc<Self>,
        ids: &[String],
        commit_id: &str,
        owner: &str,
    ) -> io::Result<PreparedLogs> {
        let mut decision = handoff::Decision {
            owner: owner.into(),
            commit_id: commit_id.into(),
            entries: vec![],
        };
        let mut prep = PreparedLogs {
            guard: Some(target.transfer_lock.clone().lock_owned().await),
            journal: None,
            links: vec![],
            lengths: vec![],
            committed: false,
        };
        if Arc::ptr_eq(self, target) || self.is_persistent() != target.is_persistent() {
            return Err(io::Error::other("incompatible task logs"));
        }
        {
            let ledger = self.ledger.lock().unwrap();
            for id in ids {
                let entry = ledger
                    .tasks
                    .get(id)
                    .ok_or_else(|| io::Error::other("missing log"))?;
                let mut snapshot = entry
                    .snapshot
                    .clone()
                    .ok_or_else(|| io::Error::other("missing transfer origin"))?;
                snapshot.output_bytes = entry.total_stream_bytes;
                decision.entries.push(snapshot);
                prep.lengths.push((id.clone(), entry.total_stream_bytes));
            }
        }
        if !self.is_persistent() {
            return Ok(prep);
        }
        self.flush().await?;
        target.flush().await?;
        let source = self.clone();
        let target = target.clone();
        tokio::task::spawn_blocking(move || {
            for (id, _) in &prep.lengths {
                let src = source
                    .log_path_for(id)
                    .ok_or_else(|| io::Error::other("invalid source log"))?;
                let dst = target
                    .log_path_for(id)
                    .ok_or_else(|| io::Error::other("invalid receiver log"))?;
                if !open_log_file_append(&src)?.metadata()?.is_file() {
                    return Err(io::Error::other("invalid source log"));
                }
                std::fs::hard_link(&src, &dst)?;
                prep.links.push((src, dst));
            }
            let (src, dst) = prep
                .links
                .first()
                .ok_or_else(|| io::Error::other("empty transfer"))?;
            prep.journal = Some(decision.prepare(src.parent().unwrap(), dst.parent().unwrap())?);
            Ok(prep)
        })
        .await?
    }

    // Registry locks exclude output publishers. A changed length means there
    // may be more writes queued on the old FIFO, so reject the stale cut.
    pub(crate) fn transfer_logs(
        &self,
        target: &Self,
        prepared: &mut PreparedLogs,
        owner: &str,
        commit_id: &str,
        freeze: impl FnOnce() -> bool,
    ) -> Result<(), TransferError> {
        let mut src = self.ledger.lock().unwrap();
        let mut dst = target.ledger.lock().unwrap();
        let mut bytes = 0u64;
        for (id, version) in &prepared.lengths {
            let Some(entry) = src.tasks.get(id) else {
                return Err(TransferError::Storage);
            };
            if entry.terminal {
                return Err(TransferError::Changed);
            }
            if entry.total_stream_bytes != *version {
                // The source writer has uncommitted bytes for this item. The
                // other tasks in the same submission have independent logs.
                return Err(TransferError::LogAdvanced);
            }
            if dst.tasks.contains_key(id) || entry.total_log_bytes > target.config.task_limit_bytes
            {
                return Err(TransferError::Storage);
            }
            bytes = bytes.saturating_add(entry.total_log_bytes);
        }
        if bytes
            > target
                .config
                .session_limit_bytes
                .saturating_sub(target.session_used.load(Ordering::Acquire))
        {
            return Err(TransferError::Storage);
        }
        if !freeze() {
            return Err(TransferError::Changed);
        }
        if let Some((a, b)) = &prepared.journal {
            src.pending.push(a.clone());
            dst.pending.push(b.clone());
        }
        for (id, _) in &prepared.lengths {
            let mut entry = src.tasks.remove(id).unwrap();
            if let Some(snapshot) = entry.snapshot.as_mut() {
                snapshot.owner_session_id = Some(owner.to_owned());
                snapshot.owner_agent_path = None;
                entry.transfer = snapshot.provenance.clone().map(|origin| TransferStamp {
                    commit_id: commit_id.into(),
                    receiver: owner.into(),
                    origin,
                });
            }
            src.order.retain(|other| other != id);
            dst.order.push(id.clone());
            dst.tasks.insert(id.clone(), entry);
        }
        self.session_used.fetch_sub(bytes, Ordering::AcqRel);
        target.session_used.fetch_add(bytes, Ordering::AcqRel);
        prepared.committed = true;
        Ok(())
    }

    pub fn new_persistent(
        session_path: impl Into<PathBuf>,
        config: TaskLogConfig,
    ) -> io::Result<Self> {
        let session_path = session_path.into();
        let sidecar_dir = task_dir_for(&session_path);
        create_private_dir(&sidecar_dir)?;
        let mut transfers = HashMap::new();
        let mut pending = vec![];
        let recovered = Self::load_persisted_tasks(&session_path, &mut transfers, &mut pending)?;

        let (writer_tx, mut writer_rx) =
            mpsc::channel::<WriterMsg>(config.writer_queue_capacity.max(1));
        let simulate_slow = Arc::new(AtomicBool::new(false));
        let simulate_slow_worker = simulate_slow.clone();
        let simulate_write_error = Arc::new(AtomicBool::new(false));
        let simulate_write_error_worker = simulate_write_error.clone();
        let sidecar_dir_worker = sidecar_dir.clone();
        let session_path_worker = session_path.clone();

        let mut restored = Ledger {
            pending,
            ..Default::default()
        };
        let mut restored_bytes = 0u64;
        for snapshot in recovered {
            let id = snapshot.id.clone();
            let total_stream_bytes = snapshot.output_bytes;
            let delivered = !snapshot.needs_model_delivery;
            let mut entry = TaskEntry::new(&id, Some(snapshot));
            entry.transfer = transfers.remove(&id);
            let file = log_file_path(&sidecar_dir, &id)
                .and_then(|path| std::fs::symlink_metadata(path).ok())
                .filter(|meta| meta.is_file() && !meta.file_type().is_symlink());
            if file.is_none()
                && total_stream_bytes > 0
                && entry.log_availability == LogAvailability::Available
            {
                entry.log_availability = LogAvailability::Incomplete("missing_log".into());
            }
            let bytes = file.map(|meta| meta.len()).unwrap_or(0);
            entry.total_log_bytes = bytes;
            entry.total_stream_bytes = total_stream_bytes.max(bytes);
            entry.recovering = true;
            entry.delivered = delivered;
            restored_bytes = restored_bytes.saturating_add(bytes);
            restored.order.push(id.clone());
            restored.tasks.insert(id, entry);
        }
        let background_count = restored.order.len();
        // Orphan logs can exist after a crash between log and metadata writes.
        // Retain them but include their actual size in the session quota.
        for item in std::fs::read_dir(&sidecar_dir)? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(id) = name.strip_suffix(".log") else {
                continue;
            };
            if restored.tasks.contains_key(id) {
                continue;
            }
            let meta = std::fs::symlink_metadata(item.path())?;
            if meta.is_file() && !meta.file_type().is_symlink() {
                let len = meta.len();
                restored_bytes = restored_bytes.saturating_add(len);
                if id.starts_with("fg-") {
                    let finished = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let mut entry = TaskEntry::new(id, None);
                    entry.foreground = true;
                    entry.finished_at_ms = Some(finished);
                    entry.total_log_bytes = len;
                    entry.total_stream_bytes = len;
                    entry.delivered = true;
                    entry.terminal = true;
                    entry.writer_stopped = true;
                    restored.order.push(id.to_string());
                    restored.tasks.insert(id.to_string(), entry);
                }
            }
        }
        restored.order[background_count..].sort_by_key(|id| restored.tasks[id].finished_at_ms);
        let ledger = Arc::new(Mutex::new(restored));
        let session_used = Arc::new(AtomicU64::new(restored_bytes));

        let ledger_worker = ledger.clone();
        let session_used_worker = session_used.clone();
        let session_limit = config.session_limit_bytes;

        let worker = async move {
            while let Some(msg) = writer_rx.recv().await {
                if simulate_slow_worker.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                match msg {
                    WriterMsg::Write { task_id, data } => {
                        {
                            let mut ledger = ledger_worker.lock().unwrap();
                            if let Some(task) = ledger.tasks.get_mut(&task_id) {
                                if session_used_worker.load(Ordering::Acquire) > session_limit {
                                    task.writer_stopped = true;
                                    task.log_availability =
                                        LogAvailability::Incomplete("session_quota".into());
                                }
                                if matches!(&task.log_availability, LogAvailability::Incomplete(reason) if reason == "disk_write_error" || reason == "session_quota")
                                {
                                    task.total_log_bytes =
                                        task.total_log_bytes.saturating_sub(data.len() as u64);
                                    session_used_worker
                                        .fetch_sub(data.len() as u64, Ordering::AcqRel);
                                    continue;
                                }
                            }
                        }
                        if simulate_write_error_worker.load(Ordering::Acquire) {
                            let mut l = ledger_worker.lock().unwrap();
                            if let Some(task) = l.tasks.get_mut(&task_id) {
                                task.writer_stopped = true;
                                task.log_availability =
                                    LogAvailability::Incomplete("disk_write_error".to_string());
                                if let Some(ref mut snap) = task.snapshot {
                                    snap.log_availability =
                                        LogAvailability::Incomplete("disk_write_error".to_string());
                                }
                                session_used_worker.fetch_sub(data.len() as u64, Ordering::AcqRel);
                                task.total_log_bytes =
                                    task.total_log_bytes.saturating_sub(data.len() as u64);
                            }
                            continue;
                        }

                        // Open in append mode for this queued chunk only. File is
                        // unbuffered, and the FIFO flush barrier still waits for write_all.
                        let Some(path) = log_file_path(&sidecar_dir_worker, &task_id) else {
                            continue;
                        };
                        if open_log_file_append(&path)
                            .and_then(|mut f| f.write_all(&data))
                            .is_err()
                        {
                            let mut l = ledger_worker.lock().unwrap();
                            if let Some(task) = l.tasks.get_mut(&task_id) {
                                task.writer_stopped = true;
                                task.log_availability =
                                    LogAvailability::Incomplete("disk_write_error".to_string());
                                if let Some(ref mut snap) = task.snapshot {
                                    snap.log_availability =
                                        LogAvailability::Incomplete("disk_write_error".to_string());
                                }
                                session_used_worker.fetch_sub(data.len() as u64, Ordering::AcqRel);
                                task.total_log_bytes =
                                    task.total_log_bytes.saturating_sub(data.len() as u64);
                            }
                        }
                    }
                    WriterMsg::RenameLog { from_id, to_id } => {
                        if let (Some(from_path), Some(to_path)) = (
                            log_file_path(&sidecar_dir_worker, &from_id),
                            log_file_path(&sidecar_dir_worker, &to_id),
                        ) {
                            if let Err(err) = std::fs::rename(&from_path, &to_path) {
                                if err.kind() != io::ErrorKind::NotFound {
                                    let mut l = ledger_worker.lock().unwrap();
                                    if let Some(task) = l.tasks.get_mut(&to_id) {
                                        task.writer_stopped = true;
                                        task.log_availability = LogAvailability::Incomplete(
                                            "disk_write_error".to_string(),
                                        );
                                        if let Some(ref mut snap) = task.snapshot {
                                            snap.log_availability = LogAvailability::Incomplete(
                                                "disk_write_error".to_string(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    WriterMsg::CloseAndUnlink {
                        task_id,
                        reserved_bytes,
                    } => {
                        if let Some(path) = log_file_path(&sidecar_dir_worker, &task_id) {
                            if let Err(error) = std::fs::remove_file(path) {
                                if error.kind() != io::ErrorKind::NotFound {
                                    let mut ledger = ledger_worker.lock().unwrap();
                                    if let Some(task) = ledger.tasks.get_mut(&task_id) {
                                        task.total_log_bytes = reserved_bytes;
                                        task.log_availability =
                                            LogAvailability::Incomplete("eviction_failed".into());
                                    } else {
                                        ledger.pending_unlinks.push((task_id, reserved_bytes));
                                    }
                                    session_used_worker.fetch_add(reserved_bytes, Ordering::AcqRel);
                                }
                            }
                        }
                    }
                    WriterMsg::RetireLogs(logs) => {
                        for (id, bytes) in logs {
                            let Some(path) = log_file_path(&sidecar_dir_worker, &id) else {
                                continue;
                            };
                            match std::fs::remove_file(path) {
                                Ok(()) => {}
                                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                                Err(e) => {
                                    tracing::warn!(%id, %e, "could not remove retired task log");
                                    let mut ledger = ledger_worker.lock().unwrap();
                                    session_used_worker.fetch_add(bytes, Ordering::AcqRel);
                                    ledger.pending_unlinks.push((id, bytes));
                                }
                            }
                        }
                    }
                    WriterMsg::SyncMeta { content, ack } => {
                        let meta_path = tasks_meta_path_for(&session_path_worker);
                        let res = write_atomic_private(&meta_path, &content);
                        let _ = ack.send(res);
                    }
                    WriterMsg::Flush { ack } => {
                        let _ = ack.send(Ok(()));
                    }
                    WriterMsg::FlushAndStop { ack } => {
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        };

        let writer_handle = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            WriterTaskHandle::Tokio(handle.spawn(worker))
        } else {
            WriterTaskHandle::Thread(std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(worker);
                }
            }))
        };

        let mut store = Self {
            config,
            backend: StoreBackend::Persistent {
                session_path,
                sidecar_dir,
                writer_tx,
                writer_handle: Mutex::new(Some(writer_handle)),
                simulate_slow,
                simulate_write_error,
            },
            ledger,
            session_used,
            transfer_lock: Arc::default(),
            meta_sync_lock: tokio::sync::Mutex::new(()),
            metadata_error: AtomicBool::new(false),
            append_lock: Mutex::new(()),
            recovery_pending: AtomicBool::new(background_count > 0),
            recovered_ids: Vec::new(),
        };
        {
            let mut ledger = store.ledger.lock().unwrap();
            store.recovered_ids = ledger
                .order
                .iter()
                .filter(|id| !ledger.tasks[*id].foreground)
                .cloned()
                .collect();
            store.prune_history(&mut ledger);
        }
        Ok(store)
    }

    /// Only the owner of the committed history can release recovery protection.
    pub fn finish_recovery(&self, evictable: &std::collections::HashSet<String>) {
        let mut ledger = self.ledger.lock().unwrap();
        for id in &self.recovered_ids {
            if let Some(entry) = ledger.tasks.get_mut(id).filter(|e| e.recovering) {
                entry.recovering = false;
                entry.protected = !evictable.contains(id);
            }
        }
        self.prune_history(&mut ledger);
        self.recovery_pending.store(false, Ordering::Release);
    }

    pub(crate) fn recovery_pending(&self) -> bool {
        self.recovery_pending.load(Ordering::Acquire)
    }

    pub(crate) fn recovering(&self, id: &str) -> bool {
        if !self.recovery_pending() {
            return false;
        }
        self.ledger
            .lock()
            .unwrap()
            .tasks
            .get(id)
            .is_some_and(|e| e.recovering)
    }

    pub fn promote_recovered_background(&self, id: &str) {
        if let Some(snap) = self
            .ledger
            .lock()
            .unwrap()
            .tasks
            .get_mut(id)
            .filter(|e| e.recovering)
            .and_then(|e| e.snapshot.as_mut())
        {
            snap.origin = crate::TaskOrigin::Background;
        }
    }

    fn prune_history(&self, ledger: &mut Ledger) {
        if ledger.order.len() <= MAX_DELIVERED_HISTORY && ledger.pending_unlinks.is_empty() {
            return;
        }
        let permit = match &self.backend {
            StoreBackend::Persistent { writer_tx, .. } => writer_tx.try_reserve().ok(),
            StoreBackend::InMemory => None,
        };
        self.retire_history(ledger, permit);
    }

    // Flush and metadata snapshots must make progress even when the last
    // append filled the channel. Never wait for capacity with the ledger locked.
    async fn retirement_permit(&self) -> Option<mpsc::Permit<'_, WriterMsg>> {
        match &self.backend {
            StoreBackend::Persistent { writer_tx, .. } => writer_tx.reserve().await.ok(),
            StoreBackend::InMemory => None,
        }
    }

    fn retire_history(&self, ledger: &mut Ledger, permit: Option<mpsc::Permit<'_, WriterMsg>>) {
        if ledger.order.len() > MAX_DELIVERED_HISTORY {
            let expired = expired_ids(ledger.order.iter().filter_map(|id| {
                let entry = &ledger.tasks[id];
                entry
                    .evictable()
                    .then_some((id, entry.finished_at_ms, entry.foreground))
            }));
            for id in expired {
                let task = ledger.tasks.remove(&id).unwrap();
                if task.total_log_bytes > 0 {
                    ledger.pending_unlinks.push((id, task.total_log_bytes));
                }
            }
            ledger.order.retain(|id| ledger.tasks.contains_key(id));
        }
        if let Some(permit) = permit {
            if !ledger.pending_unlinks.is_empty() {
                // The reservation guarantees these unlinks precede writes
                // admitted against the reclaimed space, even on a slow disk.
                let logs = std::mem::take(&mut ledger.pending_unlinks);
                let bytes = logs.iter().map(|(_, bytes)| bytes).sum();
                self.session_used.fetch_sub(bytes, Ordering::AcqRel);
                permit.send(WriterMsg::RetireLogs(logs));
            }
        }
    }

    pub(crate) fn snapshot_ids(&self) -> Vec<String> {
        let ledger = self.ledger.lock().unwrap();
        ledger
            .order
            .iter()
            .filter(|id| ledger.tasks[*id].snapshot.is_some())
            .cloned()
            .collect()
    }

    pub fn in_memory(config: TaskLogConfig) -> Self {
        Self {
            config,
            backend: StoreBackend::InMemory,
            ledger: Arc::new(Mutex::new(Ledger::default())),
            recovery_pending: AtomicBool::new(false),
            session_used: Arc::new(AtomicU64::new(0)),
            transfer_lock: Arc::default(),
            meta_sync_lock: tokio::sync::Mutex::new(()),
            metadata_error: AtomicBool::new(false),
            append_lock: Mutex::new(()),
            recovered_ids: Vec::new(),
        }
    }

    pub fn is_persistent(&self) -> bool {
        matches!(self.backend, StoreBackend::Persistent { .. })
    }

    pub fn log_path_for(&self, task_id: &str) -> Option<PathBuf> {
        match &self.backend {
            StoreBackend::Persistent { sidecar_dir, .. } => log_file_path(sidecar_dir, task_id),
            StoreBackend::InMemory => None,
        }
    }

    pub fn begin_foreground_log(&self) -> Option<String> {
        if !self.is_persistent() {
            return None;
        }
        let id = format!("fg-{}", uuid::Uuid::now_v7());
        let mut ledger = self.ledger.lock().unwrap();
        let mut entry = TaskEntry::new(&id, None);
        entry.foreground = true;
        entry.delivered = false;
        entry.terminal = false;
        ledger.tasks.insert(id.clone(), entry);
        ledger.order.push(id.clone());
        Some(id)
    }

    pub fn finish_foreground_log(&self, task_id: &str) -> Option<(PathBuf, LogAvailability)> {
        let path = self.log_path_for(task_id)?;
        let avail = {
            let mut ledger = self.ledger.lock().unwrap();
            let entry = ledger.tasks.get_mut(task_id)?;
            entry.terminal = true;
            entry.delivered = true;
            entry.writer_stopped = true;
            entry.finished_at_ms = Some(now_epoch_ms());
            let availability = entry.log_availability.clone();
            self.prune_history(&mut ledger);
            availability
        };
        Some((path, avail))
    }

    pub fn promote_foreground_log(&self, fg_id: &str, bg_id: &str) {
        let StoreBackend::Persistent { ref writer_tx, .. } = self.backend else {
            return;
        };
        let _append = self.append_lock.lock().unwrap();
        let mut ledger = self.ledger.lock().unwrap();
        let Some(fg_entry) = ledger.tasks.remove(fg_id) else {
            return;
        };
        ledger.order.retain(|id| id != fg_id);
        if !ledger.tasks.contains_key(bg_id) {
            ledger
                .tasks
                .insert(bg_id.to_string(), TaskEntry::new(bg_id, None));
            ledger.order.push(bg_id.to_string());
        }
        let bg_entry = ledger.tasks.get_mut(bg_id).unwrap();
        bg_entry.total_log_bytes = bg_entry
            .total_log_bytes
            .saturating_add(fg_entry.total_log_bytes);
        bg_entry.total_stream_bytes = bg_entry
            .total_stream_bytes
            .saturating_add(fg_entry.total_stream_bytes);
        if fg_entry.writer_stopped {
            bg_entry.writer_stopped = true;
        }
        if fg_entry.log_availability != LogAvailability::Available
            && bg_entry.log_availability == LogAvailability::Available
        {
            bg_entry.log_availability = fg_entry.log_availability.clone();
            if let Some(ref mut snap) = bg_entry.snapshot {
                snap.log_availability = fg_entry.log_availability;
            }
        }
        if writer_tx
            .try_send(WriterMsg::RenameLog {
                from_id: fg_id.to_string(),
                to_id: bg_id.to_string(),
            })
            .is_err()
        {
            bg_entry.writer_stopped = true;
            bg_entry.log_availability =
                LogAvailability::Incomplete("slow_disk_backpressure".to_string());
            if let Some(ref mut snap) = bg_entry.snapshot {
                snap.log_availability = bg_entry.log_availability.clone();
            }
        }
    }

    pub fn session_path(&self) -> Option<&Path> {
        match &self.backend {
            StoreBackend::Persistent { session_path, .. } => Some(session_path.as_path()),
            StoreBackend::InMemory => None,
        }
    }

    pub fn register_task(&self, task_id: &str, snapshot: Option<TaskRecordSnapshot>) {
        self.register_task_with_group(task_id, snapshot, None);
    }

    pub(crate) fn register_task_with_group(
        &self,
        task_id: &str,
        snapshot: Option<TaskRecordSnapshot>,
        local_group: Option<i32>,
    ) {
        let mut ledger = self.ledger.lock().unwrap();
        if !ledger.tasks.contains_key(task_id) {
            let mut entry = TaskEntry::new(task_id, snapshot);
            entry.local_group = local_group;
            if matches!(self.backend, StoreBackend::InMemory) {
                entry.log_availability = LogAvailability::Unavailable;
            }
            ledger.tasks.insert(task_id.to_string(), entry);
            ledger.order.push(task_id.to_string());
        } else if let Some(task) = ledger.tasks.get_mut(task_id) {
            if let Some(s) = snapshot {
                task.snapshot = Some(s);
            }
        }
        self.prune_history(&mut ledger);
    }

    pub fn record_snapshot(&self, task_id: &str) -> Option<TaskRecordSnapshot> {
        let ledger = self.ledger.lock().unwrap();
        let entry = ledger.tasks.get(task_id)?;
        let mut snapshot = entry.snapshot.clone()?;
        snapshot.log_availability = entry.log_availability.clone();
        if self.metadata_error.load(Ordering::Acquire) {
            snapshot.log_availability = LogAvailability::Incomplete("metadata_write_error".into());
        }
        snapshot.output_bytes = entry.total_stream_bytes;
        Some(snapshot)
    }

    pub fn record_snapshots(&self) -> Vec<TaskRecordSnapshot> {
        let ids = self.ledger.lock().unwrap().order.clone();
        ids.iter()
            .filter_map(|id| self.record_snapshot(id))
            .collect()
    }

    /// A receipt is not a submission proof and cannot reconstruct a live handle.
    pub fn has_transfer(&self, snapshot: &TaskRecordSnapshot) -> bool {
        self.ledger
            .lock()
            .unwrap()
            .tasks
            .get(&snapshot.id)
            .and_then(|e| e.transfer.as_ref())
            .is_some_and(|stamp| {
                snapshot.owner_session_id.as_ref() == Some(&stamp.receiver)
                    && snapshot.provenance.as_ref() == Some(&stamp.origin)
                    && stamp.origin.origin_session_id != stamp.receiver
                    && uuid::Uuid::parse_str(&stamp.commit_id).is_ok()
            })
    }

    pub fn recovered_snapshots(&self) -> Vec<TaskRecordSnapshot> {
        self.recovered_ids
            .iter()
            .filter_map(|id| self.record_snapshot(id))
            .collect()
    }

    pub fn mark_pre_promotion_loss(&self, task_id: &str, dropped: u64) {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(task) = ledger.tasks.get_mut(task_id) {
            task.total_stream_bytes = task.total_stream_bytes.saturating_add(dropped);
            task.writer_stopped = true;
            task.log_availability = LogAvailability::Incomplete("pre_promotion_limit".into());
        }
    }

    pub fn mark_incomplete(&self, task_id: &str, reason: &str) {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(task) = ledger.tasks.get_mut(task_id) {
            if task.log_availability == LogAvailability::Available {
                task.log_availability = LogAvailability::Incomplete(reason.to_string());
            }
        }
    }

    pub fn append_chunk(&self, task_id: &str, chunk: &[u8]) {
        match &self.backend {
            StoreBackend::InMemory => {
                let mut ledger = self.ledger.lock().unwrap();
                if !ledger.tasks.contains_key(task_id) {
                    ledger.order.push(task_id.to_owned());
                }
                let task = ledger
                    .tasks
                    .entry(task_id.to_string())
                    .or_insert_with(|| TaskEntry::new(task_id, None));
                task.total_stream_bytes += chunk.len() as u64;
                task.log_availability = LogAvailability::Unavailable;
            }
            StoreBackend::Persistent { writer_tx, .. } => {
                // Keep eviction and the following quota reservation atomic
                // with respect to other pipe readers.
                let _append = self.append_lock.lock().unwrap();
                // Reclaim completed, delivered logs before truncating new data.
                let wanted = {
                    let mut ledger = self.ledger.lock().unwrap();
                    if !ledger.pending_unlinks.is_empty() {
                        self.prune_history(&mut ledger);
                    }
                    match ledger.tasks.get(task_id) {
                        Some(task) if task.writer_stopped => 0,
                        Some(task) => (chunk.len() as u64).min(
                            self.config
                                .task_limit_bytes
                                .saturating_sub(task.total_log_bytes),
                        ),
                        None => (chunk.len() as u64).min(self.config.task_limit_bytes),
                    }
                };
                while self
                    .config
                    .session_limit_bytes
                    .saturating_sub(self.session_used.load(Ordering::Acquire))
                    < wanted
                {
                    if self.evict_oldest_delivered().is_none() {
                        break;
                    }
                }
                let mut ledger = self.ledger.lock().unwrap();
                if !ledger.tasks.contains_key(task_id) {
                    ledger
                        .tasks
                        .insert(task_id.to_string(), TaskEntry::new(task_id, None));
                    ledger.order.push(task_id.to_string());
                }
                let task = ledger.tasks.get_mut(task_id).unwrap();

                if task.writer_stopped {
                    task.total_stream_bytes += chunk.len() as u64;
                    return;
                }

                let task_remaining = self
                    .config
                    .task_limit_bytes
                    .saturating_sub(task.total_log_bytes);
                let session_used = self.session_used.load(Ordering::Acquire);
                let session_remaining =
                    self.config.session_limit_bytes.saturating_sub(session_used);
                let allowed = (chunk.len() as u64)
                    .min(task_remaining)
                    .min(session_remaining) as usize;

                if allowed < chunk.len() {
                    task.writer_stopped = true;
                    task.log_availability =
                        LogAvailability::Incomplete("truncated_limit".to_string());
                    task.total_stream_bytes += chunk.len() as u64;

                    let mut fit_len = allowed;
                    while fit_len > 0 && !is_utf8_char_boundary(chunk, fit_len) {
                        fit_len -= 1;
                    }
                    if fit_len == 0 {
                        return;
                    }

                    self.session_used
                        .fetch_add(fit_len as u64, Ordering::AcqRel);
                    task.total_log_bytes += fit_len as u64;

                    let data = chunk[..fit_len].to_vec();
                    if writer_tx
                        .try_send(WriterMsg::Write {
                            task_id: task_id.to_string(),
                            data,
                        })
                        .is_err()
                    {
                        self.session_used
                            .fetch_sub(fit_len as u64, Ordering::AcqRel);
                        task.total_log_bytes = task.total_log_bytes.saturating_sub(fit_len as u64);
                        task.log_availability =
                            LogAvailability::Incomplete("slow_disk_backpressure".to_string());
                    }
                } else {
                    let to_write = chunk.len();
                    task.total_stream_bytes += chunk.len() as u64;

                    self.session_used
                        .fetch_add(to_write as u64, Ordering::AcqRel);
                    task.total_log_bytes += to_write as u64;

                    let data = chunk.to_vec();
                    if writer_tx
                        .try_send(WriterMsg::Write {
                            task_id: task_id.to_string(),
                            data,
                        })
                        .is_err()
                    {
                        self.session_used
                            .fetch_sub(to_write as u64, Ordering::AcqRel);
                        task.total_log_bytes = task.total_log_bytes.saturating_sub(to_write as u64);
                        task.writer_stopped = true;
                        task.log_availability =
                            LogAvailability::Incomplete("slow_disk_backpressure".to_string());
                    }
                }
            }
        }
    }

    pub async fn flush(&self) -> io::Result<()> {
        let permit = self.retirement_permit().await;
        self.retire_history(&mut self.ledger.lock().unwrap(), permit);
        if let StoreBackend::Persistent { ref writer_tx, .. } = self.backend {
            let (ack_tx, ack_rx) = oneshot::channel();
            writer_tx
                .send(WriterMsg::Flush { ack: ack_tx })
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "task log writer stopped")
                })?;
            ack_rx.await.map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "task log flush receipt dropped")
            })??;
        }
        Ok(())
    }

    pub async fn sync_meta(&self) -> io::Result<()> {
        let _sync = self.meta_sync_lock.lock().await;
        let permit = self.retirement_permit().await;
        let (meta, mut pending) = {
            let mut ledger = self.ledger.lock().unwrap();
            self.retire_history(&mut ledger, permit);
            let mut list = Vec::new();
            let mut local_groups = HashMap::new();
            let mut transfers = HashMap::new();
            for task_id in &ledger.order {
                if let Some(entry) = ledger.tasks.get(task_id) {
                    if entry.foreground {
                        continue;
                    }
                    let snap = if let Some(ref s) = entry.snapshot {
                        let mut s = s.clone();
                        s.output_bytes = entry.total_stream_bytes;
                        s.log_availability = entry.log_availability.clone();
                        s
                    } else {
                        TaskRecordSnapshot {
                            provenance: None,
                            origin: crate::TaskOrigin::Unknown,
                            detached: false,
                            id: task_id.clone(),
                            tool_call_id: None,
                            owner_session_id: None,
                            owner_agent_path: None,
                            command: format!("task-{task_id}"),
                            description: None,
                            cwd: None,
                            started_at_ms: 0,
                            finished_at_ms: if entry.terminal { Some(0) } else { None },
                            phase: if entry.terminal {
                                TaskPhase::Terminal
                            } else {
                                TaskPhase::Running
                            },
                            termination: entry.termination_reason.clone(),
                            cleanup_unconfirmed: false,
                            output_drain_incomplete: false,
                            log_availability: entry.log_availability.clone(),
                            output_bytes: entry.total_log_bytes,
                            tail_preview: String::new(),
                            delivery: None,
                            needs_model_delivery: false,
                            origin_branch_active: true,
                        }
                    };
                    if snap.phase != TaskPhase::Terminal {
                        if let Some(group) = entry.local_group {
                            local_groups.insert(task_id.clone(), group);
                        }
                    }
                    if let Some(stamp) = &entry.transfer {
                        transfers.insert(task_id.clone(), stamp.clone());
                    }
                    list.push(snap);
                }
            }
            let mut pending = ledger.pending.clone();
            for journal in &mut pending {
                if journal.receiver {
                    for entry in &mut journal.decision.entries {
                        if let Some(latest) = list.iter().find(|s| s.id == entry.id) {
                            *entry = latest.clone();
                        }
                    }
                }
            }
            (
                PersistedTasksFormat::Wrapped {
                    tasks: list,
                    transfers,
                    local_groups,
                },
                pending,
            )
        };
        // Persist one shared decision before either independent index changes.
        // Never hold a task, ledger, or tree lock while publishing it.
        if !pending.is_empty() {
            pending = tokio::task::spawn_blocking(move || -> io::Result<_> {
                for journal in &pending {
                    journal.publish()?;
                }
                Ok(pending)
            })
            .await??;
        }
        let content = serde_json::to_vec_pretty(&meta)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        if let StoreBackend::Persistent { ref writer_tx, .. } = self.backend {
            let (ack_tx, ack_rx) = oneshot::channel();
            if writer_tx
                .send(WriterMsg::SyncMeta {
                    content,
                    ack: ack_tx,
                })
                .await
                .is_err()
            {
                self.metadata_error.store(true, Ordering::Release);
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "task log writer stopped",
                ));
            }
            let result = ack_rx.await.unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "meta writer channel dropped",
                ))
            });
            if !pending.is_empty() {
                let success = result.is_ok();
                let ledger = self.ledger.clone();
                tokio::task::spawn_blocking(move || -> io::Result<()> {
                    for journal in pending {
                        if success {
                            match std::fs::remove_file(&journal.path) {
                                Ok(()) => {}
                                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                                Err(e) => return Err(e),
                            }
                            ledger
                                .lock()
                                .unwrap()
                                .pending
                                .retain(|p| p.path != journal.path);
                        } else {
                            journal.save_result()?;
                        }
                    }
                    Ok(())
                })
                .await??;
            }
            self.metadata_error
                .store(result.is_err(), Ordering::Release);
            return result;
        }
        Ok(())
    }

    pub fn mark_terminal_with_snapshot(&self, task_id: &str, snapshot: TaskRecordSnapshot) {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(task) = ledger.tasks.get_mut(task_id) {
            task.terminal = true;
            task.finished_at_ms = snapshot.finished_at_ms;
            task.termination_reason = snapshot.termination.clone();
            task.snapshot = Some(snapshot);
        }
        self.prune_history(&mut ledger);
    }

    pub fn mark_terminal(&self, task_id: &str, reason: TerminationReason) {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(task) = ledger.tasks.get_mut(task_id) {
            task.terminal = true;
            task.termination_reason = Some(reason.clone());
            if let Some(ref mut snap) = task.snapshot {
                snap.phase = TaskPhase::Terminal;
                snap.termination = Some(reason);
            }
        }
        self.prune_history(&mut ledger);
    }

    pub fn mark_delivered(&self, task_id: &str) -> bool {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(task) = ledger.tasks.get_mut(task_id) {
            let changed = !task.delivered;
            task.delivered = true;
            if let Some(snapshot) = &mut task.snapshot {
                snapshot.needs_model_delivery = false;
            }
            self.prune_history(&mut ledger);
            return changed;
        }
        false
    }

    pub(crate) fn settle_delivery(
        &self,
        id: &str,
        receipt: Option<crate::TerminalDelivery>,
        waiters: Option<Arc<std::sync::atomic::AtomicUsize>>,
    ) {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(task) = ledger.tasks.get_mut(id) {
            task.delivered = true;
            task.protected = false;
            task.waiters = waiters;
            if let Some(snapshot) = &mut task.snapshot {
                snapshot.needs_model_delivery = false;
                snapshot.delivery = receipt;
            }
            self.prune_history(&mut ledger);
        }
    }

    pub fn set_delivery_pending(&self, task_id: &str, pending: bool) -> bool {
        let mut ledger = self.ledger.lock().unwrap();
        let Some(task) = ledger.tasks.get_mut(task_id) else {
            return false;
        };
        let changed = task.delivered == pending;
        task.delivered = !pending;
        if pending {
            task.protected = true;
        }
        if let Some(snapshot) = &mut task.snapshot {
            snapshot.needs_model_delivery = pending;
            if pending {
                snapshot.delivery = None;
            }
        }
        self.prune_history(&mut ledger);
        changed
    }

    pub fn set_origin_branch_active(&self, task_id: &str, active: bool) {
        let mut ledger = self.ledger.lock().unwrap();
        if let Some(snapshot) = ledger
            .tasks
            .get_mut(task_id)
            .and_then(|task| task.snapshot.as_mut())
        {
            snapshot.origin_branch_active = active;
        }
    }

    pub fn evict_delivered_log(&self, task_id: &str) -> bool {
        let mut ledger = self.ledger.lock().unwrap();
        let Some(task) = ledger.tasks.get_mut(task_id) else {
            return false;
        };
        if !task.evictable() {
            return false;
        }
        if task.log_availability == LogAvailability::Evicted {
            return false;
        }
        if let StoreBackend::Persistent { ref writer_tx, .. } = self.backend {
            if writer_tx
                .try_send(WriterMsg::CloseAndUnlink {
                    task_id: task_id.to_string(),
                    reserved_bytes: task.total_log_bytes,
                })
                .is_err()
            {
                return false;
            }
        }

        let reclaimed = task.total_log_bytes;
        task.total_log_bytes = 0;
        task.log_availability = LogAvailability::Evicted;
        task.writer_stopped = true;
        if let Some(ref mut snap) = task.snapshot {
            snap.log_availability = LogAvailability::Evicted;
        }

        self.session_used.fetch_sub(reclaimed, Ordering::AcqRel);

        true
    }

    pub fn evict_oldest_delivered(&self) -> Option<String> {
        let candidate = {
            let ledger = self.ledger.lock().unwrap();
            ledger
                .order
                .iter()
                .filter_map(|id| {
                    let task = ledger.tasks.get(id)?;
                    if !task.evictable() || task.log_availability == LogAvailability::Evicted {
                        return None;
                    }
                    let completed = task
                        .finished_at_ms
                        .or_else(|| task.snapshot.as_ref().and_then(|s| s.finished_at_ms))
                        .unwrap_or(u64::MAX);
                    Some((completed, id))
                })
                .min_by_key(|(completed, _)| *completed)
                .map(|(_, id)| id.clone())
        };
        candidate.filter(|id| self.evict_delivered_log(id))
    }

    pub fn simulate_slow_writer(&self, slow: bool) {
        if let StoreBackend::Persistent {
            ref simulate_slow, ..
        } = self.backend
        {
            simulate_slow.store(slow, Ordering::Release);
        }
    }

    pub fn simulate_write_error(&self, error: bool) {
        if let StoreBackend::Persistent {
            ref simulate_write_error,
            ..
        } = self.backend
        {
            simulate_write_error.store(error, Ordering::Release);
        }
    }

    pub fn read_log_page(
        &self,
        task_id: &str,
        offset: u64,
        requested_len: usize,
    ) -> Result<TaskLogPage, TaskLogError> {
        self.read_log_page_raw(task_id, offset, requested_len)
            .map(|raw| raw.page)
    }

    pub fn read_log_page_raw(
        &self,
        task_id: &str,
        offset: u64,
        requested_len: usize,
    ) -> Result<TaskLogRawPage, TaskLogError> {
        let (task_snap, sidecar_dir) = {
            let ledger = self.ledger.lock().unwrap();
            let task = ledger
                .tasks
                .get(task_id)
                .ok_or_else(|| TaskLogError::NotFound(task_id.to_string()))?;
            let dir = match &self.backend {
                StoreBackend::InMemory => None,
                StoreBackend::Persistent { sidecar_dir, .. } => Some(sidecar_dir.clone()),
            };
            (task.clone(), dir)
        };

        Self::read_page(task_snap, sidecar_dir, task_id, offset, requested_len)
    }

    /// Inspect an unloaded session without starting a writer or retiring files.
    pub fn read_persisted_log_page(
        session_path: &Path,
        task_id: &str,
        offset: u64,
        requested_len: usize,
    ) -> Result<TaskLogPage, TaskLogError> {
        let snapshot = Self::recover_persisted_tasks(session_path)?
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| TaskLogError::NotFound(task_id.to_string()))?;
        let bytes = snapshot.output_bytes;
        let mut entry = TaskEntry::new(task_id, Some(snapshot));
        entry.total_stream_bytes = bytes;
        Self::read_page(
            entry,
            Some(task_dir_for(session_path)),
            task_id,
            offset,
            requested_len,
        )
        .map(|raw| raw.page)
    }

    fn read_page(
        task_snap: TaskEntry,
        sidecar_dir: Option<PathBuf>,
        task_id: &str,
        offset: u64,
        requested_len: usize,
    ) -> Result<TaskLogRawPage, TaskLogError> {
        let empty_raw = |page: TaskLogPage, file_len: u64| TaskLogRawPage {
            page,
            raw_buf: Vec::new(),
            file_len,
        };
        if task_snap.log_availability == LogAvailability::Evicted {
            return Ok(empty_raw(
                TaskLogPage {
                    task_id: task_id.to_string(),
                    offset,
                    next_offset: offset,
                    total_log_bytes: 0,
                    total_stream_bytes: task_snap.total_stream_bytes,
                    content: String::new(),
                    eof: true,
                    completed: task_snap.terminal,
                    log_availability: LogAvailability::Evicted,
                    integrity_note: None,
                },
                0,
            ));
        }

        let Some(sidecar_dir) = sidecar_dir else {
            return Ok(empty_raw(
                TaskLogPage {
                    task_id: task_id.to_string(),
                    offset,
                    next_offset: offset,
                    total_log_bytes: 0,
                    total_stream_bytes: task_snap.total_stream_bytes,
                    content: String::new(),
                    eof: true,
                    completed: task_snap.terminal,
                    log_availability: LogAvailability::Unavailable,
                    integrity_note: None,
                },
                0,
            ));
        };

        let log_path = log_file_path(&sidecar_dir, task_id)
            .ok_or_else(|| TaskLogError::NotFound(task_id.to_string()))?;

        let meta = match std::fs::symlink_metadata(&log_path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let avail = if task_snap.log_availability == LogAvailability::Available
                    && task_snap.terminal
                    && task_snap.total_stream_bytes > 0
                {
                    LogAvailability::Incomplete("missing_log".into())
                } else {
                    task_snap.log_availability.clone()
                };
                return Ok(empty_raw(
                    TaskLogPage {
                        task_id: task_id.to_string(),
                        offset,
                        next_offset: offset,
                        total_log_bytes: 0,
                        total_stream_bytes: task_snap.total_stream_bytes,
                        content: String::new(),
                        eof: true,
                        completed: task_snap.terminal,
                        log_availability: avail,
                        integrity_note: None,
                    },
                    0,
                ));
            }
            Err(_) => {
                return Ok(empty_raw(
                    TaskLogPage {
                        task_id: task_id.to_string(),
                        offset,
                        next_offset: offset,
                        total_log_bytes: 0,
                        total_stream_bytes: task_snap.total_stream_bytes,
                        content: String::new(),
                        eof: true,
                        completed: task_snap.terminal,
                        log_availability: LogAvailability::Unavailable,
                        integrity_note: None,
                    },
                    0,
                ));
            }
        };

        if meta.file_type().is_symlink() {
            return Ok(empty_raw(
                TaskLogPage {
                    task_id: task_id.to_string(),
                    offset,
                    next_offset: offset,
                    total_log_bytes: 0,
                    total_stream_bytes: task_snap.total_stream_bytes,
                    content: String::new(),
                    eof: true,
                    completed: task_snap.terminal,
                    log_availability: LogAvailability::Unavailable,
                    integrity_note: Some("symlink_rejected".to_string()),
                },
                0,
            ));
        }

        let mut file = match open_log_file_read(&log_path) {
            Ok(f) => f,
            Err(_) => {
                return Ok(empty_raw(
                    TaskLogPage {
                        task_id: task_id.to_string(),
                        offset,
                        next_offset: offset,
                        total_log_bytes: 0,
                        total_stream_bytes: task_snap.total_stream_bytes,
                        content: String::new(),
                        eof: true,
                        completed: task_snap.terminal,
                        log_availability: LogAvailability::Unavailable,
                        integrity_note: None,
                    },
                    0,
                ));
            }
        };

        let file_len = file.metadata()?.len();
        let total_log_bytes = file_len.max(task_snap.total_log_bytes);
        let total_stream_bytes = task_snap.total_stream_bytes.max(total_log_bytes);

        let clamped_len = if requested_len == 0 {
            0
        } else {
            requested_len.clamp(4, MAX_LOG_PAGE_BYTES)
        };
        if offset >= file_len {
            return Ok(empty_raw(
                TaskLogPage {
                    task_id: task_id.to_string(),
                    offset,
                    next_offset: offset,
                    total_log_bytes,
                    total_stream_bytes,
                    content: String::new(),
                    eof: true,
                    completed: task_snap.terminal,
                    log_availability: task_snap.log_availability,
                    integrity_note: None,
                },
                file_len,
            ));
        }

        file.seek(SeekFrom::Start(offset))?;
        let read_target = clamped_len.min((file_len - offset) as usize);
        let mut raw_buf = vec![0u8; read_target];
        file.read_exact(&mut raw_buf)?;

        let end = offset + raw_buf.len() as u64;
        let reached_file_end = end >= file_len;
        let allow_terminal_lossy_tail = task_snap.terminal && reached_file_end;
        let (content, consumed, had_lossy) = decode_log_prefix(&raw_buf, allow_terminal_lossy_tail);
        let next_offset = offset + consumed as u64;
        let integrity_note = had_lossy.then(|| "lossy_utf8_decoding".to_string());
        let eof = next_offset >= file_len;
        raw_buf.truncate(consumed);

        Ok(TaskLogRawPage {
            page: TaskLogPage {
                task_id: task_id.to_string(),
                offset,
                next_offset,
                total_log_bytes,
                total_stream_bytes,
                content,
                eof,
                completed: task_snap.terminal,
                log_availability: task_snap.log_availability,
                integrity_note,
            },
            raw_buf,
            file_len,
        })
    }

    pub async fn quiesce_for_delete(&self) {
        if let StoreBackend::Persistent {
            ref writer_tx,
            ref writer_handle,
            ..
        } = self.backend
        {
            let permit = self.retirement_permit().await;
            self.retire_history(&mut self.ledger.lock().unwrap(), permit);
            let (ack_tx, ack_rx) = oneshot::channel();
            if writer_tx
                .send(WriterMsg::FlushAndStop { ack: ack_tx })
                .await
                .is_ok()
            {
                let _ = ack_rx.await;
            }
            let handle = writer_handle.lock().unwrap().take();
            if let Some(h) = handle {
                match h {
                    WriterTaskHandle::Tokio(th) => {
                        let _ = th.await;
                    }
                    WriterTaskHandle::Thread(th) => {
                        let _ = th.join();
                    }
                }
            }
        }
    }

    /// Return the same visible history as a reopened session, without changing its sidecar.
    pub fn recover_persisted_tasks(session_path: &Path) -> io::Result<Vec<TaskRecordSnapshot>> {
        Self::load_persisted_tasks(session_path, &mut HashMap::new(), &mut vec![])
    }

    fn load_persisted_tasks(
        session_path: &Path,
        stamps: &mut HashMap<String, TransferStamp>,
        pending: &mut Vec<handoff::Pending>,
    ) -> io::Result<Vec<TaskRecordSnapshot>> {
        let sidecar_dir = task_dir_for(session_path);
        let dir_meta = match std::fs::symlink_metadata(&sidecar_dir) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sidecar directory is a symlink or not a directory",
            ));
        }

        let meta_path = tasks_meta_path_for(session_path);
        let parsed = match std::fs::symlink_metadata(&meta_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => PersistedTasksFormat::List(vec![]),
            Err(e) => return Err(e),
            Ok(m) if m.is_file() => serde_json::from_reader(open_log_file_read(&meta_path)?)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tasks.meta.json is a symlink or not a file",
                ))
            }
        };
        let (mut tasks, local_groups) = match parsed {
            PersistedTasksFormat::Wrapped {
                tasks,
                local_groups,
                transfers,
            } => {
                *stamps = transfers;
                (tasks, local_groups)
            }
            PersistedTasksFormat::List(tasks) => (tasks, HashMap::new()),
            PersistedTasksFormat::Map(map) => (map.into_values().collect(), HashMap::new()),
        };

        *pending = handoff::recover(&sidecar_dir, &mut tasks, stamps)?;
        let mut seen = std::collections::HashSet::new();
        if tasks.iter().any(|task| !seen.insert(&task.id)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate task id in tasks.meta.json",
            ));
        }
        for task in &mut tasks {
            if task.phase != TaskPhase::Terminal {
                task.phase = TaskPhase::Terminal;
                task.termination = Some(TerminationReason::InterruptedOnRestart);
                // Only the supervisor is known to have stopped. Its process group
                // may still be writing, so notify the original active branch once.
                task.cleanup_unconfirmed |= !local_groups
                    .get(&task.id)
                    .is_some_and(|&pgid| group_is_gone(pgid));
                task.needs_model_delivery = task.origin_branch_active;
            }
        }

        // Both entry points are lossless reads. The owning actor publishes
        // restart reasons with the reconciled mirror in its first sync.
        Ok(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn queued_retirement_releases_quota_before_writer_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = TaskLogStore::new_persistent(
            dir.path().join("s.jsonl"),
            TaskLogConfig {
                task_limit_bytes: 2048,
                session_limit_bytes: 2048 + MAX_DELIVERED_HISTORY as u64,
                ..Default::default()
            },
        )
        .unwrap();
        let mut paths = Vec::new();
        for i in 0..=MAX_DELIVERED_HISTORY {
            let id = store.begin_foreground_log().unwrap();
            store.append_chunk(&id, &vec![b'x'; if i == 0 { 2048 } else { 1 }]);
            paths.push(store.finish_foreground_log(&id).unwrap().0);
        }
        // No yield on this current-thread runtime: deletion is still queued.
        let id = store.begin_foreground_log().unwrap();
        store.append_chunk(&id, &[b'y'; 2048]);
        store.flush().await.unwrap();
        assert!(!paths[0].exists());
        assert!(paths[1..].iter().all(|path| path.exists()));
        let (path, availability) = store.finish_foreground_log(&id).unwrap();
        assert_eq!(availability, LogAvailability::Available);
        assert_eq!(std::fs::read(path).unwrap(), vec![b'y'; 2048]);
        store.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn failed_retirement_recharges_quota_and_retries_on_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            TaskLogStore::new_persistent(dir.path().join("s.jsonl"), Default::default()).unwrap();
        let oldest = store.begin_foreground_log().unwrap();
        store.append_chunk(&oldest, b"log");
        let path = store.finish_foreground_log(&oldest).unwrap().0;
        store.flush().await.unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        for _ in 0..MAX_DELIVERED_HISTORY {
            let id = store.begin_foreground_log().unwrap();
            store.finish_foreground_log(&id).unwrap();
        }
        store.flush().await.unwrap();
        assert_eq!(store.session_used.load(Ordering::Acquire), 3);
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"log").unwrap();
        store.flush().await.unwrap();
        assert!(!path.exists());
        assert_eq!(store.session_used.load(Ordering::Acquire), 0);
        store.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn sync_meta_retires_history_even_when_last_write_fills_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let store = TaskLogStore::new_persistent(
            &path,
            TaskLogConfig {
                writer_queue_capacity: 1,
                ..Default::default()
            },
        )
        .unwrap();
        for i in 0..=MAX_DELIVERED_HISTORY {
            let id = format!("task-{i}");
            store.register_task(&id, None);
            if i == 0 || i == MAX_DELIVERED_HISTORY {
                store.append_chunk(&id, b"x");
            }
            store.mark_terminal(&id, TerminationReason::Exited(0));
            store.mark_delivered(&id);
            if i == 0 {
                store.flush().await.unwrap();
            }
        }
        store.sync_meta().await.unwrap();
        let meta: PersistedTasksMeta =
            serde_json::from_slice(&std::fs::read(tasks_meta_path_for(&path)).unwrap()).unwrap();
        assert_eq!(meta.tasks.len(), MAX_DELIVERED_HISTORY);
        assert!(!store.log_path_for("task-0").unwrap().exists());
        store.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn unloaded_history_is_read_only_until_owner_migrates_oversized_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let store = TaskLogStore::new_persistent(&path, Default::default()).unwrap();
        store.register_task("old", None);
        store.append_chunk("old", b"log");
        store.mark_terminal("old", TerminationReason::Exited(0));
        store.mark_delivered("old");
        store.sync_meta().await.unwrap();
        store.quiesce_for_delete().await;
        let meta_path = tasks_meta_path_for(&path);
        let mut meta: PersistedTasksMeta =
            serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        for i in 0..MAX_DELIVERED_HISTORY {
            let mut task = meta.tasks[0].clone();
            task.id = format!("task-{i}");
            meta.tasks.push(task);
        }
        let old = store.log_path_for("old").unwrap();
        std::fs::copy(&old, store.log_path_for("task-0").unwrap()).unwrap();
        let legacy = PersistedTasksFormat::Map(
            meta.tasks
                .iter()
                .map(|task| (task.id.clone(), task.clone()))
                .collect(),
        );
        std::fs::write(&meta_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        for _ in 0..2 {
            let visible = TaskLogStore::recover_persisted_tasks(&path).unwrap();
            assert_eq!(visible.len(), MAX_DELIVERED_HISTORY + 1);
            assert!(visible.iter().any(|task| task.id == "old"));
        }
        let original = serde_json::to_vec(&meta).unwrap();
        std::fs::write(&meta_path, &original).unwrap();
        let visible = TaskLogStore::recover_persisted_tasks(&path).unwrap();
        assert_eq!(visible.len(), MAX_DELIVERED_HISTORY + 1);
        assert!(visible.iter().any(|t| t.id == "old"));
        assert_eq!(
            TaskLogStore::read_persisted_log_page(&path, "old", 0, 8)
                .unwrap()
                .content,
            "log"
        );
        assert_eq!(
            TaskLogStore::read_persisted_log_page(&path, "task-0", 0, 8)
                .unwrap()
                .content,
            "log"
        );
        assert_eq!(std::fs::read(&meta_path).unwrap(), original);
        assert!(old.exists());
        let owner = TaskLogStore::new_persistent(&path, Default::default()).unwrap();
        assert_eq!(owner.recovered_snapshots().len(), MAX_DELIVERED_HISTORY + 1);
        assert_eq!(std::fs::read(&meta_path).unwrap(), original);
        assert!(!owner.evict_delivered_log("old"));
        let eligible = owner.snapshot_ids().into_iter().collect();
        owner.finish_recovery(&eligible);
        owner.sync_meta().await.unwrap();
        owner.quiesce_for_delete().await;
        let saved: PersistedTasksMeta =
            serde_json::from_slice(&std::fs::read(meta_path).unwrap()).unwrap();
        assert_eq!(saved.tasks.len(), MAX_DELIVERED_HISTORY);
        assert!(!saved.tasks.iter().any(|task| task.id == "old"));
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn foreground_history_is_bounded_and_completed_files_close() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            TaskLogStore::new_persistent(dir.path().join("s.jsonl"), Default::default()).unwrap();
        let live = store.begin_foreground_log().unwrap();
        let mut paths = Vec::new();
        for _ in 0..=MAX_DELIVERED_HISTORY {
            let id = store.begin_foreground_log().unwrap();
            store.append_chunk(&id, b"log");
            let (path, _) = store.finish_foreground_log(&id).unwrap();
            paths.push(path);
        }
        store.flush().await.unwrap();
        assert_eq!(
            store.ledger.lock().unwrap().tasks.len(),
            MAX_DELIVERED_HISTORY + 1
        );
        assert!(!paths[0].exists());
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"log");
        store.append_chunk(&live, b"late");
        let (late_path, _) = store.finish_foreground_log(&live).unwrap();
        store.flush().await.unwrap();
        assert_eq!(std::fs::read(late_path).unwrap(), b"late");
        store.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn enforces_private_permissions_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("test_session.jsonl");
        let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default()).unwrap();

        let sidecar_dir = task_dir_for(&session_path);
        assert!(sidecar_dir.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::symlink_metadata(&sidecar_dir)
                .unwrap()
                .permissions();
            assert_eq!(perms.mode() & 0o777, 0o700);
        }

        store.register_task("task-1", None);
        store.append_chunk("task-1", b"hello world\n");
        store.flush().await.unwrap();

        let log_file = sidecar_dir.join("task-1.log");
        assert!(log_file.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::symlink_metadata(&log_file).unwrap().permissions();
            assert_eq!(perms.mode() & 0o777, 0o600);
        }

        store.sync_meta().await.unwrap();
        let meta_file = tasks_meta_path_for(&session_path);
        assert!(meta_file.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::symlink_metadata(&meta_file).unwrap().permissions();
            assert_eq!(perms.mode() & 0o777, 0o600);
        }

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.txt");
            std::fs::write(&outside, "sensitive").unwrap();
            let symlink_path = sidecar_dir.join("task-symlink.log");
            std::os::unix::fs::symlink(&outside, &symlink_path).unwrap();

            store.register_task("task-symlink", None);
            store.append_chunk("task-symlink", b"malicious content");
            store.flush().await.unwrap();

            let outside_content = std::fs::read_to_string(&outside).unwrap();
            assert_eq!(outside_content, "sensitive");

            let page = store.read_log_page("task-symlink", 0, 1024).unwrap();
            assert!(matches!(
                page.log_availability,
                LogAvailability::Incomplete(_) | LogAvailability::Unavailable
            ));
        }
    }

    #[tokio::test]
    async fn atomic_per_task_64mib_and_session_256mib_quotas_reserve_prefix_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("session.jsonl");
        let config = TaskLogConfig {
            task_limit_bytes: 4096,
            session_limit_bytes: 6144,
            writer_queue_capacity: 128,
        };
        let store = Arc::new(TaskLogStore::new_persistent(&session_path, config).unwrap());

        store.register_task("task-a", None);
        store.register_task("task-b", None);

        let s1 = store.clone();
        let t1 = tokio::spawn(async move {
            for _ in 0..10 {
                s1.append_chunk("task-a", &[b'a'; 512]);
                tokio::task::yield_now().await;
            }
        });
        let s2 = store.clone();
        let t2 = tokio::spawn(async move {
            for _ in 0..10 {
                s2.append_chunk("task-b", &[b'b'; 512]);
                tokio::task::yield_now().await;
            }
        });
        t1.await.unwrap();
        t2.await.unwrap();
        store.flush().await.unwrap();

        let page_a = store.read_log_page("task-a", 0, 10000).unwrap();
        let page_b = store.read_log_page("task-b", 0, 10000).unwrap();

        let total_written = page_a.total_log_bytes + page_b.total_log_bytes;
        assert!(
            total_written <= 6144,
            "Total written {total_written} must not exceed session limit 6144"
        );
        assert!(
            page_a.total_log_bytes <= 4096,
            "Task a must not exceed task limit 4096"
        );
        assert!(
            page_b.total_log_bytes <= 4096,
            "Task b must not exceed task limit 4096"
        );

        assert_eq!(page_a.content.len() as u64, page_a.total_log_bytes);
        assert!(page_a.content.chars().all(|c| c == 'a'));
        assert_eq!(page_b.content.len() as u64, page_b.total_log_bytes);
        assert!(page_b.content.chars().all(|c| c == 'b'));

        let a_incomplete = matches!(page_a.log_availability, LogAvailability::Incomplete(_));
        let b_incomplete = matches!(page_b.log_availability, LogAvailability::Incomplete(_));
        assert!(
            a_incomplete || b_incomplete,
            "At least one task must be marked incomplete on quota hit"
        );
    }

    #[tokio::test]
    async fn oldest_delivered_eviction_and_slow_disk_backpressure_degrade_safely() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("session.jsonl");
        let config = TaskLogConfig {
            task_limit_bytes: 2048,
            session_limit_bytes: 3072,
            writer_queue_capacity: 4,
        };
        let store = Arc::new(TaskLogStore::new_persistent(&session_path, config).unwrap());

        store.register_task("task-1", None);
        store.append_chunk("task-1", &[b'1'; 2048]);
        store.flush().await.unwrap();

        store.mark_terminal("task-1", TerminationReason::Exited(0));
        store.mark_delivered("task-1");

        let evicted = store.evict_delivered_log("task-1");
        assert!(evicted, "task-1 should be evicted");

        let page_evicted = store.read_log_page("task-1", 0, 1024).unwrap();
        assert_eq!(page_evicted.log_availability, LogAvailability::Evicted);
        assert!(page_evicted.content.is_empty());

        store.register_task("task-2", None);
        store.append_chunk("task-2", &[b'2'; 2048]);
        store.flush().await.unwrap();
        let page_2 = store.read_log_page("task-2", 0, 4096).unwrap();
        assert_eq!(page_2.total_log_bytes, 2048);
        assert_eq!(page_2.log_availability, LogAvailability::Available);

        let backpressure_dir = tempfile::tempdir().unwrap();
        let bp_session = backpressure_dir.path().join("bp_session.jsonl");
        let bp_config = TaskLogConfig {
            task_limit_bytes: 1024 * 1024,
            session_limit_bytes: 1024 * 1024,
            writer_queue_capacity: 1,
        };
        let bp_store = Arc::new(TaskLogStore::new_persistent(&bp_session, bp_config).unwrap());
        bp_store.register_task("task-bp", None);
        bp_store.simulate_slow_writer(true);

        for _ in 0..50 {
            bp_store.append_chunk("task-bp", &[b'x'; 256]);
        }
        bp_store.simulate_slow_writer(false);
        bp_store.flush().await.unwrap();

        let page_bp = bp_store.read_log_page("task-bp", 0, 100_000).unwrap();
        assert!(
            matches!(page_bp.log_availability, LogAvailability::Incomplete(ref s) if s.contains("slow_disk_backpressure")),
            "Expected Incomplete with slow_disk_backpressure, got {:?}",
            page_bp.log_availability
        );
    }

    #[tokio::test]
    async fn read_log_page_handles_multibyte_utf8_boundaries_and_64kib_cap() {
        let dir = tempfile::tempdir().unwrap();
        let session_a_path = dir.path().join("session_a.jsonl");
        let session_b_path = dir.path().join("session_b.jsonl");

        let store_a =
            TaskLogStore::new_persistent(&session_a_path, TaskLogConfig::default()).unwrap();
        let store_b =
            TaskLogStore::new_persistent(&session_b_path, TaskLogConfig::default()).unwrap();

        let task_id = "task-utf8";
        store_a.register_task(task_id, None);

        let char_pattern = "Hello世界🦀!";
        let mut large_text = String::new();
        while large_text.len() < 70 * 1024 {
            large_text.push_str(char_pattern);
        }
        store_a.append_chunk(task_id, large_text.as_bytes());
        store_a.mark_terminal(task_id, TerminationReason::Exited(0));
        store_a.flush().await.unwrap();

        let page1 = store_a
            .read_log_page(task_id, 0, MAX_LOG_PAGE_BYTES)
            .unwrap();
        assert!(page1.next_offset <= MAX_LOG_PAGE_BYTES as u64);
        assert!(!page1.eof);
        assert_eq!(page1.offset, 0);
        assert!(!page1.content.is_empty());

        let page2 = store_a
            .read_log_page(task_id, page1.next_offset, MAX_LOG_PAGE_BYTES)
            .unwrap();
        assert!(page2.eof);
        assert_eq!(page2.next_offset, page1.total_log_bytes);

        let mut combined = page1.content;
        combined.push_str(&page2.content);
        assert_eq!(combined, large_text);

        let cross_read = store_b.read_log_page(task_id, 0, 1024);
        assert!(
            cross_read.is_err(),
            "session_b must not read session_a's task"
        );
    }

    #[tokio::test]
    async fn restart_probes_local_groups_without_terminating_their_processes() {
        use std::os::unix::process::CommandExt;
        async fn recover(path: PathBuf, pgid: i32) -> TaskRecordSnapshot {
            let store = TaskLogStore::new_persistent(&path, TaskLogConfig::default()).unwrap();
            store.register_task_with_group("job", None, Some(pgid));
            store.sync_meta().await.unwrap();
            store.quiesce_for_delete().await;
            TaskLogStore::recover_persisted_tasks(&path)
                .unwrap()
                .remove(0)
        }

        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("9")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        let live = recover(dir.path().join("live.jsonl"), pgid).await;
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        let gone = recover(dir.path().join("gone.jsonl"), pgid).await;
        assert!(live.needs_model_delivery && live.cleanup_unconfirmed);
        assert!(gone.needs_model_delivery && !gone.cleanup_unconfirmed);
        assert!(!group_is_gone(0));
        assert!(!group_is_gone(i32::MIN));
    }

    #[tokio::test]
    async fn quiesce_for_delete_drains_writer_and_restart_marks_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("session_quiesce.jsonl");
        let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default()).unwrap();

        store.register_task("task-running", None);
        store.append_chunk("task-running", b"in-flight data");

        store.quiesce_for_delete().await;

        let sidecar_dir = task_dir_for(&session_path);
        assert!(sidecar_dir.exists());

        let session_restart = dir.path().join("session_restart.jsonl");
        let store_restart =
            TaskLogStore::new_persistent(&session_restart, TaskLogConfig::default()).unwrap();
        store_restart.register_task("task-interrupted", None);
        store_restart.append_chunk("task-interrupted", b"saved logs before crash");
        store_restart.sync_meta().await.unwrap();
        store_restart.quiesce_for_delete().await;

        let recovered = TaskLogStore::recover_persisted_tasks(&session_restart).unwrap();
        assert_eq!(recovered.len(), 1);
        let task = &recovered[0];
        assert_eq!(task.id, "task-interrupted");
        assert_eq!(task.phase, TaskPhase::Terminal);
        assert_eq!(
            task.termination,
            Some(TerminationReason::InterruptedOnRestart)
        );

        let recovered_store =
            TaskLogStore::new_persistent(&session_restart, TaskLogConfig::default()).unwrap();
        assert!(task.needs_model_delivery && task.cleanup_unconfirmed);
        assert!(
            recovered_store
                .record_snapshot("task-interrupted")
                .unwrap()
                .needs_model_delivery
        );
        recovered_store.register_task("task-interrupted", Some(task.clone()));
        let page = recovered_store
            .read_log_page("task-interrupted", 0, 1024)
            .unwrap();
        assert_eq!(page.content, "saved logs before crash");
    }

    #[tokio::test]
    async fn in_memory_store_reports_unavailable_without_creating_sidecar() {
        let store = TaskLogStore::in_memory(TaskLogConfig::default());
        store.register_task("mem-task", None);
        store.append_chunk("mem-task", b"data");
        let page = store.read_log_page("mem-task", 0, 1024).unwrap();
        assert_eq!(page.log_availability, LogAvailability::Unavailable);
        assert!(page.content.is_empty());
    }

    #[tokio::test]
    async fn remove_task_sidecar_dir_cleans_up_safely_and_ignores_symlinks_outside() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("session_clean.jsonl");
        let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default()).unwrap();
        store.register_task("t1", None);
        store.append_chunk("t1", b"content");
        store.quiesce_for_delete().await;

        let sidecar_dir = task_dir_for(&session_path);
        assert!(sidecar_dir.exists());

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside_target.txt");
            std::fs::write(&outside, "preserve me").unwrap();
            let symlink_in_sidecar = sidecar_dir.join("symlink_inside");
            std::os::unix::fs::symlink(&outside, &symlink_in_sidecar).unwrap();

            remove_task_sidecar_dir(&session_path).unwrap();
            assert!(!sidecar_dir.exists());
            assert!(outside.exists());
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "preserve me");
        }
    }

    #[test]
    fn task_registry_with_log_store_sync_context_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("sync_test.jsonl");
        let store = Arc::new(
            TaskLogStore::new_persistent(&session_path, TaskLogConfig::default()).unwrap(),
        );
        let registry = crate::tasks::TaskRegistry::new().with_log_store(store);

        let output = Arc::new(Mutex::new(String::new()));
        let id = registry.insert_test_task("echo test", output, crate::tasks::TaskStatus::Running);

        registry.mark_delivered(&id);
        let _ = registry.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
    }

    #[test]
    fn recover_persisted_tasks_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("sess_sym.jsonl");

        // Case A: sidecar dir itself is a symlink
        #[cfg(unix)]
        {
            let fake_target = dir.path().join("fake_sidecar");
            std::fs::create_dir(&fake_target).unwrap();
            let sidecar_symlink = task_dir_for(&session_path);
            std::os::unix::fs::symlink(&fake_target, &sidecar_symlink).unwrap();

            let res = TaskLogStore::recover_persisted_tasks(&session_path);
            assert!(
                res.is_err(),
                "recover_persisted_tasks must reject symlink sidecar dir"
            );
            std::fs::remove_file(&sidecar_symlink).unwrap();
        }

        // Case B: tasks.meta.json is a symlink
        #[cfg(unix)]
        {
            let sidecar_dir = task_dir_for(&session_path);
            std::fs::create_dir(&sidecar_dir).unwrap();
            let outside_meta = dir.path().join("outside_meta.json");
            std::fs::write(&outside_meta, "{}").unwrap();
            let meta_symlink = tasks_meta_path_for(&session_path);
            std::os::unix::fs::symlink(&outside_meta, &meta_symlink).unwrap();

            let res = TaskLogStore::recover_persisted_tasks(&session_path);
            assert!(
                res.is_err(),
                "recover_persisted_tasks must reject symlink tasks.meta.json"
            );
        }
    }

    #[tokio::test]
    async fn read_log_page_requested_len_one_makes_forward_progress_on_multibyte() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("progress.jsonl");
        let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default()).unwrap();

        let task_id = "task-progress";
        store.register_task(task_id, None);
        store.append_chunk(task_id, "中国".as_bytes());
        store.mark_terminal(task_id, TerminationReason::Exited(0));
        store.flush().await.unwrap();

        let page1 = store.read_log_page(task_id, 0, 1).unwrap();
        assert!(page1.next_offset > 0, "next_offset must advance forward");
        assert_eq!(page1.next_offset, 3);
        assert_eq!(page1.content, "中");

        let page2 = store.read_log_page(task_id, page1.next_offset, 1).unwrap();
        assert_eq!(page2.next_offset, 6);
        assert_eq!(page2.content, "国");
        assert!(page2.eof);
    }

    #[tokio::test]
    async fn writer_disk_error_sets_incomplete_and_stops_subsequent_writes() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("disk_err.jsonl");
        let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default()).unwrap();

        let task_id = "task-disk-err";
        store.register_task(task_id, None);

        store.simulate_write_error(true);
        store.append_chunk(task_id, b"chunk that fails disk write");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let page = store.read_log_page(task_id, 0, 1024).unwrap();
        assert!(
            matches!(page.log_availability, LogAvailability::Incomplete(ref s) if s.contains("disk_write_error")),
            "Expected disk_write_error, got {:?}",
            page.log_availability
        );

        store.simulate_write_error(false);
        store.append_chunk(task_id, b"chunk after failure");
        let page2 = store.read_log_page(task_id, 0, 1024).unwrap();
        assert_eq!(page2.total_log_bytes, 0);
        assert!(
            matches!(page2.log_availability, LogAvailability::Incomplete(ref s) if s.contains("disk_write_error"))
        );
    }

    #[tokio::test]
    async fn foreground_logs_persist_private_stay_out_of_task_meta_evict_and_promote_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("fg_session.jsonl");
        let config = TaskLogConfig {
            task_limit_bytes: 64 * 1024,
            session_limit_bytes: 2048,
            writer_queue_capacity: 64,
        };
        let store = TaskLogStore::new_persistent(&session_path, config.clone()).unwrap();

        let fg_id = store.begin_foreground_log().expect("persistent fg id");
        assert!(fg_id.starts_with("fg-"));
        store.append_chunk(&fg_id, &[b'f'; 1200]);
        store.flush().await.unwrap();
        let (fg_path, avail) = store.finish_foreground_log(&fg_id).unwrap();
        assert_eq!(avail, LogAvailability::Available);
        assert!(fg_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::symlink_metadata(&fg_path).unwrap().permissions();
            assert_eq!(perms.mode() & 0o777, 0o600);
        }

        store.sync_meta().await.unwrap();
        assert!(store.record_snapshots().is_empty());
        assert!(store.recovered_snapshots().is_empty());
        let recovered = TaskLogStore::recover_persisted_tasks(&session_path).unwrap();
        assert!(
            recovered.is_empty(),
            "fg logs must stay out of tasks.meta.json"
        );

        // Next log exceeds session_limit_bytes (2048) and evicts oldest delivered fg log cleanly.
        let fg_promote = store.begin_foreground_log().unwrap();
        store.append_chunk(&fg_promote, b"pre-promote ");
        store.promote_foreground_log(&fg_promote, "b-promoted");
        store.append_chunk("b-promoted", &[b'b'; 1200]);
        store.flush().await.unwrap();
        assert!(
            !fg_path.exists(),
            "oldest finished fg log should be evicted"
        );

        store.register_task(
            "b-promoted",
            Some(TaskRecordSnapshot {
                provenance: None,
                origin: crate::TaskOrigin::Unknown,
                detached: false,
                id: "b-promoted".into(),
                tool_call_id: None,
                owner_session_id: None,
                owner_agent_path: None,
                command: "echo hi".into(),
                description: None,
                cwd: None,
                started_at_ms: 1,
                finished_at_ms: None,
                phase: TaskPhase::Running,
                termination: None,
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: LogAvailability::Available,
                output_bytes: 0,
                tail_preview: String::new(),
                delivery: None,
                needs_model_delivery: true,
                origin_branch_active: true,
            }),
        );
        let bg_path = store.log_path_for("b-promoted").unwrap();
        let bg_text = std::fs::read_to_string(&bg_path).unwrap();
        assert!(bg_text.starts_with("pre-promote "));
        assert_eq!(bg_text.len(), "pre-promote ".len() + 1200);
        store.quiesce_for_delete().await;

        // Reopen also skips orphan fg-*.log from recovered_snapshots while keeping quota accounting.
        let session_b = dir.path().join("fg_reopen.jsonl");
        let store_b = TaskLogStore::new_persistent(&session_b, config.clone()).unwrap();
        let fg_b = store_b.begin_foreground_log().unwrap();
        store_b.append_chunk(&fg_b, &[b'z'; 1500]);
        store_b.flush().await.unwrap();
        store_b.finish_foreground_log(&fg_b);
        store_b.quiesce_for_delete().await;

        let reopened = TaskLogStore::new_persistent(&session_b, config).unwrap();
        assert!(reopened.recovered_snapshots().is_empty());
        assert!(reopened.record_snapshots().is_empty());
        reopened.quiesce_for_delete().await;

        remove_task_sidecar_dir(&session_path).unwrap();
        assert!(!task_dir_for(&session_path).exists());
    }
}
