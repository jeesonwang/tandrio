//! Private sidecar for client blocks. The transcript stores only [`StoredContentRef`].

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use protocol::{ConversationItem, StoredContentRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{ChatError, ChatResult};

const CONTENT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptInsertError {
    #[error("prompt was not inserted")]
    NotInserted,
    #[error("prompt commit outcome is unknown")]
    CommitUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAccepted {
    pub message_id: String,
    pub prompt_id: String,
    pub history_epoch: u64,
}

#[derive(Serialize, Deserialize)]
struct ContentFile {
    version: u32,
    blocks: Vec<Value>,
}

pub struct StagedContent {
    temp: PathBuf,
    file_name: String,
    sha256: String,
    bytes: u64,
}

impl StagedContent {
    pub fn temporary_path(&self) -> &Path {
        &self.temp
    }
}

/// Owns a published sidecar and the right to delete it until a user item references it.
///
/// Drop does not delete. Only [`PreparedContent::reclaim`] removes bytes, and only
/// after the caller has proved the user item was not committed.
pub struct PreparedContent {
    reference: StoredContentRef,
    path: PathBuf,
    armed: bool,
    reservation: Option<protocol::ContentReservation>,
    images: Option<crate::images::StagedImages>,
}

impl PreparedContent {
    pub fn with_content_reservation(mut self, reservation: protocol::ContentReservation) -> Self {
        self.reservation = Some(reservation);
        self
    }
    pub(crate) fn content_budget(&self) -> Option<std::sync::Arc<protocol::ContentBudget>> {
        self.reservation
            .as_ref()
            .map(|hold| std::sync::Arc::clone(hold.budget()))
    }

    pub fn with_images(mut self, images: Option<crate::images::StagedImages>) -> Self {
        self.images = images;
        self
    }

    pub fn content_ref(&self) -> &StoredContentRef {
        &self.reference
    }

    pub fn reclaim(mut self) -> ChatResult<()> {
        self.armed = false;
        // This is called only after proving no user record was inserted.
        self.images.take();
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn disarm(mut self) -> StoredContentRef {
        self.armed = false;
        self.reference.clone()
    }
}

impl Drop for PreparedContent {
    fn drop(&mut self) {
        if let Some(images) = self.images.as_mut() {
            images.disarm();
        }
        // A crash or an uncertain receipt must leave the file for recovery.
        // Deleting here would turn a committed reference into a dangling one.
        let _ = self.armed;
    }
}

pub struct ClientContentStore {
    session: PathBuf,
    dir: PathBuf,
}

impl ClientContentStore {
    pub fn open(session: &Path) -> ChatResult<Self> {
        Ok(Self {
            session: session.to_path_buf(),
            dir: client_dir_for(session),
        })
    }

    pub async fn stage(&self, blocks: Vec<Value>) -> ChatResult<StagedContent> {
        let file = ContentFile {
            version: CONTENT_VERSION,
            blocks,
        };
        let bytes = serde_json::to_vec(&file)?;
        crate::persist::ensure_private_session_dir(&self.dir)?;
        let id = Uuid::now_v7();
        let file_name = format!("{id}.json");
        let temp = self.dir.join(format!("{id}.tmp"));
        crate::persist::write_private_bytes(&temp, &bytes)?;
        Ok(StagedContent {
            temp,
            file_name,
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
        })
    }

    pub async fn publish_ready(&self, staged: StagedContent) -> ChatResult<PreparedContent> {
        if fault::take(&self.session, fault::InsertPoint::Prepare) {
            let _ = std::fs::remove_file(&staged.temp);
            return Err(ChatError::PersistenceFailed(
                "injected client content prepare failure".into(),
            ));
        }
        let bytes = std::fs::read(&staged.temp)?;
        let digest = sha256_hex(&bytes);
        if digest != staged.sha256 || bytes.len() as u64 != staged.bytes {
            let _ = std::fs::remove_file(&staged.temp);
            return Err(ChatError::PersistenceFailed(
                "client content hash mismatch".into(),
            ));
        }
        let parsed = match serde_json::from_slice::<ContentFile>(&bytes) {
            Ok(parsed) if parsed.version == CONTENT_VERSION => parsed,
            _ => {
                let _ = std::fs::remove_file(&staged.temp);
                return Err(damaged());
            }
        };
        let _ = parsed;
        let final_path = self.dir.join(&staged.file_name);
        if let Err(error) = publish_file(&staged.temp, &final_path) {
            let _ = std::fs::remove_file(&staged.temp);
            let _ = std::fs::remove_file(&final_path);
            return Err(error);
        }
        Ok(PreparedContent {
            reference: StoredContentRef {
                relative_path: staged.file_name,
                sha256: digest,
                bytes: bytes.len() as u64,
            },
            path: final_path,
            armed: true,
            reservation: None,
            images: None,
        })
    }

    pub async fn load(&self, reference: &StoredContentRef) -> ChatResult<Vec<Value>> {
        self.load_sync(reference)
    }

    /// Reserve byte copies before reading, then node allocations before decoding.
    /// The caller retains these guards until its display writes are confirmed.
    pub async fn load_budgeted(
        &self,
        reference: &StoredContentRef,
        budget: &Arc<protocol::ContentBudget>,
    ) -> ChatResult<(Vec<Value>, Vec<protocol::ContentReservation>)> {
        use std::io::Write;
        let bytes_bound = usize::try_from(reference.bytes)
            .unwrap_or(usize::MAX)
            .saturating_mul(4);
        let bytes_guard = budget
            .try_reserve(1, bytes_bound)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let bytes = self.read_content_bytes(reference)?;
        let mut counter = crate::projection::AllocationCounter::new(budget.snapshot().max_bytes);
        counter
            .write_all(&bytes)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let nodes = counter.bound().saturating_sub(bytes_bound);
        let nodes_guard = budget
            .try_reserve(1, nodes)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let parsed: ContentFile = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
        if parsed.version != CONTENT_VERSION {
            return Err(damaged());
        }
        Ok((parsed.blocks, vec![bytes_guard, nodes_guard]))
    }

    pub fn resolve(&self, reference: &StoredContentRef) -> ChatResult<PathBuf> {
        resolve_inside(&self.dir, &reference.relative_path)
    }

    fn load_sync(&self, reference: &StoredContentRef) -> ChatResult<Vec<Value>> {
        let bytes = self.read_content_bytes(reference)?;
        let parsed: ContentFile = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
        if parsed.version != CONTENT_VERSION {
            return Err(damaged());
        }
        Ok(parsed.blocks)
    }

    fn read_content_bytes(&self, reference: &StoredContentRef) -> ChatResult<Vec<u8>> {
        use std::io::Read;
        let path = self.resolve(reference)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&path).map_err(|_| damaged())?;
        if file.metadata().map_err(|_| damaged())?.len() != reference.bytes {
            return Err(damaged());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(reference.bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| damaged())?;
        if bytes.len() as u64 != reference.bytes || sha256_hex(&bytes) != reference.sha256 {
            return Err(damaged());
        }
        Ok(bytes)
    }

    fn sweep_orphans(&self, referenced: &[String]) -> ChatResult<()> {
        // Match remove_client_dir: never walk a symlinked `<session>.client`.
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(()),
            Ok(meta) if !meta.is_dir() => {
                return Err(ChatError::PersistenceFailed(
                    "client content directory is not a directory".into(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if referenced.iter().any(|kept| kept == name.as_ref()) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if meta.file_type().is_symlink() || meta.is_file() {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

pub(crate) fn client_dir_for(session: &Path) -> PathBuf {
    let name = session.file_name().unwrap_or_default().to_string_lossy();
    session.with_file_name(format!("{name}.client"))
}

pub(crate) fn verify_and_sweep(
    session: &Path,
    items: &[ConversationItem],
    skipped_terminated_line: bool,
) -> ChatResult<()> {
    let store = ClientContentStore::open(session)?;
    let mut referenced = Vec::new();
    for item in items {
        let ConversationItem::User(user) = item else {
            continue;
        };
        let Some(meta) = &user.client_message else {
            continue;
        };
        store.load_sync(&meta.content_ref)?;
        referenced.push(meta.content_ref.relative_path.clone());
    }
    // Rewind history still names prompts removed from the live transcript.
    // Their bytes must survive compaction or a later replay/rewind cannot load them.
    for item in crate::persist::load_rewind_history(session) {
        let ConversationItem::User(user) = item else {
            continue;
        };
        let Some(meta) = &user.client_message else {
            continue;
        };
        referenced.push(meta.content_ref.relative_path.clone());
    }
    // A skipped terminated line may be the only copy of a content reference.
    if skipped_terminated_line || transcript_tail_is_torn(session)? {
        return Ok(());
    }
    store.sweep_orphans(&referenced)
}

fn transcript_tail_is_torn(session: &Path) -> ChatResult<bool> {
    let bytes = match std::fs::read(session) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    Ok(!bytes.is_empty() && !bytes.ends_with(b"\n"))
}

pub(crate) fn reject_uncommitted(prepared: PreparedContent) -> PromptInsertError {
    match prepared.reclaim() {
        Ok(()) => PromptInsertError::NotInserted,
        Err(_) => PromptInsertError::CommitUnknown,
    }
}

fn damaged() -> ChatError {
    ChatError::PersistenceFailed("client content damaged".into())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn resolve_inside(dir: &Path, relative: &str) -> ChatResult<PathBuf> {
    if relative.is_empty() || relative.contains('\0') {
        return Err(damaged());
    }
    let relative_path = Path::new(relative);
    if relative_path.is_absolute() {
        return Err(damaged());
    }
    for component in relative_path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => return Err(damaged()),
        }
    }
    Ok(dir.join(relative_path))
}

fn publish_file(temp: &Path, final_path: &Path) -> ChatResult<()> {
    if let Some(parent) = final_path.parent() {
        crate::persist::ensure_private_session_dir(parent)?;
    }
    std::fs::rename(temp, final_path)?;
    crate::persist::tighten_file_mode(final_path)?;
    crate::persist::sync_parent_dir(final_path)?;
    Ok(())
}

pub mod fault {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum InsertPoint {
        Prepare,
        Append,
        Flush,
        Receipt,
    }

    fn points() -> &'static Mutex<Vec<(PathBuf, InsertPoint)>> {
        static POINTS: std::sync::OnceLock<Mutex<Vec<(PathBuf, InsertPoint)>>> =
            std::sync::OnceLock::new();
        POINTS.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub fn arm(session: &Path, point: InsertPoint) {
        points()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((session.to_path_buf(), point));
    }

    pub(crate) fn take(session: &Path, point: InsertPoint) -> bool {
        let mut pending = points()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = pending
            .iter()
            .position(|(path, armed)| path == session && *armed == point)
        {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    struct PauseShared {
        entered: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    }

    pub struct PrefixPause {
        entered: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    }

    impl PrefixPause {
        pub async fn wait_entered(&self) {
            while !self.entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        pub fn release(&self) {
            self.release.store(true, Ordering::SeqCst);
        }
    }

    fn pauses() -> &'static Mutex<Vec<(PathBuf, PauseShared)>> {
        static PAUSES: std::sync::OnceLock<Mutex<Vec<(PathBuf, PauseShared)>>> =
            std::sync::OnceLock::new();
        PAUSES.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub fn arm_prefix_pause(session: &Path) -> PrefixPause {
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        pauses()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((
                session.to_path_buf(),
                PauseShared {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                },
            ));
        PrefixPause { entered, release }
    }

    pub(crate) async fn pause_after_prefix(session: &Path) {
        let shared = {
            let mut pending = pauses()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending
                .iter()
                .position(|(path, _)| path == session)
                .map(|index| pending.remove(index).1)
        };
        let Some(shared) = shared else {
            return;
        };
        shared.entered.store(true, Ordering::SeqCst);
        while !shared.release.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
