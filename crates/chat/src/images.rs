use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use protocol::{extension_for_mime, FittedImage};

#[cfg(unix)]
mod recovery;

const UNAVAILABLE: &str = "image storage unavailable";
const FULL: &str = "image storage full";
pub(crate) const CLEANUP_UNCONFIRMED: &str = "image cleanup unconfirmed";
/// Logical length of regular files (`metadata.len()` / `st_size`), not allocated blocks.
const QUOTA_BYTES: u64 = 256 * 1024 * 1024;
const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

/// Directory beside the session JSONL: `s.jsonl` becomes `s.jsonl.images`.
pub fn image_dir_for(session_path: &Path) -> PathBuf {
    let file_name = session_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    session_path.with_file_name(format!("{file_name}.images"))
}

/// Newly created images that no durable user row references yet.
/// The guard follows the content transaction; only a proven rejection removes them.
pub struct StagedImages {
    store: std::sync::Arc<SessionImageStore>,
    #[cfg(unix)]
    images: Vec<StagedImage>,
    #[cfg(unix)]
    recovery: Option<recovery::ActiveImages>,
    // Keep the existing history lease until the guard has handed off or
    // retired its images. Pending records do not keep this lease.
    #[cfg(unix)]
    staging_permit: Option<crate::lease::ImageStagingPermit>,
    #[cfg(not(unix))]
    paths: Vec<PathBuf>,
}
impl StagedImages {
    pub fn new(store: std::sync::Arc<SessionImageStore>) -> Self {
        Self {
            store,
            #[cfg(unix)]
            images: Vec::new(),
            #[cfg(unix)]
            recovery: None,
            #[cfg(unix)]
            staging_permit: None,
            #[cfg(not(unix))]
            paths: Vec::new(),
        }
    }

    #[cfg(unix)]
    pub fn with_cleanup_budget(mut self, budget: std::sync::Arc<protocol::ContentBudget>) -> Self {
        self.recovery
            .get_or_insert_with(|| recovery::ActiveImages::new(budget));
        self
    }

    #[cfg(not(unix))]
    pub fn with_cleanup_budget(self, _budget: std::sync::Arc<protocol::ContentBudget>) -> Self {
        self
    }

    #[cfg(unix)]
    pub fn store(&mut self, fitted: &FittedImage) -> Result<PathBuf, &'static str> {
        if let Some(recovery) = self.recovery.as_mut() {
            let permit = self.store.live_staging_permit()?;
            let result = recovery.store(&self.store, fitted);
            if result.is_ok() && self.staging_permit.is_none() {
                self.staging_permit = permit;
            }
            // On error this clone stays live until synchronous cleanup or
            // transfer of the failed record has finished.
            return result;
        }
        let dir = self
            .store
            .dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (path, image) = store_locked(&dir, &self.store.path, fitted, |_| {})?;
        self.images.push(image);
        Ok(path)
    }

    #[cfg(not(unix))]
    pub fn store(&mut self, fitted: &FittedImage) -> Result<PathBuf, &'static str> {
        let path = self.store.store(fitted)?;
        self.paths.push(path.clone());
        Ok(path)
    }

    pub fn reclaim(mut self) -> Result<(), &'static str> {
        self.reclaim_images()
    }

    fn reclaim_images(&mut self) -> Result<(), &'static str> {
        #[cfg(unix)]
        {
            let mut result = self
                .recovery
                .as_mut()
                .map(recovery::ActiveImages::reclaim)
                .unwrap_or(Ok(()));
            for image in self.images.drain(..) {
                if self.store.remove_staged(&image).is_err() {
                    result = Err(CLEANUP_UNCONFIRMED);
                }
            }
            result
        }
        #[cfg(not(unix))]
        if self.paths.drain(..).count() == 0 {
            Ok(())
        } else {
            Err(CLEANUP_UNCONFIRMED)
        }
    }

    pub(crate) fn retain_for_possible_append(&mut self, append_may_have_started: bool) {
        #[cfg(unix)]
        {
            self.images.clear();
            if let Some(recovery) = self.recovery.as_mut().filter(|_| append_may_have_started) {
                recovery.disarm();
            }
        }
        #[cfg(not(unix))]
        {
            let _ = append_may_have_started;
            self.paths.clear();
        }
    }
}
impl Drop for StagedImages {
    fn drop(&mut self) {
        let _ = self.reclaim_images();
    }
}

