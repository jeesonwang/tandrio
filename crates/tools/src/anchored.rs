use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::paths::{canonicalize_nearest_existing, normalize_lexically};

/// Open `path` by walking from an already-opened `root` with `O_NOFOLLOW`.
/// A post-guard symlink swap of a parent or leaf cannot escape `root`.
pub fn open_nofollow(root: &Path, path: &Path) -> io::Result<File> {
    #[cfg(test)]
    fault::take_before_open(path);
    let (parent, leaf) = walk_under_root(root, path, Mkdir::No)?;
    openat_file(&parent, &leaf, OpenMode::Read)
}

/// Snapshot and bounded readers must not block opening a FIFO or device
/// substituted after validation. Check the opened fd before reading.
pub fn open_regular_nofollow(root: &Path, path: &Path) -> io::Result<File> {
    #[cfg(test)]
    fault::take_before_open(path);
    let (parent, leaf) = walk_under_root(root, path, Mkdir::No)?;
    require_regular_file(openat_file(&parent, &leaf, OpenMode::ReadRegular)?)
}

fn require_regular_file(file: File) -> io::Result<File> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Open a regular file where the caller has no anchor for the parent path.
pub(crate) fn open_regular_path(path: &Path, nofollow: bool) -> io::Result<File> {
    #[cfg(test)]
    fault::take_before_open(path);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = libc::O_CLOEXEC | libc::O_NONBLOCK;
        options.custom_flags(if nofollow {
            flags | libc::O_NOFOLLOW
        } else {
            flags
        });
    }
    #[cfg(not(unix))]
    let _ = nofollow;
    let opened = options.open(path);
    #[cfg(unix)]
    let opened = opened.map_err(|err| {
        use std::os::unix::fs::FileTypeExt;
        regular_open_error(err, || {
            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
        })
    });
    require_regular_file(opened?)
}

