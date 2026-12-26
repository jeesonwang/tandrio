//! Private sidecar for client blocks. The transcript stores only [`StoredContentRef`].

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use protocol::{ConversationItem, StoredContentRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{ChatError, ChatResult};

const CONTENT_VERSION: u32 = 1;
#[cfg(unix)]
const SIDECAR_FILE_MODE: u32 = 0o600;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptInsertError {
    #[error("prompt was not inserted")]
    NotInserted,
    #[error("prompt rejected with unconfirmed artifact cleanup")]
    NotInsertedCleanupUnconfirmed,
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
    file: File,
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
/// Only [`PreparedContent::reclaim`] removes the sidecar. Budgeted images still
/// in preparation may also be reclaimed on Drop before an append starts.
pub struct PreparedContent {
    reference: StoredContentRef,
    path: PathBuf,
    file: File,
    append_may_have_started: bool,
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

    /// Reclaim a published sidecar after a known rejection.
    ///
    /// On Windows, success covers the original pathname, including a delete
    /// that the operating system is holding until the last handle closes.
    pub fn reclaim(mut self) -> ChatResult<()> {
        // This is called only after proving no user record was inserted.
        let images = self
            .images
            .take()
            .map(crate::images::StagedImages::reclaim)
            .transpose();
        let sidecar = reclaim_published_file(&self.file, &self.path);
        images.map_err(|error| ChatError::PersistenceFailed(error.into()))?;
        sidecar?;
        Ok(())
    }

    pub fn reject(self) -> PromptInsertError {
        reject_uncommitted(self)
    }

    pub(crate) fn begin_append(&mut self) {
        self.append_may_have_started = true;
    }

    pub(crate) fn disarm(mut self) -> StoredContentRef {
        self.begin_append();
        self.reference.clone()
    }

    pub(crate) fn confirm_committed(mut self) -> StoredContentRef {
        self.begin_append();
        if let Some(mut images) = self.images.take() {
            images.confirm_committed();
        }
        self.reference.clone()
    }
}

impl Drop for PreparedContent {
    fn drop(&mut self) {
        if let Some(images) = self.images.as_mut() {
            images.retain_for_possible_append(self.append_may_have_started);
        }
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
        let file = write_staged_file(&temp, |file| file.write_all(&bytes))?;
        Ok(StagedContent {
            temp,
            file,
            file_name,
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
        })
    }

    pub async fn publish_ready(&self, mut staged: StagedContent) -> ChatResult<PreparedContent> {
        if take_prepare_fault(&self.session) {
            let _ = remove_file_link(&staged.file, &staged.temp);
            return Err(ChatError::PersistenceFailed(
                "injected client content prepare failure".into(),
            ));
        }
        verify_file_link(&staged.file, &staged.temp)?;
        let bytes = read_staged_bytes(&mut staged.file, staged.bytes).inspect_err(|_| {
            let _ = remove_file_link(&staged.file, &staged.temp);
        })?;
        let digest = sha256_hex(&bytes);
        if digest != staged.sha256 {
            let _ = remove_file_link(&staged.file, &staged.temp);
            return Err(staged_hash_mismatch());
        }
        if !matches!(serde_json::from_slice::<ContentFile>(&bytes), Ok(parsed) if parsed.version == CONTENT_VERSION)
        {
            let _ = remove_file_link(&staged.file, &staged.temp);
            return Err(damaged());
        }
        let final_path = self.dir.join(&staged.file_name);
        publish_file(&staged.file, &staged.temp, &final_path)?;
        Ok(PreparedContent {
            reference: StoredContentRef {
                relative_path: staged.file_name,
                sha256: digest,
                bytes: staged.bytes,
            },
            path: final_path,
            file: staged.file,
            append_may_have_started: false,
            reservation: None,
            images: None,
        })
    }

    pub async fn load(&self, reference: &StoredContentRef) -> ChatResult<Vec<Value>> {
        self.load_sync(reference)
    }

    /// Synchronously load staged JSON content blocks after checking sidecar size/hash.
    pub fn load_blocks_sync(&self, reference: &StoredContentRef) -> ChatResult<Vec<Value>> {
        const MAX_SYNC_BLOCK_BYTES: u64 = 16 * 1024 * 1024;
        if reference.bytes > MAX_SYNC_BLOCK_BYTES {
            return Err(damaged());
        }
        self.load_sync(reference)
    }

    /// Recover the authored text of a legacy client message from its verified sidecar.
    pub fn load_user_text_sync(&self, reference: &StoredContentRef) -> ChatResult<Option<String>> {
        let blocks = self.load_blocks_sync(reference)?;
        let mut text = String::new();
        for block in &blocks {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            if let Some(chunk) = block
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
        Ok((!text.trim().is_empty()).then_some(text))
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
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
            _ => return Err(damaged()),
        }
        let path = self.resolve(reference)?;
        reject_symlinked_or_non_dir_parents(&self.dir, &reference.relative_path)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
            _ => return Err(damaged()),
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(&path).map_err(|_| damaged())?;
        let meta = file.metadata().map_err(|_| damaged())?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != reference.bytes {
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

pub(crate) fn transcript_tail_is_torn(session: &Path) -> ChatResult<bool> {
    let mut file = match File::open(session) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "transcript is not a regular file",
        )
        .into());
    }
    Ok(probe_transcript_tail(&mut file, metadata.len())?)
}

fn probe_transcript_tail(file: &mut File, length: u64) -> io::Result<bool> {
    let mut last = *b"\n";
    if let Some(offset) = length.checked_sub(1) {
        file.seek(io::SeekFrom::Start(offset))?;
        file.read_exact(&mut last)?;
    }
    // A size change during the probe is not a reason to sweep any sidecars.
    Ok(last != *b"\n" || file.metadata()?.len() != length)
}

pub(crate) fn reject_uncommitted(prepared: PreparedContent) -> PromptInsertError {
    match prepared.reclaim() {
        Ok(()) => PromptInsertError::NotInserted,
        Err(_) => PromptInsertError::NotInsertedCleanupUnconfirmed,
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

fn reject_symlinked_or_non_dir_parents(dir: &Path, relative: &str) -> ChatResult<()> {
    let components: Vec<_> = Path::new(relative)
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    if components.is_empty() {
        return Err(damaged());
    }
    let mut current = dir.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        let Component::Normal(part) = component else {
            return Err(damaged());
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
            _ => return Err(damaged()),
        }
    }
    Ok(())
}

fn write_staged_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(SIDECAR_FILE_MODE);
    }
    // A failed open has no cleanup authority over an existing path.
    let mut file = options.open(path)?;
    let result = tighten_staged_mode(&file)
        .and_then(|()| write(&mut file))
        .and_then(|()| file.sync_all())
        .and_then(|()| file.rewind());
    if let Err(error) = result {
        remove_file_link(&file, path)
            .and_then(|()| crate::persist::sync_parent_dir(path))
            .map_err(|_| {
                io::Error::other("client content staging rollback could not be confirmed")
            })?;
        return Err(error);
    }
    Ok(file)
}

fn read_staged_bytes(file: &mut File, expected_bytes: u64) -> ChatResult<Vec<u8>> {
    let size = usize::try_from(expected_bytes).map_err(|_| ChatError::ContentBudgetExceeded)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    bytes.resize(size, 0);
    if let Err(error) = file.read_exact(&mut bytes) {
        return match error.kind() {
            io::ErrorKind::UnexpectedEof => Err(staged_hash_mismatch()),
            _ => Err(error.into()),
        };
    }
    match file.read_exact(&mut [0]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(bytes),
        Err(error) => Err(error.into()),
        Ok(()) => Err(staged_hash_mismatch()),
    }
}

fn staged_hash_mismatch() -> ChatError {
    ChatError::PersistenceFailed("client content hash mismatch".into())
}

fn tighten_staged_mode(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(SIDECAR_FILE_MODE))?;
    }
    let _ = file;
    Ok(())
}