/// Fitted images for one session file.
///
/// The directory descriptor is opened `O_NOFOLLOW` and kept. Quota accounting
/// through rename is serialized on that handle, so a later symlink at the
/// directory path cannot redirect a write.
#[derive(Debug)]
pub struct SessionImageStore {
    path: PathBuf,
    dir: Mutex<OpenedDir>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    writer: Option<ImageWriter>,
}

#[cfg(unix)]
#[derive(Debug)]
struct ImageWriter {
    supervisor: std::sync::Weak<crate::actor::WriterSupervisor>,
    retained_bytes: usize,
}

#[cfg(unix)]
struct StagedImage {
    file: File,
    name: std::ffi::CString,
}

#[cfg(unix)]
#[derive(Debug)]
struct OpenedDir(File);

#[cfg(not(unix))]
#[derive(Debug)]
struct OpenedDir;

impl SessionImageStore {
    pub fn open(session_path: &Path) -> Result<Self, &'static str> {
        let path = image_dir_for(session_path);
        let dir = open_image_dir(&path)?;
        #[cfg(unix)]
        let identity = directory_identity(&dir.0).map_err(|_| UNAVAILABLE)?;
        Ok(Self {
            path,
            dir: Mutex::new(dir),
            #[cfg(unix)]
            identity,
            #[cfg(unix)]
            writer: None,
        })
    }

    #[cfg(unix)]
    pub(crate) fn open_for_writer(
        session_path: &Path,
        writer: &std::sync::Arc<crate::actor::WriterSupervisor>,
    ) -> Result<Self, &'static str> {
        let lease = writer.image_staging_lease().ok_or(UNAVAILABLE)?;
        let retained_bytes = lease
            .retained_image_lease_bytes()
            .saturating_add(std::mem::size_of::<crate::actor::WriterSupervisor>())
            .saturating_add(2 * std::mem::size_of::<usize>());
        let _permit = lease.image_staging_permit().ok_or(UNAVAILABLE)?;
        let mut store = Self::open(session_path)?;
        store.writer = Some(ImageWriter {
            supervisor: std::sync::Arc::downgrade(writer),
            retained_bytes,
        });
        Ok(store)
    }

    #[cfg(unix)]
    fn live_staging_permit(
        &self,
    ) -> Result<Option<crate::lease::ImageStagingPermit>, &'static str> {
        self.writer
            .as_ref()
            .map(|writer| {
                writer
                    .supervisor
                    .upgrade()
                    .and_then(|supervisor| supervisor.image_staging_lease())
                    .and_then(crate::SessionWriteLease::image_staging_permit)
                    .ok_or(UNAVAILABLE)
            })
            .transpose()
    }

    pub fn store(&self, fitted: &FittedImage) -> Result<PathBuf, &'static str> {
        let dir = self
            .dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(unix)]
        {
            store_locked(&dir, &self.path, fitted, |_| {}).map(|(path, _)| path)
        }
        #[cfg(not(unix))]
        store_locked(&dir, &self.path, fitted)
    }

    #[cfg(unix)]
    fn remove_staged(&self, image: &StagedImage) -> io::Result<()> {
        let dir = self.dir.lock().unwrap_or_else(|error| error.into_inner());
        remove_staged_file(&dir.0, &image.file, &image.name)
    }
}

impl tools::ImageStore for SessionImageStore {
    fn store_fitted(&self, fitted: &FittedImage) -> Result<PathBuf, String> {
        self.store(fitted).map_err(String::from)
    }
}

fn quota_allows(used: u64, incoming: u64) -> bool {
    match used.checked_add(incoming) {
        Some(total) => total <= QUOTA_BYTES,
        None => false,
    }
}

fn ensure_real_directory(path: &Path) -> Result<(), &'static str> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                Err(UNAVAILABLE)
            } else {
                Ok(())
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_image_dir(path),
        Err(_) => Err(UNAVAILABLE),
    }
}

fn create_image_dir(path: &Path) -> Result<(), &'static str> {
    match create_private_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => Ok(()),
                _ => Err(UNAVAILABLE),
            }
        }
        Err(_) => Err(UNAVAILABLE),
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(DIR_MODE).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir(path)
}

#[cfg(unix)]
fn open_image_dir(path: &Path) -> Result<OpenedDir, &'static str> {
    ensure_real_directory(path)?;
    let file = open_dir_nofollow(path).map_err(|_| UNAVAILABLE)?;
    set_file_mode(&file, DIR_MODE).map_err(|_| UNAVAILABLE)?;
    Ok(OpenedDir(file))
}

