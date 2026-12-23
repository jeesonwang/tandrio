#[cfg(any(test, feature = "test-support"))]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(unix, test, feature = "test-support"))]
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Mutex, OnceLock};
#[cfg(any(test, feature = "test-support"))]
use std::time::Duration;

use crate::ChatError;
use crate::ChatResult;

/// Advisory lock for one history file.
///
/// The anchor is a sibling of the JSONL, not the JSONL inode. Rewrites rename
/// the transcript; they must not replace this file, or a second open could lock
/// a new inode while the writer still holds the old one.
pub struct SessionWriteLease {
    file: std::fs::File,
    path: PathBuf,
    #[cfg(unix)]
    images: std::sync::Mutex<ImageAdmission>,
}

#[cfg(unix)]
#[derive(Default)]
struct ImageAdmission {
    active: usize,
    deleting: bool,
}

#[cfg(unix)]
pub(crate) struct ImageStagingPermit {
    lease: Arc<SessionWriteLease>,
}

#[cfg(unix)]
impl ImageStagingPermit {
    #[cfg(test)]
    pub(crate) fn lease(&self) -> &Arc<SessionWriteLease> {
        &self.lease
    }
}

#[cfg(unix)]
impl Drop for ImageStagingPermit {
    fn drop(&mut self) {
        let mut images = self
            .lease
            .images
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        images.active -= 1;
    }
}

#[cfg(unix)]
pub(crate) struct ImageDeleteAdmission<'a> {
    lease: &'a SessionWriteLease,
    committed: bool,
}

#[cfg(unix)]
impl ImageDeleteAdmission<'_> {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

#[cfg(unix)]
impl Drop for ImageDeleteAdmission<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.lease
                .images
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .deleting = false;
        }
    }
}

impl SessionWriteLease {
    #[cfg(unix)]
    pub(crate) fn image_staging_permit(self: Arc<Self>) -> Option<ImageStagingPermit> {
        {
            let mut images = self
                .images
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if images.deleting {
                return None;
            }
            images.active = images.active.checked_add(1)?;
        }
        Some(ImageStagingPermit { lease: self })
    }

    #[cfg(unix)]
    pub(crate) fn begin_image_delete(&self) -> ChatResult<ImageDeleteAdmission<'_>> {
        let mut images = self
            .images
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if images.active != 0 || images.deleting {
            return Err(crate::ChatError::ConcurrentMutation);
        }
        images.deleting = true;
        Ok(ImageDeleteAdmission {
            lease: self,
            committed: false,
        })
    }

    #[cfg(unix)]
    pub(crate) fn retained_image_lease_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.path.capacity())
            .saturating_add(2 * std::mem::size_of::<usize>())
    }

    pub(crate) fn session_path(&self) -> &Path {
        &self.path
    }

    /// Lock `path`'s stable anchor. An existing lock file is not contention;
    /// only a live `flock` is. Same-process re-entry on a new descriptor fails.
    pub fn acquire(path: &Path) -> ChatResult<Self> {
        let lock_path = session_write_lock_path(path);
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(&lock_path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(ChatError::PersistenceFailed(
                "session writer lock must be a regular file".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            use std::os::unix::io::AsRawFd;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || matches!(err.raw_os_error(), Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK)
                {
                    return Err(ChatError::WriterActive);
                }
                return Err(err.into());
            }
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
            #[cfg(unix)]
            images: std::sync::Mutex::new(ImageAdmission::default()),
        })
    }
}

impl Drop for SessionWriteLease {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

/// `<id>.jsonl` -> `<id>.jsonl.writer.lock`. Never unlinked while a writer lives.
pub fn session_write_lock_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".writer.lock");
    session.with_file_name(name)
}