/// Open `path` without following a trailing symlink. Intermediate directory
/// components are resolved as usual (`/var` → `/private/var` on macOS).
pub fn open_leaf_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(test)]
    fault::take_before_open(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Create parent directories (no-follow), write a sibling temp file, fsync, then
/// rename over the leaf. Does not follow a swapped parent or leaf symlink.
pub fn write_nofollow(root: &Path, path: &Path, contents: &[u8]) -> io::Result<()> {
    write_nofollow_with_mode(root, path, contents, None)
}

/// Result of an anchored write. `Unconfirmed` means the caller must not treat
/// the attempt as side-effect free and must not automatically rewrite.
#[derive(Debug)]
pub enum AnchoredWrite {
    Committed,
    Failed(io::Error),
    /// Produced when a rename may have landed but the result cannot be classified.
    /// The only injector today is the test fault; production still matches this arm.
    #[cfg_attr(not(test), allow(dead_code))]
    Unconfirmed(io::Error),
}

pub fn write_nofollow_anchored(
    root: &Path,
    path: &Path,
    contents: &[u8],
    create_only: bool,
) -> AnchoredWrite {
    let result = if create_only {
        create_nofollow(root, path, contents)
    } else {
        write_nofollow(root, path, contents)
    };
    match result {
        Ok(()) => {
            #[cfg(test)]
            if fault::take_unconfirmed_write(path) {
                return AnchoredWrite::Unconfirmed(io::Error::other("commit result unconfirmed"));
            }
            AnchoredWrite::Committed
        }
        Err(err) => AnchoredWrite::Failed(err),
    }
}

pub(crate) fn create_nofollow(root: &Path, path: &Path, contents: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    fault::take_before_open(root);
    #[cfg(unix)]
    {
        let rel = lexical_rel_to_root(root, path)?;
        let pinned = PinnedRoot::open(root)?;
        let (parent, leaf) = walk_rel_from(pinned.dir.try_clone()?, &rel, Mkdir::Yes)?;
        write_via_temp(&parent, &leaf, contents, None, true)
    }
    #[cfg(not(unix))]
    {
        let rel = lexical_rel_to_root(root, path)?;
        let target = root.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        file.write_all(contents)?;
        file.flush()?;
        file.sync_all()
    }
}

pub(crate) fn absent_nofollow(root: &Path, path: &Path) -> io::Result<bool> {
    #[cfg(test)]
    fault::take_before_open(root);
    #[cfg(unix)]
    {
        let rel = lexical_rel_to_root(root, path)?;
        let pinned = PinnedRoot::open(root)?;
        absence_from_walk(walk_rel_from(pinned.dir.try_clone()?, &rel, Mkdir::No))
    }
    #[cfg(not(unix))]
    {
        let rel = lexical_rel_to_root(root, path)?;
        match std::fs::symlink_metadata(root.join(rel)) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
fn absence_from_walk(walk: io::Result<(File, std::ffi::CString)>) -> io::Result<bool> {
    match walk.and_then(|(parent, leaf)| kind_from_stat(parent.as_raw_fd_unix(), &leaf)) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// Like [`write_nofollow`], then `fchmod` the staged inode to `unix_mode` before rename.
pub fn write_nofollow_with_mode(
    root: &Path,
    path: &Path,
    contents: &[u8],
    unix_mode: Option<u32>,
) -> io::Result<()> {
    let (parent, leaf) = walk_under_root(root, path, Mkdir::Yes)?;
    write_via_temp(&parent, &leaf, contents, unix_mode, false)
}

/// Rename `from` to `to` through anchored parent handles (`renameat`, no-follow).
pub fn rename_nofollow(root: &Path, from: &Path, to: &Path) -> io::Result<()> {
    let (from_parent, from_leaf) = walk_under_root(root, from, Mkdir::No)?;
    let (to_parent, to_leaf) = walk_under_root(root, to, Mkdir::No)?;
    renameat_between(&from_parent, &from_leaf, &to_parent, &to_leaf)
}

/// Copy a regular file via no-follow open + staged write. Destination mode is `0600`.
pub fn copy_nofollow(root: &Path, from: &Path, to: &Path) -> io::Result<()> {
    let mut file = open_nofollow(root, from)?;
    let mut buf = Vec::new();
    io::Read::read_to_end(&mut file, &mut buf)?;
    write_nofollow_with_mode(root, to, &buf, Some(0o600))
}

/// Available bytes on the filesystem that contains `path` (`statvfs`).
pub fn filesystem_available_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // statvfs field types vary across Unix targets; retain the original casts.
        #[allow(clippy::unnecessary_cast)]
        let available = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
        Ok(available)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Unlink a regular file through an anchored parent handle.
pub fn unlink_nofollow(root: &Path, path: &Path) -> io::Result<()> {
    let (parent, leaf) = walk_under_root(root, path, Mkdir::No)?;
    unlinkat_file(&parent, &leaf)
}

/// Result of opening a path for a rewind snapshot without following the leaf.
#[derive(Debug)]
pub enum SnapshotOpen {
    File(File),
    Absent,
    Unsupported(String),
}

/// Result of reading a bounded regular file under an anchored `root` without
/// following intermediate or leaf symlinks or blocking on FIFOs/devices.
#[derive(Debug, PartialEq, Eq)]
pub enum BoundedRegularRead {
    Bytes(Vec<u8>),
    NotUnderRoot,
    NotRegularFile,
    TooLarge { limit: usize },
}

/// Read up to `max_bytes` from a regular file under `root` without following
/// intermediate or leaf symlinks or blocking on FIFOs/device nodes.
pub fn read_regular_bounded_nofollow(
    root: &Path,
    path: &Path,
    max_bytes: usize,
) -> io::Result<BoundedRegularRead> {
    #[cfg(not(unix))]
    {
        let _ = (root, path, max_bytes);
        Err(unsupported())
    }

    #[cfg(unix)]
    {
        use std::io::Read;

        let path_norm = if path.is_absolute() {
            normalize_lexically(path)
        } else {
            normalize_lexically(&root.join(path))
        };
        let root_norm = {
            let norm = normalize_lexically(root);
            if norm.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                norm
            }
        };
        if root_norm.parent().is_some_and(|p| p != Path::new("/")) {
            match std::fs::symlink_metadata(&root_norm) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "trusted root is a symlink",
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if path_norm.strip_prefix(&root_norm).is_ok() {
                        return Err(err);
                    }
                    return Ok(BoundedRegularRead::NotUnderRoot);
                }
                Err(err) => return Err(err),
            }
        }
        let canon_root = match std::fs::canonicalize(&root_norm) {
            Ok(canon) => canon,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if path_norm.strip_prefix(&root_norm).is_ok() {
                    return Err(err);
                }
                return Ok(BoundedRegularRead::NotUnderRoot);
            }
            Err(err) => return Err(err),
        };

        let rel_candidate = path_norm
            .strip_prefix(&root_norm)
            .ok()
            .or_else(|| path_norm.strip_prefix(&canon_root).ok())
            .or_else(|| {
                let os_rel = canon_root.strip_prefix("/private").ok()?;
                let os_alias = Path::new("/").join(os_rel);
                if std::fs::canonicalize(&os_alias).ok().as_ref() == Some(&canon_root) {
                    path_norm
                        .strip_prefix(&os_alias)
                        .ok()
                        .map(Path::to_path_buf)
                } else {
                    None
                }
                .as_deref()
                .map(|_| {
                    // Re-borrow from `path_norm` via component count of `os_alias`.
                    let skip = os_alias.components().count();
                    let mut comps = path_norm.components();
                    for _ in 0..skip {
                        let _ = comps.next();
                    }
                    comps.as_path()
                })
            });
        let Some(rel_raw) = rel_candidate else {
            return Ok(BoundedRegularRead::NotUnderRoot);
        };
        let rel = require_rel_leaf(rel_raw)?;

        let root_fd = open_root_dir_nofollow(&canon_root)?;
        let (parent, leaf) = walk_rel_from(root_fd, &rel, Mkdir::No)?;
        let mut file = match openat_regular_nonblock(&parent, &leaf)? {
            Some(file) => file,
            None => return Ok(BoundedRegularRead::NotRegularFile),
        };
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Ok(BoundedRegularRead::NotRegularFile);
        }
        if meta.len() > max_bytes as u64 {
            return Ok(BoundedRegularRead::TooLarge { limit: max_bytes });
        }
        clear_nonblock(&file)?;

        let cap = max_bytes.saturating_add(1);
        let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
        let mut chunk = [0u8; 8192];
        while buf.len() < cap {
            let n = match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            let room = cap - buf.len();
            if n > room {
                buf.extend_from_slice(&chunk[..room]);
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        if buf.len() > max_bytes {
            return Ok(BoundedRegularRead::TooLarge { limit: max_bytes });
        }
        Ok(BoundedRegularRead::Bytes(buf))
    }
}

/// Open `path` by walking from an already-approved `root` with `O_NOFOLLOW`.
///
/// Intermediate and leaf symlinks are never followed. `Absent` is returned
/// only when a real directory component or the leaf is `NotFound`. Dangling
/// or intermediate symlinks, permission errors, and paths outside `root` are
/// never disguised as absence.
pub fn open_snapshot_nofollow(root: &Path, path: &Path) -> io::Result<SnapshotOpen> {
    #[cfg(not(unix))]
    {
        let _ = (root, path);
        return Ok(SnapshotOpen::Unsupported(
            "anchored no-follow I/O is not supported on this platform".into(),
        ));
    }

    #[cfg(unix)]
    {
        let rel = lexical_rel_to_root(root, path)?;
        let (parent, leaf) = match walk_rel(root, &rel, Mkdir::No) {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(SnapshotOpen::Absent);
            }
            Err(err) if is_nofollow_err(&err) => {
                return Ok(SnapshotOpen::Unsupported("symlink or reparse point".into()));
            }
            Err(err) => return Err(err),
        };
        match openat_file(&parent, &leaf, OpenMode::Read) {
            Ok(file) => Ok(SnapshotOpen::File(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SnapshotOpen::Absent),
            Err(err) if is_nofollow_err(&err) => {
                Ok(SnapshotOpen::Unsupported("symlink or reparse point".into()))
            }
            Err(err) => Err(err),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchoredDirKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchoredDirEntry {
    pub name: std::ffi::OsString,
    pub kind: AnchoredDirKind,
}

/// List `path` from an anchored directory fd. The leaf is not followed, and
/// entry kinds come from symlink metadata.
pub fn read_dir_nofollow(root: &Path, path: &Path) -> io::Result<Vec<AnchoredDirEntry>> {
    let dir = open_dir_nofollow(root, path)?;
    read_dir_fd(&dir, None)
}

/// Same anchored walk, rejecting before retaining more than `max_entries`.
/// Dot entries are excluded; an over-limit result is never a partial list.
pub fn read_dir_nofollow_limited(
    root: &Path,
    path: &Path,
    max_entries: usize,
) -> io::Result<Vec<AnchoredDirEntry>> {
    let dir = open_dir_nofollow(root, path)?;
    read_dir_fd(&dir, Some(max_entries))
}

pub(crate) fn verify_dir_nofollow(root: &Path, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        open_dir_nofollow(root, path).map(|_| ())
    }
    #[cfg(not(unix))]
    {
        let rel = relative_to_root(root, path)?;
        let mut cur = root.to_path_buf();
        let root_meta = std::fs::symlink_metadata(&cur)?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected directory",
            ));
        }
        for comp in rel.components() {
            let std::path::Component::Normal(part) = comp else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid relative component",
                ));
            };
            cur.push(part);
            let meta = std::fs::symlink_metadata(&cur)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected directory",
                ));
            }
        }
        Ok(())
    }
}

