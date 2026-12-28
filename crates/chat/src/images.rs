use std::fs::File;
use std::io::{self, Read, Write};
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

/// Pre-commit image ledger beside the session JSONL: `s.jsonl` becomes `s.jsonl.images.pending`.
/// Kept outside `image_dir_for` so `read_dir(image_dir)` only observes image files.
pub fn pending_images_path(session_path: &Path) -> PathBuf {
    let mut name = session_path.file_name().unwrap_or_default().to_os_string();
    name.push(".images.pending");
    session_path.with_file_name(name)
}

/// Newly created images that no durable user row references yet.
/// The guard follows the content transaction; only a proven rejection removes them.
pub struct StagedImages {
    store: std::sync::Arc<SessionImageStore>,
    #[cfg(unix)]
    images: Vec<StagedImage>,
    #[cfg(unix)]
    pending_names: Vec<String>,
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
            pending_names: Vec::new(),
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
            return result.map(|(path, final_name)| {
                self.pending_names.push(final_name);
                path
            });
        }
        let dir = self
            .store
            .dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (path, image) = store_locked(
            &dir,
            &self.store.path,
            Some(&self.store.pending_path),
            fitted,
            |_| {},
        )?;
        if let Ok(final_name) = image.name.to_str() {
            self.pending_names.push(final_name.to_string());
        }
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
            let (mut result, mut removed_names) = self
                .recovery
                .as_mut()
                .map(recovery::ActiveImages::reclaim)
                .unwrap_or((Ok(()), Vec::new()));
            for image in self.images.drain(..) {
                if self.store.remove_staged(&image).is_ok() {
                    if let Ok(name) = image.name.to_str() {
                        removed_names.push(name.to_string());
                    }
                } else {
                    result = Err(CLEANUP_UNCONFIRMED);
                }
            }
            if !removed_names.is_empty() {
                if remove_pending_names(&self.store.pending_path, &removed_names).is_err() {
                    result = Err(CLEANUP_UNCONFIRMED);
                } else {
                    self.pending_names
                        .retain(|name| !removed_names.iter().any(|removed| removed == name));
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
            if append_may_have_started {
                self.images.clear();
                self.pending_names.clear();
                if let Some(recovery) = self.recovery.as_mut() {
                    recovery.disarm();
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = append_may_have_started;
            self.paths.clear();
        }
    }

    pub(crate) fn confirm_committed(&mut self) {
        #[cfg(unix)]
        {
            self.images.clear();
            if let Some(recovery) = self.recovery.as_mut() {
                recovery.disarm();
            }
            let names = std::mem::take(&mut self.pending_names);
            if !names.is_empty() {
                if let Err(error) = remove_pending_names(&self.store.pending_path, &names) {
                    tracing::warn!(
                        error = %error,
                        path = %self.store.pending_path.display(),
                        "failed to clear committed pending image entries"
                    );
                }
            }
        }
        #[cfg(not(unix))]
        {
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
    #[allow(dead_code)]
    pending_path: PathBuf,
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
        let pending_path = pending_images_path(session_path);
        let dir = open_image_dir(&path)?;
        #[cfg(unix)]
        let identity = directory_identity(&dir.0).map_err(|_| UNAVAILABLE)?;
        Ok(Self {
            path,
            pending_path,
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
            store_locked(&dir, &self.path, None, fitted, |_| {}).map(|(path, _)| path)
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
    pending_path: Option<&Path>,
    fitted: &FittedImage,
    retain_unconfirmed: impl FnOnce(StagedImage),
) -> Result<(PathBuf, StagedImage), &'static str> {
    use std::os::unix::fs::MetadataExt;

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
    let mut pending_entry: Option<PendingImageEntry> = None;
    let prepared = set_file_mode(&file, FILE_MODE).and_then(|()| {
        file.write_all(&fitted.bytes)?;
        file.sync_all()?;
        if let Some(pending_path) = pending_path {
            let meta = file.metadata()?;
            let entry = PendingImageEntry {
                file_name: final_name,
                dev: meta.dev(),
                ino: meta.ino(),
                len: fitted.bytes.len() as u64,
                sha256: sha256_hex(&fitted.bytes),
            };
            append_pending_entry(pending_path, &entry)?;
            pending_entry = Some(entry);
        }
        Ok(())
    });
    if prepared.is_err() {
        if remove_staged_file(&dir.0, &file, &tmp_c).is_err() {
            retain_unconfirmed(StagedImage { file, name: tmp_c });
            return Err(CLEANUP_UNCONFIRMED);
        }
        return Err(UNAVAILABLE);
    }
    if rename_at(&dir.0, &tmp_c, &final_c).is_err() {
        let removed = remove_staged_file(&dir.0, &file, &tmp_c);
        if let (Some(pending_path), Some(entry)) = (pending_path, pending_entry.as_ref()) {
            let _ = remove_pending_entry(pending_path, entry);
        }
        if removed.is_err() {
            retain_unconfirmed(StagedImage { file, name: tmp_c });
            return Err(CLEANUP_UNCONFIRMED);
        }
        return Err(UNAVAILABLE);
    }
    let _ = dir.0.sync_all();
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
const MAX_PENDING_BYTES: u64 = 1024 * 1024;

#[cfg(unix)]
static PENDING_LEDGER_LOCK: Mutex<()> = Mutex::new(());

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingImageEntry {
    file_name: String,
    dev: u64,
    ino: u64,
    len: u64,
    sha256: String,
}

#[cfg(unix)]
impl PendingImageEntry {
    fn parse(line: &str) -> io::Result<Self> {
        let mut parts = line.split('\t');
        let version = parts.next();
        let file_name = parts.next();
        let dev = parts.next();
        let ino = parts.next();
        let len = parts.next();
        let sha256 = parts.next();
        if parts.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed pending image record",
            ));
        }
        let (Some("v1"), Some(file_name), Some(dev), Some(ino), Some(len), Some(sha256)) =
            (version, file_name, dev, ino, len, sha256)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed pending image record",
            ));
        };
        if !is_safe_single_level_name(file_name) || !is_lower_hex_sha256(sha256) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid pending image fields",
            ));
        }
        Ok(Self {
            file_name: file_name.to_string(),
            dev: parse_u64_strict(dev)?,
            ino: parse_u64_strict(ino)?,
            len: parse_u64_strict(len)?,
            sha256: sha256.to_string(),
        })
    }

    fn write_line(&self, out: &mut String) {
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "v1\t{}\t{}\t{}\t{}\t{}",
            self.file_name, self.dev, self.ino, self.len, self.sha256
        );
    }
}