/// Probe the existing anchor without creating it or changing its permissions.
/// Drop the descriptor immediately so a slow transcript scan never holds a lock.
pub(crate) fn writer_is_idle(session: &Path) -> bool {
    let file =
        match crate::persist::open_existing_writable_regular(&session_write_lock_path(session)) {
            Ok(file) => file,
            Err(err) => return err.kind() == std::io::ErrorKind::NotFound,
        };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: file owns this descriptor for the duration of the call.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) == 0 }
    }
    #[cfg(not(unix))]
    {
        drop(file);
        true
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WriterPause {
    NativeAppend,
    NativeAppendResult,
    RecoveryRepair,
    Rewind,
    Rewrite,
    /// Test the window after authorization was checked but before rename.
    RewriteAfterPrecondition,
    /// Test a turn claim held while the committed rename is still pending.
    RewriteAfterAdmission,
    /// Test the replacement writer installed after the committed rename.
    WaitingWriterInstalled,
    HistoryWrite,
    HistoryStreamWrite,
    HistoryTempFlush,
    HistoryBootstrap,
    HistoryClose,
    HistoryJoin,
    #[cfg(test)]
    ImageUnlink,
    #[cfg(test)]
    ImageUnlinkComplete,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
struct PauseShared {
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

#[cfg(any(test, feature = "test-support"))]
pub struct WriterPauseGate {
    shared: PauseShared,
}

#[cfg(any(test, feature = "test-support"))]
impl WriterPauseGate {
    pub async fn wait_entered(&self) {
        while !self.shared.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn release(&self) {
        self.shared.release.store(true, Ordering::SeqCst);
    }
}

/// Test seam. Production writers call [`pause_if_armed`] and continue when no
/// gate is armed for that exact session path.
#[cfg(any(test, feature = "test-support"))]
pub fn arm_writer_pause_for_test(session: &Path, point: WriterPause) -> WriterPauseGate {
    let shared = PauseShared {
        entered: Arc::new(AtomicBool::new(false)),
        release: Arc::new(AtomicBool::new(false)),
    };
    gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert((session.to_path_buf(), point), shared.clone());
    WriterPauseGate { shared }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn pause_if_armed(session: &Path, point: WriterPause) {
    let shared = gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&(session.to_path_buf(), point));
    let Some(shared) = shared else {
        return;
    };
    shared.entered.store(true, Ordering::SeqCst);
    while !shared.release.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A real direct writer can block here without involving the caller runtime.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn pause_if_armed_blocking(session: &Path, point: WriterPause) {
    let shared = gates()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&(session.to_path_buf(), point));
    if let Some(shared) = shared {
        shared.entered.store(true, Ordering::SeqCst);
        while !shared.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn gates() -> &'static Mutex<HashMap<(PathBuf, WriterPause), PauseShared>> {
    static GATES: OnceLock<Mutex<HashMap<(PathBuf, WriterPause), PauseShared>>> = OnceLock::new();
    GATES.get_or_init(|| Mutex::new(HashMap::new()))
}

macro_rules! define_async_pause_hook {
    ($fn_name:ident, $variant:ident) => {
        #[cfg(any(test, feature = "test-support"))]
        pub(crate) async fn $fn_name(session: &Path) {
            pause_if_armed(session, WriterPause::$variant).await;
        }

        #[cfg(not(any(test, feature = "test-support")))]
        #[inline(always)]
        pub(crate) async fn $fn_name(_session: &Path) {}
    };
}

macro_rules! define_blocking_pause_hook {
    ($fn_name:ident, $variant:ident) => {
        #[cfg(any(test, feature = "test-support"))]
        pub(crate) fn $fn_name(session: &Path) {
            pause_if_armed_blocking(session, WriterPause::$variant);
        }

        #[cfg(not(any(test, feature = "test-support")))]
        #[inline(always)]
        pub(crate) fn $fn_name(_session: &Path) {}
    };
}

define_async_pause_hook!(pause_native_append, NativeAppend);
define_async_pause_hook!(pause_native_append_result, NativeAppendResult);
define_async_pause_hook!(pause_recovery_repair, RecoveryRepair);
define_async_pause_hook!(pause_rewind, Rewind);
define_async_pause_hook!(pause_rewrite, Rewrite);
define_async_pause_hook!(pause_rewrite_after_precondition, RewriteAfterPrecondition);
define_async_pause_hook!(pause_rewrite_after_admission, RewriteAfterAdmission);
define_async_pause_hook!(pause_waiting_writer_installed, WaitingWriterInstalled);
define_blocking_pause_hook!(pause_history_write, HistoryWrite);
define_blocking_pause_hook!(pause_history_stream_write, HistoryStreamWrite);
define_blocking_pause_hook!(pause_history_temp_flush, HistoryTempFlush);
define_blocking_pause_hook!(pause_history_bootstrap, HistoryBootstrap);
define_blocking_pause_hook!(pause_history_close, HistoryClose);
define_blocking_pause_hook!(pause_history_join, HistoryJoin);