fn open_dir_nofollow(root: &Path, path: &Path) -> io::Result<File> {
    #[cfg(not(unix))]
    {
        let _ = (root, path);
        return Err(unsupported());
    }
    #[cfg(unix)]
    {
        let rel = relative_to_root(root, path)?;
        if rel.as_os_str().is_empty() {
            return open_root_dir(root);
        }
        let (parent, leaf) = walk_rel(root, &rel, Mkdir::No)?;
        openat_dir(parent.as_raw_fd_unix(), &leaf)
    }
}

fn read_dir_fd(dir: &File, max_entries: Option<usize>) -> io::Result<Vec<AnchoredDirEntry>> {
    #[cfg(not(unix))]
    {
        let _ = (dir, max_entries);
        return Err(unsupported());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::AsRawFd;
        let owned = unsafe { libc::dup(dir.as_raw_fd()) };
        if owned < 0 {
            return Err(io::Error::last_os_error());
        }
        let dirp = unsafe { libc::fdopendir(owned) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            unsafe { libc::close(owned) };
            return Err(err);
        }
        let _dir_guard = DirClose(dirp);
        let stat_fd = dir.as_raw_fd();
        let mut entries = Vec::new();
        loop {
            clear_errno();
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) == 0 {
                    return Ok(entries);
                }
                return Err(err);
            }
            let name_c = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let name = std::ffi::OsStr::from_bytes(name_c.to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            if max_entries.is_some_and(|limit| entries.len() >= limit) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "native directory entry limit exceeded",
                ));
            }
            let kind = dirent_kind(stat_fd, unsafe { &*ent }, name_c)?;
            entries.push(AnchoredDirEntry {
                name: name.to_os_string(),
                kind,
            });
        }
    }
}

#[cfg(unix)]
struct DirClose(*mut libc::DIR);

#[cfg(unix)]
impl Drop for DirClose {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { libc::closedir(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

#[cfg(unix)]
fn dirent_kind(
    dirfd: i32,
    ent: &libc::dirent,
    name: &std::ffi::CStr,
) -> io::Result<AnchoredDirKind> {
    let kind = match ent.d_type {
        libc::DT_REG => AnchoredDirKind::File,
        libc::DT_DIR => AnchoredDirKind::Directory,
        libc::DT_LNK => AnchoredDirKind::Symlink,
        libc::DT_UNKNOWN => return kind_from_stat(dirfd, name),
        _ => AnchoredDirKind::Other,
    };
    Ok(kind)
}

#[cfg(unix)]
fn kind_from_stat(dirfd: i32, name: &std::ffi::CStr) -> io::Result<AnchoredDirKind> {
    Ok(match file_type_from_stat(dirfd, name)? {
        libc::S_IFREG => AnchoredDirKind::File,
        libc::S_IFDIR => AnchoredDirKind::Directory,
        libc::S_IFLNK => AnchoredDirKind::Symlink,
        _ => AnchoredDirKind::Other,
    })
}

#[cfg(unix)]
fn file_type_from_stat(dirfd: i32, name: &std::ffi::CStr) -> io::Result<libc::mode_t> {
    Ok(stat_nofollow(dirfd, name)?.st_mode & libc::S_IFMT)
}

#[cfg(unix)]
fn stat_nofollow(dirfd: i32, name: &std::ffi::CStr) -> io::Result<libc::stat> {
    // SAFETY: fstatat initializes the stat buffer on success and name is NUL-terminated.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn clear_errno() {
    unsafe { *libc::__error() = 0 }
}

#[cfg(target_os = "linux")]
fn clear_errno() {
    unsafe { *libc::__errno_location() = 0 }
}

/// Relative path under `root` without canonicalizing `path` (so parent
/// directory symlinks are not followed when computing the walk).
#[cfg(unix)]
fn lexical_rel_to_root(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let path = if path.is_absolute() {
        normalize_lexically(path)
    } else {
        normalize_lexically(&root.join(path))
    };
    let root_norm = normalize_lexically(root);
    if let Ok(rel) = path.strip_prefix(&root_norm) {
        return require_rel_leaf(rel);
    }
    let canon_root = std::fs::canonicalize(root)?;
    path.strip_prefix(&canon_root)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "path is not under the trusted root",
            )
        })
        .and_then(require_rel_leaf)
}

