use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::paths::{canonicalize_nearest_existing, normalize_lexically};

/// Open `path` by walking from an already-opened `root` with `O_NOFOLLOW`.
/// A post-guard symlink swap of a parent or leaf cannot escape `root`.
pub fn open_nofollow(root: &Path, path: &Path) -> io::Result<File> {
    let (parent, leaf) = walk_under_root(root, path, Mkdir::No)?;
    openat_file(&parent, &leaf, OpenMode::Read)
}

pub fn read_to_string_nofollow(root: &Path, path: &Path) -> io::Result<String> {
    let mut file = open_nofollow(root, path)?;
    let mut buf = String::new();
    io::Read::read_to_string(&mut file, &mut buf)?;
    Ok(buf)
}

/// Create parent directories (no-follow), write a sibling temp file, fsync, then
/// rename over the leaf. Does not follow a swapped parent or leaf symlink.
pub fn write_nofollow(root: &Path, path: &Path, contents: &[u8]) -> io::Result<()> {
    let (parent, leaf) = walk_under_root(root, path, Mkdir::Yes)?;
    write_via_temp(&parent, &leaf, contents)
}

/// Unlink a regular file through an anchored parent handle.
pub fn unlink_nofollow(root: &Path, path: &Path) -> io::Result<()> {
    #[cfg(test)]
    fault::take_before_unlink(root, path);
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

/// Open `path` with the parent directory as anchor and `O_NOFOLLOW` on the leaf.
///
/// `Absent` is returned only when the parent can be opened and the leaf is
/// `NotFound`, or when the parent itself is missing (`NotFound`). Permission
/// errors, symlinks, and other failures are never disguised as absence.
pub fn open_snapshot_nofollow(path: &Path) -> io::Result<SnapshotOpen> {
    #[cfg(not(unix))]
    {
        let _ = path;
        return Ok(SnapshotOpen::Unsupported(
            "anchored no-follow I/O is not supported on this platform".into(),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let Some(leaf_os) = path.file_name() else {
            return Ok(SnapshotOpen::Unsupported(
                "path has no leaf component".into(),
            ));
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canon_parent = match std::fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(SnapshotOpen::Absent);
            }
            Err(err) => return Err(err),
        };
        let leaf = std::ffi::CString::new(leaf_os.as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
        })?;
        let dir = match open_dir_nofollow(&canon_parent) {
            Ok(dir) => dir,
            Err(err) if is_nofollow_err(&err) => {
                return Ok(SnapshotOpen::Unsupported("symlink or reparse point".into()));
            }
            Err(err) => return Err(err),
        };
        match openat_file(&dir, &leaf, OpenMode::Read) {
            Ok(file) => Ok(SnapshotOpen::File(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SnapshotOpen::Absent),
            Err(err) if is_nofollow_err(&err) => {
                Ok(SnapshotOpen::Unsupported("symlink or reparse point".into()))
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(unix)]
fn is_nofollow_err(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[derive(Clone, Copy)]
enum Mkdir {
    No,
    Yes,
}

#[derive(Clone, Copy)]
enum OpenMode {
    Read,
    CreateExclusive,
}

pub(crate) fn relative_to_root(root: &Path, path: &Path) -> io::Result<PathBuf> {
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
    use std::os::unix::ffi::OsStrExt;

    let rel = relative_to_root(root, path)?;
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
    let mut current = open_root_dir(root)?;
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
                        mkdirat(current.as_raw_fd_unix(), &cname)?;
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

#[cfg(not(unix))]
fn open_root_dir(_root: &Path) -> io::Result<File> {
    Err(unsupported())
}

#[cfg(unix)]
fn openat_dir(dirfd: i32, name: &std::ffi::CStr) -> io::Result<File> {
    use std::os::unix::io::{FromRawFd, OwnedFd};
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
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
        OpenMode::CreateExclusive => {
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC
        }
    };
    let fd = unsafe { libc::openat(parent.as_raw_fd(), leaf.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

#[cfg(not(unix))]
fn openat_file(_parent: &File, _leaf: &std::ffi::CStr, _mode: OpenMode) -> io::Result<File> {
    Err(unsupported())
}

#[cfg(unix)]
fn write_via_temp(parent: &File, leaf: &std::ffi::CStr, contents: &[u8]) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let tmp_name = format!(".nanobuild-tmp-{}", uuid::Uuid::now_v7());
    let tmp_c = std::ffi::CString::new(tmp_name.into_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "tmp name contains NUL"))?;
    let mut tmp = openat_file(parent, &tmp_c, OpenMode::CreateExclusive)?;
    let write_result = (|| {
        tmp.write_all(contents)?;
        tmp.flush()?;
        tmp.sync_all()?;
        renameat(parent, &tmp_c, leaf)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = unlinkat(parent.as_raw_fd(), &tmp_c);
    }
    write_result
}

#[cfg(not(unix))]
fn write_via_temp(_parent: &File, _leaf: &std::ffi::CStr, _contents: &[u8]) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(unix)]
fn renameat(parent: &File, tmp: &std::ffi::CStr, leaf: &std::ffi::CStr) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe {
        libc::renameat(
            parent.as_raw_fd(),
            tmp.as_ptr(),
            parent.as_raw_fd(),
            leaf.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
pub(crate) mod fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static BEFORE_UNLINK: Mutex<Vec<(PathBuf, Box<dyn FnOnce() + Send>)>> = Mutex::new(Vec::new());

    pub fn set_before_unlink_for(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        BEFORE_UNLINK
            .lock()
            .expect("unlink fault")
            .push((path, Box::new(hook)));
    }

    pub fn take_before_unlink(_root: &Path, path: &Path) {
        let hook = {
            let mut pending = BEFORE_UNLINK.lock().expect("unlink fault");
            pending
                .iter()
                .position(|(p, _)| p == path)
                .map(|index| pending.remove(index).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
}