fn publish_file(file: &File, temp: &Path, final_path: &Path) -> ChatResult<()> {
    let publish = (|| {
        if let Some(parent) = final_path.parent() {
            crate::persist::ensure_private_session_dir(parent)?;
        }
        verify_file_link(file, temp)?;
        tighten_staged_mode(file)?;
        install_file(temp, final_path)
    })();
    if let Err(error) = publish {
        let _ = remove_file_link(file, temp);
        return Err(error.into());
    }
    // Successful installation is the point at which we can roll back the new name.
    let commit = verify_file_link(file, final_path)
        .and_then(|()| remove_file_link(file, temp))
        .and_then(|()| crate::persist::sync_parent_dir(final_path));
    if let Err(error) = commit {
        let remove_temp = remove_file_link(file, temp);
        let remove_final = remove_file_link(file, final_path);
        let sync_rollback = crate::persist::sync_parent_dir(final_path);
        remove_temp
            .and(remove_final)
            .and(sync_rollback)
            .map_err(|_| {
                ChatError::PersistenceFailed(
                    "client content publication rollback could not be confirmed".into(),
                )
            })?;
        return Err(error.into());
    }
    Ok(())
}

fn install_file(temp: &Path, final_path: &Path) -> io::Result<()> {
    #[cfg(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(target_arch = "aarch64", target_arch = "x86_64")
        )
    ))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let source = CString::new(temp.as_os_str().as_bytes())?;
        let target = CString::new(final_path.as_os_str().as_bytes())?;
        // Both paths are live NUL-terminated strings for the duration of the call.
        #[cfg(target_os = "macos")]
        let result =
            unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Unsupported
            && !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP))
        {
            return Err(error);
        }
    }
    // Hard-link creation also fails when the target already exists. Leave the
    // temporary link for the caller to remove as part of the durable commit.
    std::fs::hard_link(temp, final_path)
}