#[cfg(unix)]
fn require_rel_leaf(rel: &Path) -> io::Result<PathBuf> {
    if rel.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no leaf component",
        ));
    }
    Ok(rel.to_path_buf())
}

pub(crate) fn is_unsupported_file_read(err: &io::Error) -> bool {
    #[cfg(unix)]
    if is_nofollow_err(err) {
        return true;
    }
    matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::IsADirectory | io::ErrorKind::NotADirectory
    )
}

#[cfg(unix)]
fn regular_open_error(err: io::Error, is_socket: impl FnOnce() -> bool) -> io::Error {
    // Linux can reject a Unix socket before returning a descriptor. ENXIO
    // can also signal a real I/O error, so classify only a confirmed socket.
    if err.raw_os_error() == Some(libc::ENXIO) && is_socket() {
        io::Error::new(io::ErrorKind::Unsupported, "not a regular file")
    } else {
        err
    }
}

#[cfg(unix)]
pub(crate) fn is_nofollow_err(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
pub(crate) fn is_nofollow_err(_err: &io::Error) -> bool {
    false
}

/// Opt-in authority pinned to a directory inode at trusted service startup.
/// No operation re-opens the root or any ancestor by path after this point.
#[derive(Clone)]
pub(crate) struct PinnedRoot {
    path: PathBuf,
    dir: std::sync::Arc<File>,
    identity: String,
}
impl PinnedRoot {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(unsupported())
        }
        #[cfg(unix)]
        {
            use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
            #[cfg(test)]
            fault::take_before_open(path);
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "pinned root must be absolute",
                ));
            }
            // Start at the filesystem root, then no-follow EVERY component of
            // the already canonical trusted path. Never open(path) at the end.
            let mut components = path.components().skip(1).peekable();
            let open = |parent, name: &std::ffi::CStr, last| {
                let access = if last {
                    libc::O_RDONLY
                } else {
                    DIRECTORY_SEARCH
                };
                openat_dir_with_access(parent, name, access)
            };
            let mut dir = open(libc::AT_FDCWD, c"/", components.peek().is_none())?;
            while let Some(component) = components.next() {
                match component {
                    Component::Normal(name) => {
                        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidInput, "invalid root component")
                        })?;
                        dir = open(dir.as_raw_fd_unix(), &name, components.peek().is_none())?;
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "pinned root must be normalized",
                        ))
                    }
                }
            }
            let metadata = dir.metadata()?;
            Ok(Self {
                path: path.to_path_buf(),
                dir: std::sync::Arc::new(dir),
                identity: format!("native:{}:{}", metadata.dev(), metadata.ino()),
            })
        }
    }
    /// Narrow an existing pinned authority without re-opening a root pathname.
    pub(crate) fn descendant(&self, path: &Path) -> io::Result<Self> {
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(unsupported())
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let relative = self.relative(path)?;
            if relative.as_os_str().is_empty() {
                return Ok(self.clone());
            }
            let (parent, leaf) = walk_rel_from(self.dir.try_clone()?, &relative, Mkdir::No)?;
            let dir = openat_dir(parent.as_raw_fd_unix(), &leaf)?;
            let metadata = dir.metadata()?;
            Ok(Self {
                path: path.to_path_buf(),
                dir: std::sync::Arc::new(dir),
                identity: format!("native:{}:{}", metadata.dev(), metadata.ino()),
            })
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    fn relative(&self, path: &Path) -> io::Result<PathBuf> {
        normalize_lexically(path)
            .strip_prefix(&self.path)
            .map(Path::to_path_buf)
            .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "outside pinned root"))
    }
    pub(crate) fn entry_identity(&self, path: &Path) -> io::Result<String> {
        Ok(format!(
            "{}:{}",
            self.identity,
            self.relative(path)?.to_string_lossy()
        ))
    }

    pub(crate) fn verify(&self, path: &Path, resolve_aliases: bool) -> io::Result<String> {
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(unsupported())
        }
        #[cfg(unix)]
        {
            let rel = self.relative(path)?;
            if !rel.as_os_str().is_empty() {
                match walk_rel_from(self.dir.try_clone()?, &rel, Mkdir::No) {
                    Ok((parent, leaf)) => match kind_from_stat(parent.as_raw_fd_unix(), &leaf) {
                        Ok(AnchoredDirKind::Symlink) => {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "symlink is not a verified file identity",
                            ))
                        }
                        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                        _ => {}
                    },
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            #[cfg(target_os = "macos")]
            if resolve_aliases {
                let mut stored = PathBuf::new();
                for part in rel.components() {
                    let candidate = stored.join(part);
                    let name =
                        crate::paths::stored_entry_name(self.dir.as_raw_fd_unix(), &candidate);
                    stored.push(name.as_deref().unwrap_or(part.as_os_str()));
                }
                return Ok(format!("{}:{}", self.identity, stored.to_string_lossy()));
            }
            let _ = resolve_aliases;
            Ok(format!("{}:{}", self.identity, rel.to_string_lossy()))
        }
    }
    pub(crate) fn open_read(&self, path: &Path, regular_only: bool) -> io::Result<File> {
        #[cfg(not(unix))]
        {
            let _ = (path, regular_only);
            Err(unsupported())
        }
        #[cfg(unix)]
        {
            #[cfg(test)]
            fault::take_before_open(path);
            let (parent, leaf) =
                walk_rel_from(self.dir.try_clone()?, &self.relative(path)?, Mkdir::No)?;
            let file = openat_file(
                &parent,
                &leaf,
                if regular_only {
                    OpenMode::ReadRegular
                } else {
                    OpenMode::Read
                },
            )?;
            if regular_only {
                require_regular_file(file)
            } else {
                Ok(file)
            }
        }
    }
    pub(crate) fn list(
        &self,
        path: &Path,
        max_entries: Option<usize>,
    ) -> io::Result<Vec<AnchoredDirEntry>> {
        #[cfg(not(unix))]
        {
            let _ = (path, max_entries);
            Err(unsupported())
        }
        #[cfg(unix)]
        {
            let rel = self.relative(path)?;
            let dir = if rel.as_os_str().is_empty() {
                // dup/try_clone shares a directory offset. openat(".") gets a
                // new open-file-description while retaining this pinned inode.
                let dot = std::ffi::CString::new(".").expect("constant component");
                openat_dir(self.dir.as_raw_fd_unix(), &dot)?
            } else {
                let (parent, leaf) = walk_rel_from(self.dir.try_clone()?, &rel, Mkdir::No)?;
                openat_dir(parent.as_raw_fd_unix(), &leaf)?
            };
            read_dir_fd(&dir, max_entries)
        }
    }
    pub(crate) fn is_absent(&self, path: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            absence_from_walk(walk_rel_from(
                self.dir.try_clone()?,
                &self.relative(path)?,
                Mkdir::No,
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(unsupported())
        }
    }
    pub(crate) fn write(&self, path: &Path, text: &[u8], create_only: bool) -> AnchoredWrite {
        #[cfg(not(unix))]
        {
            let _ = (path, text, create_only);
            AnchoredWrite::Failed(unsupported())
        }
        #[cfg(unix)]
        {
            #[cfg(test)]
            fault::take_before_open(path);
            let result = (|| {
                let (parent, leaf) =
                    walk_rel_from(self.dir.try_clone()?, &self.relative(path)?, Mkdir::Yes)?;
                write_via_temp(&parent, &leaf, text, None, create_only)
            })();
            match result {
                Ok(()) => {
                    #[cfg(test)]
                    if fault::take_unconfirmed_write(path) {
                        return AnchoredWrite::Unconfirmed(io::Error::other(
                            "commit result unconfirmed",
                        ));
                    }
                    AnchoredWrite::Committed
                }
                Err(err) => AnchoredWrite::Failed(err),
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Mkdir {
    No,
    Yes,
}

#[derive(Clone, Copy)]
enum OpenMode {
    Read,
    ReadRegular,
    CreateExclusive,
}

/// True when `path` is lexically under `root` (no canonicalize, so a swapped
/// symlink leaf cannot retarget the path into another root).
pub fn is_lexical_under(root: &Path, path: &Path) -> bool {
    let path = if path.is_absolute() {
        normalize_lexically(path)
    } else {
        normalize_lexically(&root.join(path))
    };
    let root = normalize_lexically(root);
    path.starts_with(&root)
}

/// Select the trusted root and the spelling to pass to the no-follow create walk.
/// For an alias, resolve prefixes only until reaching an authorized directory.
/// Carry all subsequent components, including the leaf, into the descriptor walk.
pub(crate) fn create_target<'a>(
    path: &Path,
    expected: &str,
    roots: impl Iterator<Item = &'a Path> + Clone,
) -> Option<(PathBuf, PathBuf)> {
    let path = normalize_lexically(path);
    let bind = |root: PathBuf, suffix: &Path| {
        let target = root.join(suffix);
        (crate::paths::native_entry_identity(&target) == expected).then_some((root, target))
    };
    for root in roots.clone() {
        if let Ok(suffix) = path.strip_prefix(normalize_lexically(root)) {
            return bind(root.canonicalize().ok()?, suffix);
        }
    }
    let roots: Vec<_> = roots.filter_map(|root| root.canonicalize().ok()).collect();
    let parents: Vec<_> = path.parent()?.ancestors().collect();
    for prefix in parents.into_iter().rev() {
        let directory = prefix.canonicalize().ok()?;
        if roots.contains(&directory) {
            return bind(directory, path.strip_prefix(prefix).ok()?);
        }
        // An alias directly into a subdirectory cannot establish the root.
        if roots.iter().any(|root| directory.starts_with(root)) {
            return None;
        }
    }
    None
}

pub fn relative_to_root(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let path = if path.is_absolute() {
        normalize_lexically(path)
    } else {
        normalize_lexically(&root.join(path))
    };
    let root = normalize_lexically(root);
    if let Ok(rel) = path.strip_prefix(&root) {
        return Ok(rel.to_path_buf());
    }
    let canon_root = std::fs::canonicalize(&root)?;
    let canon_path = canonicalize_nearest_existing(&path)?;
    canon_path
        .strip_prefix(&canon_root)
        .map(|rel| rel.to_path_buf())
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "path is not under the trusted root",
            )
        })
}