#[cfg(unix)]
fn parse_u64_strict(s: &str) -> io::Result<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid integer in pending image record",
        ));
    }
    s.parse::<u64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "integer overflow in pending record",
        )
    })
}

#[cfg(unix)]
fn is_lower_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(unix)]
fn is_safe_single_level_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        && !name.contains('\t')
        && !name.contains('\n')
        && !name.contains('\r')
}

#[cfg(unix)]
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2_digest_hex(sha2::Sha256::digest(bytes))
}

#[cfg(unix)]
fn sha2_digest_hex(digest: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;
    let bytes = digest.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(unix)]
fn flock_exclusive(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(unix)]
fn ensure_pending_regular_path(pending_path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(pending_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pending images ledger is not a regular file",
                ))
            } else {
                Ok(true)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_pending_parent(pending_path: &Path) -> io::Result<()> {
    match pending_path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => {
            let dot_path = Path::new(".").join(pending_path);
            crate::persist::sync_parent_dir(&dot_path)
        }
        _ => crate::persist::sync_parent_dir(pending_path),
    }
}

#[cfg(unix)]
fn lock_and_verify_pending_file(pending_path: &Path, file: &File) -> io::Result<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;

    let opened_meta = file.metadata()?;
    if !opened_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending images ledger is not a regular file",
        ));
    }
    flock_exclusive(file)?;
    let current_meta = match std::fs::symlink_metadata(pending_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pending images ledger changed while locking",
            ));
        }
        Err(error) => return Err(error),
    };
    if current_meta.file_type().is_symlink()
        || !current_meta.is_file()
        || (current_meta.dev(), current_meta.ino()) != (opened_meta.dev(), opened_meta.ino())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending images ledger changed while locking",
        ));
    }
    let locked_meta = file.metadata()?;
    if !locked_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending images ledger is not a regular file",
        ));
    }
    Ok(locked_meta)
}