#[cfg(not(unix))]
fn open_image_dir(path: &Path) -> Result<OpenedDir, &'static str> {
    ensure_real_directory(path)?;
    Ok(OpenedDir)
}

#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(unix)]
fn directory_identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(unix)]
fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = file.metadata()?.permissions();
    perms.set_mode(mode);
    file.set_permissions(perms)
}

#[cfg(unix)]
fn store_locked(
    dir: &OpenedDir,
    dir_path: &Path,
    fitted: &FittedImage,
    retain_unconfirmed: impl FnOnce(StagedImage),
) -> Result<(PathBuf, StagedImage), &'static str> {
    let ext = extension_for_mime(fitted.mime).ok_or(UNAVAILABLE)?;
    let used = sum_regular_file_lengths(&dir.0).map_err(|_| UNAVAILABLE)?;
    if !quota_allows(used, fitted.bytes.len() as u64) {
        return Err(FULL);
    }

    let id = uuid::Uuid::now_v7();
    let tmp_name = format!("{id}.tmp");
    let final_name = format!("{id}{ext}");
    let path = dir_path.join(&final_name);
    let tmp_c = std::ffi::CString::new(tmp_name).map_err(|_| UNAVAILABLE)?;
    let final_c = std::ffi::CString::new(final_name.clone()).map_err(|_| UNAVAILABLE)?;
    let mut file = match create_exclusive(&dir.0, &tmp_c) {
        Ok(file) => file,
        Err(_) => return Err(UNAVAILABLE),
    };
    let written = set_file_mode(&file, FILE_MODE)
        .and_then(|()| write_and_rename(&dir.0, &mut file, &tmp_c, &final_c, &fitted.bytes));
    if written.is_err() {
        if remove_staged_file(&dir.0, &file, &tmp_c).is_err() {
            retain_unconfirmed(StagedImage { file, name: tmp_c });
            return Err(CLEANUP_UNCONFIRMED);
        }
        return Err(UNAVAILABLE);
    }
    Ok((
        path,
        StagedImage {
            file,
            name: final_c,
        },
    ))
}

#[cfg(not(unix))]
fn store_locked(
    dir: &OpenedDir,
    dir_path: &Path,
    fitted: &FittedImage,
) -> Result<PathBuf, &'static str> {
    let _ = dir;
    let ext = extension_for_mime(fitted.mime).ok_or(UNAVAILABLE)?;
    let used = sum_path_lengths(dir_path).map_err(|_| UNAVAILABLE)?;
    if !quota_allows(used, fitted.bytes.len() as u64) {
        return Err(FULL);
    }
    let id = uuid::Uuid::now_v7();
    let tmp_name = format!("{id}.tmp");
    let final_name = format!("{id}{ext}");
    let tmp_path = dir_path.join(&tmp_name);
    let final_path = dir_path.join(&final_name);
    if write_new_file_or_cleanup(&tmp_path, &fitted.bytes).is_err() {
        return Err(UNAVAILABLE);
    }
    if std::fs::rename(&tmp_path, &final_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(UNAVAILABLE);
    }
    Ok(final_path)
}

#[cfg(not(unix))]
fn sum_path_lengths(dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

#[cfg(any(not(unix), test))]
fn write_new_file_or_cleanup(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let result = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(unix)]
fn create_exclusive(dir: &File, name: &std::ffi::CStr) -> io::Result<File> {
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    let open = |access| {
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                access | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                FILE_MODE as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly opened descriptor, or this function already returned.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    };
    #[cfg(target_os = "macos")]
    // On macOS a write-only descriptor can report ENOENT after the last
    // alias is removed. A read-write descriptor can still observe nlink=0.
    // Preserve write-only creation when a directory policy denies read access.
    match open(libc::O_RDWR) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => open(libc::O_WRONLY),
        result => result,
    }
    #[cfg(not(target_os = "macos"))]
    open(libc::O_WRONLY)
}

#[cfg(unix)]
fn write_and_rename(
    dir: &File,
    file: &mut File,
    tmp_name: &std::ffi::CStr,
    final_name: &std::ffi::CStr,
    bytes: &[u8],
) -> io::Result<()> {
    file.write_all(bytes)?;
    file.flush()?;
    rename_at(dir, tmp_name, final_name)
}