#[cfg(unix)]
fn walk_under_root(
    root: &Path,
    path: &Path,
    mkdir: Mkdir,
) -> io::Result<(File, std::ffi::CString)> {
    let rel = relative_to_root(root, path)?;
    walk_rel(root, &rel, mkdir)
}

#[cfg(unix)]
fn walk_rel(root: &Path, rel: &Path, mkdir: Mkdir) -> io::Result<(File, std::ffi::CString)> {
    let root_fd = open_root_dir(root)?;
    walk_rel_from(root_fd, rel, mkdir)
}

#[cfg(unix)]
fn walk_rel_from(
    mut current: File,
    rel: &Path,
    mkdir: Mkdir,
) -> io::Result<(File, std::ffi::CString)> {
    use std::os::unix::ffi::OsStrExt;

    if rel.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no leaf component",
        ));
    }
    let mut components: Vec<_> = rel.components().collect();
    let leaf = match components.pop() {
        Some(Component::Normal(name)) => std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
        })?,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path has no leaf component",
            ));
        }
    };
    for component in components {
        match component {
            Component::Normal(name) => {
                let cname = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
                })?;
                current = match openat_dir(current.as_raw_fd_unix(), &cname) {
                    Ok(dir) => dir,
                    Err(err)
                        if err.kind() == io::ErrorKind::NotFound && matches!(mkdir, Mkdir::Yes) =>
                    {
                        match mkdirat(current.as_raw_fd_unix(), &cname) {
                            Ok(()) => {}
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(e) => return Err(e),
                        }
                        openat_dir(current.as_raw_fd_unix(), &cname)?
                    }
                    Err(err) => return Err(err),
                };
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "relative path still contains . or ..",
                ));
            }
        }
    }
    Ok((current, leaf))
}