#[cfg(unix)]
fn append_pending_entry(pending_path: &Path, entry: &PendingImageEntry) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let _guard = PENDING_LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ensure_pending_regular_path(pending_path)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(pending_path)?;
    let locked_meta = lock_and_verify_pending_file(pending_path, &file)?;
    set_file_mode(&file, FILE_MODE)?;
    let mut line = String::with_capacity(192);
    entry.write_line(&mut line);
    if locked_meta
        .len()
        .checked_add(line.len() as u64)
        .is_none_or(|total| total > MAX_PENDING_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending images ledger exceeds max size",
        ));
    }
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    sync_pending_parent(pending_path)
}

#[cfg(unix)]
fn read_pending_entries_locked(
    pending_path: &Path,
) -> io::Result<Option<(File, Vec<PendingImageEntry>)>> {
    use std::os::unix::fs::OpenOptionsExt;

    if !ensure_pending_regular_path(pending_path)? {
        return Ok(None);
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(pending_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let locked_meta = lock_and_verify_pending_file(pending_path, &file)?;
    if locked_meta.len() > MAX_PENDING_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending images ledger exceeds max size",
        ));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_PENDING_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PENDING_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending images ledger exceeds max size",
        ));
    }
    if bytes.is_empty() {
        return Ok(Some((file, Vec::new())));
    }
    if !bytes.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated pending images ledger",
        ));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid utf-8 in pending images ledger",
        )
    })?;
    let body = text.strip_suffix('\n').expect("checked trailing newline");
    let mut entries = Vec::new();
    for line in body.split('\n') {
        entries.push(PendingImageEntry::parse(line)?);
    }
    Ok(Some((file, entries)))
}

#[cfg(unix)]
fn pending_temp_path(pending_path: &Path) -> PathBuf {
    let mut name = pending_path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", uuid::Uuid::now_v7()));
    pending_path.with_file_name(name)
}

#[cfg(unix)]
fn rewrite_pending_entries_locked(
    pending_path: &Path,
    _lock_file: File,
    entries: &[PendingImageEntry],
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    if entries.is_empty() {
        match std::fs::remove_file(pending_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        return sync_pending_parent(pending_path);
    }
    let mut buf = String::with_capacity(entries.len() * 160);
    for entry in entries {
        entry.write_line(&mut buf);
    }
    let tmp_path = pending_temp_path(pending_path);
    let mut tmp = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)?;
    let write_res = set_file_mode(&tmp, FILE_MODE)
        .and_then(|()| tmp.write_all(buf.as_bytes()))
        .and_then(|()| tmp.sync_all());
    drop(tmp);
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&tmp_path, pending_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    sync_pending_parent(pending_path)
}

#[cfg(unix)]
fn remove_pending_names(pending_path: &Path, names: &[String]) -> io::Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let _guard = PENDING_LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((_lock_file, mut entries)) = read_pending_entries_locked(pending_path)? else {
        return Ok(());
    };
    let original_len = entries.len();
    entries.retain(|entry| !names.iter().any(|name| name == &entry.file_name));
    if entries.len() == original_len {
        return Ok(());
    }
    rewrite_pending_entries_locked(pending_path, _lock_file, &entries)
}

#[cfg(unix)]
fn remove_pending_entry(pending_path: &Path, target: &PendingImageEntry) -> io::Result<()> {
    let _guard = PENDING_LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((_lock_file, mut entries)) = read_pending_entries_locked(pending_path)? else {
        return Ok(());
    };
    let original_len = entries.len();
    entries.retain(|entry| entry != target);
    if entries.len() == original_len {
        return Ok(());
    }
    rewrite_pending_entries_locked(pending_path, _lock_file, &entries)
}