#[cfg(unix)]
fn rename_at(dir: &File, from: &std::ffi::CStr, to: &std::ffi::CStr) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc =
        unsafe { libc::renameat(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr()) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn unlink_at(dir: &File, name: &std::ffi::CStr) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn sum_regular_file_lengths(dir: &File) -> io::Result<u64> {
    use std::os::unix::io::AsRawFd;
    let dirfd = dir.as_raw_fd();
    let scan_fd = open_scan_dir(dirfd)?;
    let dirp = unsafe { libc::fdopendir(scan_fd) };
    if dirp.is_null() {
        unsafe { libc::close(scan_fd) };
        return Err(io::Error::last_os_error());
    }
    // `fdopendir` owns `scan_fd` and `closedir` releases it.
    let _stream = DirStream(dirp);
    let mut total = 0u64;
    loop {
        clear_errno();
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let err = read_errno();
            if err == 0 {
                return Ok(total);
            }
            return Err(io::Error::from_raw_os_error(err));
        }
        // SAFETY: `readdir` returns a NUL-terminated `d_name` valid until the next call.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if let Some(len) = regular_file_len(dirfd, name)? {
            total = total.saturating_add(len);
        }
    }
}

#[cfg(unix)]
fn open_scan_dir(dirfd: i32) -> io::Result<i32> {
    let fd = unsafe {
        libc::openat(
            dirfd,
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

#[cfg(unix)]
struct DirStream(*mut libc::DIR);

#[cfg(unix)]
impl Drop for DirStream {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                libc::closedir(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

#[cfg(unix)]
fn regular_file_len(dirfd: i32, name: &std::ffi::CStr) -> io::Result<Option<u64>> {
    let st = stat_at(dirfd, name)?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Ok(None);
    }
    if st.st_size < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative file length",
        ));
    }
    Ok(Some(st.st_size as u64))
}

#[cfg(unix)]
fn stat_at(dirfd: i32, name: &std::ffi::CStr) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(unix)]
fn remove_staged_file(dir: &File, file: &File, name: &std::ffi::CStr) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;

    // The directory and store lock coordinate ordinary writers. These calls
    // do not establish atomic identity-conditioned unlink.
    fn stat_field(value: impl Into<i128>) -> u64 {
        value.into() as u64
    }
    let owned = file.metadata()?;
    if owned.nlink() == 0 {
        return Ok(());
    }
    match stat_at(dir.as_raw_fd(), name) {
        Ok(named) => {
            if (named.st_mode & libc::S_IFMT) != libc::S_IFREG
                || stat_field(named.st_dev) != owned.dev()
                || stat_field(named.st_ino) != owned.ino()
            {
                return Err(io::Error::other(CLEANUP_UNCONFIRMED));
            }
            unlink_at(dir, name)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if file.metadata()?.nlink() != 0 {
        return Err(io::Error::other(CLEANUP_UNCONFIRMED));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn retry_rejected_images(session: &Path) -> io::Result<()> {
    recovery::retry_for_dir(&image_dir_for(session))
}

#[cfg(unix)]
pub(crate) fn settle_deleted_images(image_dir: Option<&Path>, child_tree: Option<&Path>) {
    recovery::settle_deleted_dirs(image_dir, child_tree);
}

#[cfg(unix)]
fn clear_errno() {
    unsafe {
        *errno_location() = 0;
    }
}

#[cfg(unix)]
fn read_errno() -> i32 {
    unsafe { *errno_location() }
}

#[cfg(unix)]
fn errno_location() -> *mut libc::c_int {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    unsafe {
        libc::__error()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use protocol::fit_image;

    use super::{image_dir_for, SessionImageStore};
    use crate::remove_session_artifacts;

    const QUOTA_BYTES: u64 = 256 * 1024 * 1024;

    #[cfg(unix)]
    #[tokio::test]
    async fn writer_bound_image_store_clones_the_existing_lease() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("session.jsonl");
        let chat = crate::ChatStateHandle::spawn(path, "sys".into())
            .await
            .unwrap();
        let store = chat.image_store().unwrap();
        let permit = store.live_staging_permit().unwrap().unwrap();
        let supervisor = store.writer.as_ref().unwrap().supervisor.upgrade().unwrap();
        assert!(supervisor.image_staging_shares_lease(permit.lease()));
        drop(permit);
        chat.shutdown_history().await.unwrap();
        assert!(store.live_staging_permit().is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn running_delete_blocks_staging_before_its_physical_unlink() {
        use crate::lease::{arm_writer_pause_for_test, WriterPause, WriterPauseGate};
        use std::time::Duration;

        struct ReleaseOnDrop(WriterPauseGate);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.release();
            }
        }

        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("session.jsonl");
        let chat = crate::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let store = chat.image_store().unwrap();
        let root = image_dir_for(&path);
        let gate = ReleaseOnDrop(arm_writer_pause_for_test(&root, WriterPause::ImageUnlink));
        let delete = tokio::spawn(async move { chat.delete().await });
        tokio::time::timeout(Duration::from_secs(2), gate.0.wait_entered())
            .await
            .unwrap();

        let budget = protocol::ContentBudget::new(1, 4096);
        let mut images = super::StagedImages::new(store).with_cleanup_budget(budget.clone());
        let image = protocol::FittedImage {
            bytes: vec![1],
            mime: "image/png",
            width: 1,
            height: 1,
            decoded_width: 1,
            decoded_height: 1,
        };
        assert!(images.store(&image).is_err());
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        gate.0.release();
        tokio::time::timeout(Duration::from_secs(2), delete)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_tracking_respects_existing_budget_before_file_creation() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let store = std::sync::Arc::new(SessionImageStore::open(&session).unwrap());
        let image = protocol::FittedImage {
            bytes: b"image-fixture".to_vec(),
            mime: "image/png",
            width: 1,
            height: 1,
            decoded_width: 1,
            decoded_height: 1,
        };
        let budget = protocol::ContentBudget::new(1, 4096);
        let prior = budget.try_reserve(1, 4096).unwrap();
        let mut staged = super::StagedImages::new(store).with_cleanup_budget(budget.clone());

        assert_eq!(staged.store(&image).unwrap_err(), "content budget exceeded");
        assert!(std::fs::read_dir(image_dir_for(&session))
            .unwrap()
            .next()
            .is_none());
        let other_session = dir.path().join("other.jsonl");
        let other_store = std::sync::Arc::new(SessionImageStore::open(&other_session).unwrap());
        let other_budget = protocol::ContentBudget::new(1, 4096);
        let mut other =
            super::StagedImages::new(other_store).with_cleanup_budget(other_budget.clone());
        let other_path = other.store(&image).unwrap();
        assert!(other_path.is_file());
        assert_ne!(other_budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().bytes, 4096);
        other.reclaim().unwrap();
        assert_eq!(other_budget.snapshot().bytes, 0);
        drop(prior);
        let path = staged.store(&image).unwrap();
        assert!(path.is_file());
        assert_ne!(budget.snapshot().bytes, 0);
        staged.reclaim().unwrap();
        assert!(!path.exists());
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn image_temp_creation_collision_preserves_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.tmp");
        std::fs::write(&path, b"existing test bytes").unwrap();
        let error = super::write_new_file_or_cleanup(&path, b"new test bytes").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(path).unwrap(), b"existing test bytes");
    }

    #[cfg(unix)]
    #[test]
    fn image_exclusive_creation_does_not_replace_existing_entry() {
        let home = tempfile::tempdir().unwrap();
        let dir = super::open_dir_nofollow(home.path()).unwrap();
        let existing = home.path().join("existing.tmp");
        std::fs::write(&existing, b"original image bytes").unwrap();

        let error = super::create_exclusive(&dir, c"existing.tmp").unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing).unwrap(), b"original image bytes");
    }

    #[test]
    fn image_temp_creation_writes_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.tmp");
        super::write_new_file_or_cleanup(&path, b"new test bytes").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new test bytes");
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

    fn session_file(dir: &tempfile::TempDir) -> PathBuf {
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, b"").unwrap();
        session
    }

    #[tokio::test]
    async fn store_is_atomic_and_private_and_delete_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, b"").unwrap();
        let store = SessionImageStore::open(&session).unwrap();
        let fitted = fit_image(&tiny_png()).unwrap();
        let path = store.store(&fitted).unwrap();
        assert_eq!(path.parent().unwrap(), image_dir_for(&session));
        assert_eq!(std::fs::read(&path).unwrap(), fitted.bytes);
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(".png"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        remove_session_artifacts(&session).await.unwrap();
        assert!(!image_dir_for(&session).exists());
        remove_session_artifacts(&session).await.unwrap();
    }

    #[test]
    fn store_reports_full_without_removing_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let store = SessionImageStore::open(&session).unwrap();
        let image_dir = image_dir_for(&session);
        let existing = image_dir.join("existing.bin");
        let file = std::fs::File::create(&existing).unwrap();
        file.set_len(QUOTA_BYTES).unwrap();
        drop(file);

        let fitted = fit_image(&tiny_png()).unwrap();
        let error = store.store(&fitted).unwrap_err();
        assert_eq!(error, "image storage full");
        assert_eq!(std::fs::metadata(&existing).unwrap().len(), QUOTA_BYTES);
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&image_dir).unwrap() {
            names.push(entry.unwrap().file_name());
        }
        assert_eq!(names, vec![std::ffi::OsString::from("existing.bin")]);
    }

    #[cfg(unix)]
    #[test]
    fn open_tightens_existing_permissive_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let image_dir = image_dir_for(&session);
        std::fs::create_dir(&image_dir).unwrap();
        let mut perms = std::fs::metadata(&image_dir).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&image_dir, perms).unwrap();
        let keep = image_dir.join("keep.txt");
        std::fs::write(&keep, b"keep").unwrap();

        SessionImageStore::open(&session).unwrap();

        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");
        assert_eq!(
            std::fs::metadata(&image_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_symlink_image_directory() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let target = dir.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let image_dir = image_dir_for(&session);
        std::os::unix::fs::symlink(&target, &image_dir).unwrap();

        let error = SessionImageStore::open(&session).unwrap_err();

        assert_eq!(error, "image storage unavailable");
        assert!(std::fs::symlink_metadata(&image_dir)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn store_keeps_writes_in_opened_directory_after_symlink_swap() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let store = SessionImageStore::open(&session).unwrap();
        let image_dir = image_dir_for(&session);
        let real = dir.path().join("real-images");
        std::fs::rename(&image_dir, &real).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &image_dir).unwrap();

        let fitted = fit_image(&tiny_png()).unwrap();
        let stored = store.store(&fitted).unwrap();
        let name = stored.file_name().unwrap();

        assert_eq!(stored.parent().unwrap(), image_dir.as_path());
        assert!(std::fs::symlink_metadata(&stored).is_err());
        assert_eq!(std::fs::read(real.join(name)).unwrap(), fitted.bytes);
        assert!(
            std::fs::read_dir(&outside).unwrap().next().is_none(),
            "write followed the swapped symlink"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&real)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn concurrent_stores_cannot_exceed_quota() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let store = SessionImageStore::open(&session).unwrap();
        let fitted = fit_image(&tiny_png()).unwrap();
        let image_dir = image_dir_for(&session);
        let existing = image_dir.join("existing.bin");
        let file = std::fs::File::create(&existing).unwrap();
        let room = QUOTA_BYTES - fitted.bytes.len() as u64;
        file.set_len(room).unwrap();
        drop(file);

        let (left, right) = std::thread::scope(|scope| {
            let first = scope.spawn(|| store.store(&fitted));
            let second = scope.spawn(|| store.store(&fitted));
            (first.join().unwrap(), second.join().unwrap())
        });

        let mut stored = 0;
        let mut rejected = 0;
        for result in [&left, &right] {
            match result {
                Ok(_) => stored += 1,
                Err(message) if *message == "image storage full" => rejected += 1,
                Err(message) => panic!("unexpected store error: {message}"),
            }
        }
        assert_eq!(stored, 1, "{left:?} {right:?}");
        assert_eq!(rejected, 1, "{left:?} {right:?}");
        assert_eq!(std::fs::metadata(&existing).unwrap().len(), room);

        let mut total = 0u64;
        for entry in std::fs::read_dir(&image_dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            assert!(
                !name.to_string_lossy().ends_with(".tmp"),
                "left temp file {}",
                entry.path().display()
            );
            let meta = entry.metadata().unwrap();
            assert!(meta.is_file(), "{}", entry.path().display());
            total += meta.len();
        }
        assert!(total <= QUOTA_BYTES, "{total}");
        assert_eq!(total, QUOTA_BYTES);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_session_artifacts_unlinks_image_symlink_without_following() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let target = dir.path().join("real-images");
        std::fs::create_dir(&target).unwrap();
        let kept = target.join("keep.png");
        std::fs::write(&kept, b"png").unwrap();
        let image_dir = image_dir_for(&session);
        std::os::unix::fs::symlink(&target, &image_dir).unwrap();

        remove_session_artifacts(&session).await.unwrap();

        assert!(std::fs::symlink_metadata(&image_dir).is_err());
        assert_eq!(std::fs::read(&kept).unwrap(), b"png");
        remove_session_artifacts(&session).await.unwrap();
    }
}