#[cfg(not(unix))]
fn walk_under_root(
    _root: &Path,
    _path: &Path,
    _mkdir: Mkdir,
) -> io::Result<(File, std::ffi::CString)> {
    Err(unsupported())
}

#[cfg(unix)]
fn open_root_dir(root: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)
}

#[cfg(unix)]
fn open_root_dir_nofollow(root: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
}

#[cfg(unix)]
fn openat_regular_nonblock(parent: &File, leaf: &std::ffi::CStr) -> io::Result<Option<File>> {
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let fd = unsafe { libc::openat(parent.as_raw_fd(), leaf.as_ptr(), flags) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        // Opening a Unix domain socket via openat returns EOPNOTSUPP / ENXIO on BSD/macOS/Linux.
        if matches!(
            err.raw_os_error(),
            Some(libc::EOPNOTSUPP) | Some(libc::ENXIO) | Some(libc::EISDIR)
        ) {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some(File::from(unsafe { OwnedFd::from_raw_fd(fd) })))
}

#[cfg(unix)]
fn clear_nonblock(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let cleared = flags & !libc::O_NONBLOCK;
    if cleared != flags {
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, cleared) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn open_root_dir(_root: &Path) -> io::Result<File> {
    Err(unsupported())
}

#[cfg(unix)]
fn openat_dir(dirfd: i32, name: &std::ffi::CStr) -> io::Result<File> {
    openat_dir_with_access(dirfd, name, libc::O_RDONLY)
}

// Intermediate ancestors need search permission only. The final directory
// keeps its ordinary read descriptor for operations that read directory data.
#[cfg(any(target_os = "linux", target_os = "android"))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_PATH;
#[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "netbsd"))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_SEARCH;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_RDONLY;

#[cfg(unix)]
fn openat_dir_with_access(
    dirfd: i32,
    name: &std::ffi::CStr,
    access: libc::c_int,
) -> io::Result<File> {
    use std::os::unix::io::{FromRawFd, OwnedFd};
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

#[cfg(unix)]
fn mkdirat(dirfd: i32, name: &std::ffi::CStr) -> io::Result<()> {
    let rc = unsafe { libc::mkdirat(dirfd, name.as_ptr(), 0o755) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn openat_file(parent: &File, leaf: &std::ffi::CStr, mode: OpenMode) -> io::Result<File> {
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    let flags = match mode {
        OpenMode::Read => libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        OpenMode::ReadRegular => {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK
        }
        OpenMode::CreateExclusive => {
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC
        }
    };
    let fd = unsafe { libc::openat(parent.as_raw_fd(), leaf.as_ptr(), flags, 0o600) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(if matches!(mode, OpenMode::ReadRegular) {
            regular_open_error(err, || {
                file_type_from_stat(parent.as_raw_fd(), leaf)
                    .is_ok_and(|kind| kind == libc::S_IFSOCK)
            })
        } else {
            err
        });
    }
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

#[cfg(not(unix))]
fn openat_file(_parent: &File, _leaf: &std::ffi::CStr, _mode: OpenMode) -> io::Result<File> {
    Err(unsupported())
}

#[cfg(unix)]
fn is_hardlink_unsupported_error(err: &io::Error) -> bool {
    err.raw_os_error().is_some_and(|code| {
        [libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS, libc::EXDEV].contains(&code)
    })
}

#[cfg(unix)]
fn writable_leaf(
    parent: &File,
    leaf: &std::ffi::CStr,
) -> io::Result<Option<(libc::dev_t, libc::ino_t, u32)>> {
    use std::os::unix::io::AsRawFd;
    let fd = parent.as_raw_fd();
    let stat = match stat_nofollow(fd, leaf) {
        Ok(stat) => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match stat.st_mode & libc::S_IFMT {
        libc::S_IFLNK => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to overwrite a symlink",
            ))
        }
        libc::S_IFREG => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to overwrite a non-regular file",
            ))
        }
    }
    if stat.st_mode & 0o222 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to overwrite a read-only file",
        ));
    }
    // SAFETY: the parent descriptor and the NUL-terminated name live through this call.
    if unsafe {
        libc::faccessat(
            fd,
            leaf.as_ptr(),
            libc::W_OK,
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_EACCESS,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Some((
        stat.st_dev,
        stat.st_ino,
        (stat.st_mode & 0o7777) as u32,
    )))
}