#[cfg(unix)]
fn open_at_nofollow_ro(dir: &File, name: &std::ffi::CStr) -> io::Result<File> {
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

#[cfg(unix)]
fn file_matches_pending_entry(file: &mut File, entry: &PendingImageEntry) -> io::Result<bool> {
    use sha2::Digest;
    use std::os::unix::fs::MetadataExt;

    let meta = file.metadata()?;
    if !meta.is_file()
        || (meta.dev(), meta.ino()) != (entry.dev, entry.ino)
        || meta.len() != entry.len
    {
        return Ok(false);
    }
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 8192];
    let mut total = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        total = total.saturating_add(n as u64);
        if total > entry.len {
            return Ok(false);
        }
        hasher.update(&buf[..n]);
    }
    Ok(total == entry.len && sha2_digest_hex(hasher.finalize()) == entry.sha256)
}

#[cfg(unix)]
fn extract_image_dir_child_name(
    raw_path: &str,
    image_dir: &Path,
    image_dir_identity: Option<(u64, u64)>,
) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    if raw_path.is_empty() || raw_path.contains('\0') {
        return None;
    }
    let p = Path::new(raw_path);
    let parent = p.parent()?;
    let name = p.file_name()?.to_str()?;
    if !is_safe_single_level_name(name) {
        return None;
    }
    if parent == image_dir {
        return Some(name.to_string());
    }
    if let Some(expected_id) = image_dir_identity {
        if let Ok(meta) = std::fs::symlink_metadata(parent) {
            if !meta.file_type().is_symlink()
                && meta.is_dir()
                && (meta.dev(), meta.ino()) == expected_id
            {
                return Some(name.to_string());
            }
        }
    }
    None
}