#[cfg(any(unix, windows))]
pub(crate) fn verify_file_link(file: &File, path: &Path) -> io::Result<()> {
    let current = std::fs::symlink_metadata(path)?;
    let is_matching_file = current.is_file();
    #[cfg(unix)]
    let is_matching_file = is_matching_file && {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        current.dev() == opened.dev() && current.ino() == opened.ino()
    };
    #[cfg(windows)]
    let is_matching_file = is_matching_file && {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        let named_file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        windows_file_identity(file)? == windows_file_identity(&named_file)?
    };
    if is_matching_file {
        Ok(())
    } else {
        Err(io::Error::other("file identity changed"))
    }
}

#[cfg(windows)]
fn windows_file_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    let mut identity = FILE_ID_INFO::default();
    // The file owns the handle, and the output buffer has the layout and size of FILE_ID_INFO.
    let populated = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut identity).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if populated == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((identity.VolumeSerialNumber, identity.FileId.Identifier))
}

#[cfg(not(any(unix, windows)))]
fn verify_file_link(_file: &File, _path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "client content file identity is unavailable",
    ))
}

fn remove_file_link(file: &File, path: &Path) -> io::Result<()> {
    // The private session directory restricts writers. Checking the link and
    // removing it are separate operations.
    match verify_file_link(file, path).and_then(|()| std::fs::remove_file(path)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn reclaim_published_file(file: &File, path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // Preserve the pathname cleanup contract on Windows. A successful
        // delete may be pending until the last handle closes.
        remove_file_link(file, path)
    }
    // The private session directory restricts writers. File identity and the
    // unlink are observed separately.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        remove_file_link(file, path)?;
        if file.metadata()?.nlink() != 0 {
            return Err(io::Error::other(
                "client content still has a filesystem link",
            ));
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    verify_file_link(file, path)
}

macro_rules! define_insert_point_check {
    ($fn_name:ident, $point:ident) => {
        #[cfg(any(test, feature = "test-support"))]
        pub(crate) fn $fn_name(session: &Path) -> bool {
            fault::take(session, fault::InsertPoint::$point)
        }

        #[cfg(not(any(test, feature = "test-support")))]
        #[inline(always)]
        pub(crate) fn $fn_name(_session: &Path) -> bool {
            false
        }
    };
}

define_insert_point_check!(take_prepare_fault, Prepare);
define_insert_point_check!(take_append_fault, Append);
define_insert_point_check!(take_flush_fault, Flush);
define_insert_point_check!(take_receipt_fault, Receipt);

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn pause_after_prefix(session: &Path) {
    fault::pause_after_prefix(session).await;
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) async fn pause_after_prefix(_session: &Path) {}

#[cfg(any(test, feature = "test-support"))]
pub mod fault {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_tail_probe_handles_missing_empty_and_terminated_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        assert!(!transcript_tail_is_torn(&path).unwrap());
        for bytes in [&b""[..], &b"complete\n"[..], &b"complete\r\n"[..]] {
            std::fs::write(&path, bytes).unwrap();
            assert!(!transcript_tail_is_torn(&path).unwrap());
        }
        std::fs::write(&path, b"incomplete").unwrap();
        assert!(transcript_tail_is_torn(&path).unwrap());
        assert!(transcript_tail_is_torn(dir.path()).is_err());
    }

    #[test]
    fn transcript_tail_probe_declines_sweep_after_growth_or_short_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut writer = File::create(&path).unwrap();
        let mut reader = File::open(&path).unwrap();
        let empty_length = reader.metadata().unwrap().len();
        writer.write_all(b"now a torn tail").unwrap();
        assert!(probe_transcript_tail(&mut reader, empty_length).unwrap());

        let length = reader.metadata().unwrap().len();
        writer.set_len(0).unwrap();
        assert!(probe_transcript_tail(&mut reader, length)
            .is_err_and(|error| error.kind() == io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn staging_does_not_replace_an_existing_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sidecar.tmp");
        std::fs::write(&path, b"existing staged content").unwrap();

        let result = write_staged_file(&path, |file| file.write_all(b"new staged content"));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(&path).unwrap(), b"existing staged content");
    }

    #[test]
    fn staging_removes_its_partial_file_on_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sidecar.tmp");
        let result = write_staged_file(&path, |file| {
            file.write_all(b"partial staged content")?;
            Err(io::Error::other("injected stage write failure"))
        });
        assert!(
            matches!(result, Err(error) if error.to_string() == "injected stage write failure")
        );
        assert!(std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_blocks_sync_rejects_symlinked_client_dir() {
        let dir = tempfile::tempdir().unwrap();
        let real_session = dir.path().join("real_session.jsonl");
        let real_store = ClientContentStore::open(&real_session).unwrap();
        let staged = real_store
            .stage(vec![serde_json::json!({"type": "text", "text": "hello"})])
            .await
            .unwrap();
        let prepared = real_store.publish_ready(staged).await.unwrap();

        let alias_session = dir.path().join("alias.jsonl");
        let alias_client_dir = client_dir_for(&alias_session);
        std::os::unix::fs::symlink(client_dir_for(&real_session), &alias_client_dir).unwrap();
        let alias_store = ClientContentStore::open(&alias_session).unwrap();
        assert!(alias_store.load_blocks_sync(&prepared.reference).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_blocks_sync_rejects_intermediate_symlink_and_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let bytes = br#"{"version":1,"blocks":[{"type":"text","text":"outside"}]}"#;
        let outside_file = external.path().join("outside.json");
        std::fs::write(&outside_file, bytes).unwrap();

        let session = dir.path().join("session.jsonl");
        let store = ClientContentStore::open(&session).unwrap();
        let client_dir = client_dir_for(&session);
        std::fs::create_dir_all(&client_dir).unwrap();
        std::os::unix::fs::symlink(external.path(), client_dir.join("sub")).unwrap();

        let sub_ref = StoredContentRef {
            relative_path: "sub/outside.json".into(),
            sha256: sha256_hex(bytes),
            bytes: bytes.len() as u64,
        };
        assert!(
            store.load_blocks_sync(&sub_ref).is_err(),
            "intermediate symlinked directory inside client dir must be rejected"
        );

        let fifo_path = client_dir.join("pipe.json");
        let fifo_cstr =
            std::ffi::CString::new(fifo_path.as_os_str().to_string_lossy().as_bytes()).unwrap();
        let mkfifo_rc = unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) };
        assert_eq!(mkfifo_rc, 0, "mkfifo must succeed");
        let fifo_ref = StoredContentRef {
            relative_path: "pipe.json".into(),
            sha256: sha256_hex(b""),
            bytes: 0,
        };
        assert!(
            store.load_blocks_sync(&fifo_ref).is_err(),
            "non-regular FIFO must fail without blocking"
        );
    }
}