#[cfg(unix)]
fn write_via_temp(
    parent: &File,
    leaf: &std::ffi::CStr,
    contents: &[u8],
    unix_mode: Option<u32>,
    create_only: bool,
) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let existing = if create_only {
        None
    } else {
        writable_leaf(parent, leaf)?
    };
    // Publish an initially absent destination exclusively, even for upsert.
    let create_only = existing.is_none();
    // Do not transfer setuid/setgid to a new inode with potentially different ownership.
    let unix_mode = unix_mode.or_else(|| existing.map(|meta| meta.2 & 0o777));
    let tmp_name = format!(".tandrio-tmp-{}", uuid::Uuid::now_v7());
    let tmp_c = std::ffi::CString::new(tmp_name.into_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "tmp name contains NUL"))?;
    let mut tmp = openat_file(parent, &tmp_c, OpenMode::CreateExclusive)?;
    let write_result = (|| {
        tmp.write_all(contents)?;
        tmp.flush()?;
        if let Some(mode) = unix_mode {
            fchmod(&tmp, mode)?;
        }
        tmp.sync_all()?;
        if create_only {
            let dirfd = parent.as_raw_fd();
            // Same-directory linkat publishes the staged inode only if the leaf is absent.
            if unsafe { libc::linkat(dirfd, tmp_c.as_ptr(), dirfd, leaf.as_ptr(), 0) } != 0 {
                let err = io::Error::last_os_error();
                if !is_hardlink_unsupported_error(&err) {
                    return Err(err);
                }
                // Fallback for filesystems without hardlinks (e.g. FAT/exFAT/some FUSE mounts):
                // atomic exclusive open without following a leaf symlink.
                let mut created = openat_file(parent, leaf, OpenMode::CreateExclusive)?;
                created.write_all(contents)?;
                created.flush()?;
                created.sync_all()?;
                if let Some(mode) = unix_mode {
                    fchmod(&created, mode)?;
                }
            }
        } else {
            if writable_leaf(parent, leaf)? != existing {
                return Err(io::Error::other(
                    "file changed while preparing an anchored write",
                ));
            }
            renameat(parent, &tmp_c, leaf)?;
        }
        Ok(())
    })();
    if create_only || write_result.is_err() {
        let _ = unlinkat(parent.as_raw_fd(), &tmp_c);
    }
    write_result
}