#[cfg(unix)]
fn collect_referenced_image_names(
    items: &[protocol::ConversationItem],
    image_dir: &Path,
    image_dir_identity: Option<(u64, u64)>,
    out: &mut std::collections::HashSet<String>,
) {
    for item in items {
        let images: &[protocol::ImageRef] = match item {
            protocol::ConversationItem::User(u) => &u.images,
            protocol::ConversationItem::ToolResult(t) => &t.images,
            _ => continue,
        };
        for image in images {
            if let protocol::ImageRef::Path { path } = image {
                if let Some(name) =
                    extract_image_dir_child_name(path, image_dir, image_dir_identity)
                {
                    out.insert(name);
                }
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn recover_staged_images(
    session: &Path,
    items: &[protocol::ConversationItem],
    skipped_or_malformed: bool,
) -> crate::ChatResult<()> {
    use std::os::unix::fs::MetadataExt;

    let pending_path = pending_images_path(session);
    let _guard = PENDING_LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((_lock_file, entries)) = read_pending_entries_locked(&pending_path)? else {
        return Ok(());
    };
    if entries.is_empty() {
        rewrite_pending_entries_locked(&pending_path, _lock_file, &[])?;
        return Ok(());
    }
    if skipped_or_malformed || crate::client_content::transcript_tail_is_torn(session)? {
        return Ok(());
    }
    let rewind_path = crate::persist::rewind_history_path(session);
    let rewind_items = match crate::persist::read_history_transcript(&rewind_path, true) {
        Ok(transcript) => {
            if transcript.skipped_terminated_line || transcript.malformed_tail.is_some() {
                return Ok(());
            }
            if !matches!(
                crate::client_content::transcript_tail_is_torn(&rewind_path),
                Ok(false)
            ) {
                return Ok(());
            }
            transcript.items
        }
        Err(crate::ChatError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Ok(()),
    };

    let image_dir = image_dir_for(session);
    let dir_fd = match open_dir_nofollow(&image_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            rewrite_pending_entries_locked(&pending_path, _lock_file, &[])?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let dir_meta = dir_fd.metadata()?;
    let image_dir_identity = Some((dir_meta.dev(), dir_meta.ino()));

    let mut referenced = std::collections::HashSet::new();
    collect_referenced_image_names(items, &image_dir, image_dir_identity, &mut referenced);
    collect_referenced_image_names(
        &rewind_items,
        &image_dir,
        image_dir_identity,
        &mut referenced,
    );

    let mut remaining = Vec::new();
    let mut unlink_err: Option<io::Error> = None;

    for entry in entries {
        if referenced.contains(&entry.file_name) {
            continue;
        }
        if !is_safe_single_level_name(&entry.file_name) {
            continue;
        }
        let Ok(name_c) = std::ffi::CString::new(entry.file_name.as_str()) else {
            continue;
        };
        let mut file = match open_at_nofollow_ro(&dir_fd, &name_c) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => continue,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => continue,
            Err(error) => {
                if unlink_err.is_none() {
                    unlink_err = Some(error);
                }
                remaining.push(entry);
                continue;
            }
        };
        match file_matches_pending_entry(&mut file, &entry) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                if unlink_err.is_none() {
                    unlink_err = Some(error);
                }
                remaining.push(entry);
                continue;
            }
        }
        drop(file);
        // Note: On POSIX, checking the opened descriptor identity/hash and
        // calling unlinkat(dir_fd, name_c, 0) are two separate syscalls, so they
        // do not provide an atomic identity-conditioned unlink if an external
        // writer mutates the 0700 image directory between openat and unlinkat.
        match unlink_at(&dir_fd, &name_c) {
            Ok(()) => {
                if let Err(error) = dir_fd.sync_all() {
                    if unlink_err.is_none() {
                        unlink_err = Some(error);
                    }
                    remaining.push(entry);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                if unlink_err.is_none() {
                    unlink_err = Some(error);
                }
                remaining.push(entry);
            }
        }
    }

    rewrite_pending_entries_locked(&pending_path, _lock_file, &remaining)?;
    if let Some(error) = unlink_err {
        return Err(error.into());
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn pending_images_path_is_sibling_and_direct_store_does_not_create_it() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let pending = super::pending_images_path(&session);
        assert_eq!(pending, dir.path().join("s.jsonl.images.pending"));
        assert_ne!(pending.parent().unwrap(), image_dir_for(&session));

        let store = SessionImageStore::open(&session).unwrap();
        let fitted = fit_image(&tiny_png()).unwrap();
        let stored = store.store(&fitted).unwrap();
        assert!(stored.is_file());
        assert!(!pending.exists());
    }

    #[cfg(unix)]
    #[test]
    fn staged_store_refuses_symlink_or_non_regular_pending_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let store = std::sync::Arc::new(SessionImageStore::open(&session).unwrap());
        let pending = super::pending_images_path(&session);
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        std::os::unix::fs::symlink(&outside, &pending).unwrap();

        let fitted = fit_image(&tiny_png()).unwrap();
        let mut staged = super::StagedImages::new(std::sync::Arc::clone(&store));
        assert_eq!(staged.store(&fitted).unwrap_err(), super::UNAVAILABLE);
        assert!(std::fs::read_dir(image_dir_for(&session))
            .unwrap()
            .next()
            .is_none());
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");

        std::fs::remove_file(&pending).unwrap();
        std::fs::create_dir(&pending).unwrap();
        let mut staged2 = super::StagedImages::new(store);
        assert_eq!(staged2.store(&fitted).unwrap_err(), super::UNAVAILABLE);
        assert!(std::fs::read_dir(image_dir_for(&session))
            .unwrap()
            .next()
            .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn recover_staged_images_fails_closed_on_malformed_pending_and_cleans_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let store = std::sync::Arc::new(SessionImageStore::open(&session).unwrap());
        let mut staged = super::StagedImages::new(store);
        let fitted = fit_image(&tiny_png()).unwrap();
        let img = staged.store(&fitted).unwrap();
        // Leave the image and pending record on disk, but release the store
        // and staging permit before exercising restart recovery.
        staged.retain_for_possible_append(true);
        drop(staged);

        let pending = super::pending_images_path(&session);
        let original_pending = std::fs::read_to_string(&pending).unwrap();
        std::fs::write(&pending, format!("{original_pending}corrupted-line\n")).unwrap();

        assert!(super::recover_staged_images(&session, &[], false).is_err());
        assert!(img.is_file(), "malformed pending must not delete images");

        // Missing image_dir clears valid pending ledger cleanly.
        std::fs::write(&pending, &original_pending).unwrap();
        std::fs::remove_dir_all(image_dir_for(&session)).unwrap();
        super::recover_staged_images(&session, &[], false).unwrap();
        assert!(!pending.exists());
    }

    #[cfg(unix)]
    #[test]
    fn partial_reclaim_keeps_failed_pending_entry_and_removes_unlinked_one() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let store = std::sync::Arc::new(SessionImageStore::open(&session).unwrap());
        let budget = protocol::ContentBudget::new(2, 8192);
        let mut staged = super::StagedImages::new(store).with_cleanup_budget(budget);
        let fitted = fit_image(&tiny_png()).unwrap();
        let first = staged.store(&fitted).unwrap();
        let second = staged.store(&fitted).unwrap();
        let alias = dir.path().join("alias");
        std::fs::hard_link(&second, &alias).unwrap();

        assert!(staged.reclaim().is_err());
        let pending_text = std::fs::read_to_string(super::pending_images_path(&session)).unwrap();
        assert!(!pending_text.contains(first.file_name().unwrap().to_str().unwrap()));
        assert!(pending_text.contains(second.file_name().unwrap().to_str().unwrap()));

        std::fs::remove_file(&alias).unwrap();
        super::retry_rejected_images(&session).unwrap();
        super::recover_staged_images(&session, &[], false).unwrap();
        assert!(!super::pending_images_path(&session).exists());
    }

    #[cfg(unix)]
    #[test]
    fn append_pending_entry_rejects_exceeding_max_pending_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let pending = super::pending_images_path(&session);
        let near_limit = vec![b'x'; (super::MAX_PENDING_BYTES - 8) as usize];
        std::fs::write(&pending, &near_limit).unwrap();

        let entry = super::PendingImageEntry {
            file_name: "a.png".into(),
            dev: 1,
            ino: 2,
            len: 3,
            sha256: "0".repeat(64),
        };
        let err = super::append_pending_entry(&pending, &entry).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::metadata(&pending).unwrap().len(),
            super::MAX_PENDING_BYTES - 8
        );

        let store = std::sync::Arc::new(SessionImageStore::open(&session).unwrap());
        let budget = protocol::ContentBudget::new(1, 4096);
        let mut staged = super::StagedImages::new(store).with_cleanup_budget(budget.clone());
        let fitted = fit_image(&tiny_png()).unwrap();
        assert_eq!(staged.store(&fitted).unwrap_err(), super::UNAVAILABLE);
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(std::fs::read_dir(image_dir_for(&session))
            .unwrap()
            .next()
            .is_none());
        assert_eq!(std::fs::read(&pending).unwrap(), near_limit);

        let mut line = String::new();
        entry.write_line(&mut line);
        let exact_room = vec![b'y'; super::MAX_PENDING_BYTES as usize - line.len()];
        std::fs::write(&pending, &exact_room).unwrap();
        super::append_pending_entry(&pending, &entry).unwrap();
        assert_eq!(
            std::fs::metadata(&pending).unwrap().len(),
            super::MAX_PENDING_BYTES
        );
        let second_err = super::append_pending_entry(&pending, &entry).unwrap_err();
        assert_eq!(second_err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_session_artifacts_cleans_orphaned_pending_image_temps() {
        let dir = tempfile::tempdir().unwrap();
        let session = session_file(&dir);
        let pending = super::pending_images_path(&session);
        let temp_one = dir.path().join("s.jsonl.images.pending.tmp.111");
        let temp_two = dir.path().join("s.jsonl.images.pending.tmp.222");
        let other_session_temp = dir.path().join("other.jsonl.images.pending.tmp.333");
        let non_temp = dir.path().join("s.jsonl.images.pending.keep");

        std::fs::write(&pending, b"ledger").unwrap();
        std::fs::write(&temp_one, b"tmp1").unwrap();
        std::fs::write(&temp_two, b"tmp2").unwrap();
        std::fs::write(&other_session_temp, b"other").unwrap();
        std::fs::write(&non_temp, b"keep").unwrap();

        remove_session_artifacts(&session).await.unwrap();

        assert!(!pending.exists());
        assert!(!temp_one.exists());
        assert!(!temp_two.exists());
        assert!(other_session_temp.is_file());
        assert!(non_temp.is_file());

        // Even when .images.pending itself is absent, orphaned .tmp.* files are cleaned.
        std::fs::write(&temp_one, b"orphan-tmp").unwrap();
        remove_session_artifacts(&session).await.unwrap();
        assert!(!temp_one.exists());
        assert!(other_session_temp.is_file());
    }
}