#[cfg(not(unix))]
fn write_via_temp(
    _parent: &File,
    _leaf: &std::ffi::CStr,
    _contents: &[u8],
    _unix_mode: Option<u32>,
    _create_only: bool,
) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(unix)]
fn fchmod(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn renameat(parent: &File, tmp: &std::ffi::CStr, leaf: &std::ffi::CStr) -> io::Result<()> {
    renameat_between(parent, tmp, parent, leaf)
}

#[cfg(unix)]
fn renameat_between(
    from_parent: &File,
    from_leaf: &std::ffi::CStr,
    to_parent: &File,
    to_leaf: &std::ffi::CStr,
) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe {
        libc::renameat(
            from_parent.as_raw_fd(),
            from_leaf.as_ptr(),
            to_parent.as_raw_fd(),
            to_leaf.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn renameat_between(
    _from_parent: &File,
    _from_leaf: &std::ffi::CStr,
    _to_parent: &File,
    _to_leaf: &std::ffi::CStr,
) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(unix)]
fn unlinkat(dirfd: i32, name: &std::ffi::CStr) -> io::Result<()> {
    let rc = unsafe { libc::unlinkat(dirfd, name.as_ptr(), 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn unlinkat_file(parent: &File, leaf: &std::ffi::CStr) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    unlinkat(parent.as_raw_fd(), leaf)
}

#[cfg(not(unix))]
fn unlinkat_file(_parent: &File, _leaf: &std::ffi::CStr) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(unix)]
trait AsRawFdUnix {
    fn as_raw_fd_unix(&self) -> i32;
}

#[cfg(unix)]
impl AsRawFdUnix for File {
    fn as_raw_fd_unix(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        self.as_raw_fd()
    }
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "anchored no-follow I/O is not supported on this platform",
    )
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(crate) mod fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static BEFORE_OPEN: Mutex<Vec<(PathBuf, Box<dyn FnOnce() + Send>)>> = Mutex::new(Vec::new());
    static UNCONFIRM_WRITE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub fn set_before_open_for(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        BEFORE_OPEN
            .lock()
            .expect("open fault")
            .push((path, Box::new(hook)));
    }

    pub fn take_before_open(path: &Path) {
        let hook = {
            let mut pending = BEFORE_OPEN.lock().expect("open fault");
            pending
                .iter()
                .position(|(candidate, _)| candidate == path)
                .map(|index| pending.remove(index).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn unconfirm_write_for(path: PathBuf) {
        UNCONFIRM_WRITE.lock().expect("unconfirm fault").push(path);
    }

    pub fn take_unconfirmed_write(path: &Path) -> bool {
        let mut pending = UNCONFIRM_WRITE.lock().expect("unconfirm fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn regular_open_distinguishes_socket_enxio_from_other_io_errors() {
        let enxio = || io::Error::from_raw_os_error(libc::ENXIO);
        assert!(is_unsupported_file_read(&regular_open_error(
            enxio(),
            || true
        )));
        let ordinary = regular_open_error(enxio(), || false);
        assert_eq!(ordinary.raw_os_error(), Some(libc::ENXIO));
        assert!(!is_unsupported_file_read(&ordinary));
        let eio = regular_open_error(io::Error::from_raw_os_error(libc::EIO), || {
            panic!("only a potential socket error should need an entry probe")
        });
        assert_eq!(eio.raw_os_error(), Some(libc::EIO));
        assert!(!is_unsupported_file_read(&eio));
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_unsupported_error_classification() {
        for code in [libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS, libc::EXDEV] {
            assert!(is_hardlink_unsupported_error(
                &io::Error::from_raw_os_error(code)
            ));
        }
        for code in [libc::EEXIST, libc::EACCES, libc::ENOENT] {
            assert!(!is_hardlink_unsupported_error(
                &io::Error::from_raw_os_error(code)
            ));
        }
    }

    #[test]
    fn write_after_parent_symlink_swap_does_not_escape() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        fs::create_dir(&inside).unwrap();
        let target = inside.join("file.txt");
        fs::write(&target, "ok").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("file.txt");
        fs::remove_dir_all(&inside).unwrap();
        std::os::unix::fs::symlink(outside.path(), &inside).unwrap();
        let result = write_nofollow(dir.path(), &target, b"escaped");
        assert!(
            result.is_err(),
            "anchored write must fail after parent swap"
        );
        assert!(
            !outside_file.exists(),
            "must not write through swapped parent"
        );
    }

    #[test]
    fn read_after_leaf_symlink_swap_does_not_escape() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("secret.txt");
        fs::write(&leaf, "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("leaked.txt");
        fs::write(&outside_file, "OUTSIDE-SECRET").unwrap();
        fs::remove_file(&leaf).unwrap();
        std::os::unix::fs::symlink(&outside_file, &leaf).unwrap();
        let result = open_nofollow(dir.path(), &leaf);
        assert!(result.is_err(), "anchored read must fail after leaf swap");
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_preserves_existing_mode_bits() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deploy.sh");
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        write_nofollow(dir.path(), &file, b"new").unwrap();

        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::read(&file).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_rejects_read_only_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("protected");
        fs::write(&file, "keep").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        let error = write_nofollow(dir.path(), &file, b"replace").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&file).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_rejects_leaf_symlink_and_leaves_target_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        fs::write(&target, "target").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let error = write_nofollow(dir.path(), &link, b"replace").unwrap_err();

        assert!(error.to_string().contains("symlink"));
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"target");
    }

    #[cfg(unix)]
    #[test]
    fn unlink_after_parent_symlink_swap_does_not_escape() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        fs::create_dir(&inside).unwrap();
        let target = inside.join("file.txt");
        fs::write(&target, "ok").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("file.txt");
        fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
        fs::remove_dir_all(&inside).unwrap();
        std::os::unix::fs::symlink(outside.path(), &inside).unwrap();
        let result = unlink_nofollow(dir.path(), &target);
        assert!(
            result.is_err(),
            "anchored unlink must fail after parent swap"
        );
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "OUTSIDE-SECRET");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_open_does_not_follow_parent_directory_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        fs::create_dir(&inside).unwrap();
        let target = inside.join("file.txt");
        fs::write(&target, "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("file.txt");
        fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
        fs::remove_dir_all(&inside).unwrap();
        std::os::unix::fs::symlink(outside.path(), &inside).unwrap();

        let result = open_snapshot_nofollow(dir.path(), &target);
        match result {
            Ok(SnapshotOpen::File(mut file)) => {
                let mut body = String::new();
                std::io::Read::read_to_string(&mut file, &mut body).unwrap();
                panic!("parent directory symlink must not capture sentinel: {body}");
            }
            Ok(SnapshotOpen::Absent) => {
                panic!("parent directory symlink must not look like a missing file")
            }
            Ok(SnapshotOpen::Unsupported(_)) | Err(_) => {}
        }
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "OUTSIDE-SECRET");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_open_dangling_parent_symlink_is_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &inside).unwrap();
        let target = inside.join("file.txt");
        match open_snapshot_nofollow(dir.path(), &target) {
            Ok(SnapshotOpen::Absent) => {
                panic!("dangling parent symlink must not be treated as Absent")
            }
            Ok(SnapshotOpen::Unsupported(_)) | Err(_) => {}
            Ok(SnapshotOpen::File(_)) => panic!("dangling parent symlink must not open a file"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn unlink_after_leaf_symlink_swap_does_not_escape() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("victim.txt");
        fs::write(&leaf, "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("leaked.txt");
        fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
        fs::remove_file(&leaf).unwrap();
        std::os::unix::fs::symlink(&sentinel, &leaf).unwrap();
        let result = unlink_nofollow(dir.path(), &leaf);
        assert!(result.is_err(), "anchored unlink must fail after leaf swap");
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "OUTSIDE-SECRET");
        assert!(
            leaf.symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink()),
            "fail closed must not unlink the swapped leaf"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_bounded_nofollow_validates_regular_size_and_symlinks() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let ok_file = dir.path().join("ok.bin");
        fs::write(&ok_file, b"hello").unwrap();
        assert_eq!(
            read_regular_bounded_nofollow(dir.path(), &ok_file, 10).unwrap(),
            BoundedRegularRead::Bytes(b"hello".to_vec())
        );
        assert_eq!(
            read_regular_bounded_nofollow(dir.path(), &ok_file, 4).unwrap(),
            BoundedRegularRead::TooLarge { limit: 4 }
        );

        let outside_file = outside.path().join("out.bin");
        fs::write(&outside_file, b"out").unwrap();
        assert_eq!(
            read_regular_bounded_nofollow(dir.path(), &outside_file, 10).unwrap(),
            BoundedRegularRead::NotUnderRoot
        );

        let sub_link = dir.path().join("sub_link");
        std::os::unix::fs::symlink(outside.path(), &sub_link).unwrap();
        assert!(read_regular_bounded_nofollow(dir.path(), &sub_link.join("out.bin"), 10).is_err());

        let fifo_path = dir.path().join("pipe.bin");
        let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_regular_bounded_nofollow(dir.path(), &fifo_path, 10).unwrap(),
            BoundedRegularRead::NotRegularFile
        );
    }

    #[test]
    fn read_regular_bounded_nofollow_handles_dot_root() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dot_check.txt");
        fs::write(&file, b"ok").unwrap();
        let res = read_regular_bounded_nofollow(Path::new("."), &file, 10);
        // Should return NotUnderRoot cleanly instead of failing with EINVAL on empty root_norm.
        assert!(
            matches!(res, Ok(BoundedRegularRead::NotUnderRoot)),
            "expected NotUnderRoot for dot root with unrelated abs path, got {res:?}"
        );
    }
}
