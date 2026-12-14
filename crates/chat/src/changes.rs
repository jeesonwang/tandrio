use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::persist;

/// Read cap for one changes sidecar. Schema checks stay in the ledger restore.
const CHANGES_FILE_LIMIT: usize = 64 * 1024 * 1024;

/// `<id>.jsonl` becomes `<id>.jsonl.changes.json`. The extension is not replaced.
pub fn changes_path_for(session_path: &Path) -> PathBuf {
    let mut name = session_path.file_name().unwrap_or_default().to_os_string();
    name.push(".changes.json");
    session_path.with_file_name(name)
}

pub fn changes_lock_path(session_path: &Path) -> PathBuf {
    let mut name = changes_path_for(session_path)
        .file_name()
        .unwrap_or_default()
        .to_os_string();
    name.push(".lock");
    session_path.with_file_name(name)
}

pub fn changes_temp_prefix(session_path: &Path) -> String {
    let mut name = changes_path_for(session_path)
        .file_name()
        .unwrap_or_default()
        .to_os_string();
    name.push(".atomic-");
    name.to_string_lossy().into_owned()
}

/// Missing file is `Ok(None)`. Symlinks and oversize files are errors.
/// The bytes are not interpreted here.
pub fn read_changes_bytes(session_path: &Path) -> io::Result<Option<Vec<u8>>> {
    let path = changes_path_for(session_path);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "changes ledger must be a regular file",
        ));
    }
    if meta.len() > CHANGES_FILE_LIMIT as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "changes ledger is too large",
        ));
    }
    let mut file = std::fs::File::open(&path)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        if bytes.len().saturating_add(read) > CHANGES_FILE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "changes ledger is too large",
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(Some(bytes))
}

pub fn write_changes_bytes_atomic(session_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let path = changes_path_for(session_path);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "changes ledger must be a regular file",
            ));
        }
    }
    persist::write_private_bytes_atomic(&path, bytes)
}

/// Holds the session write lock for the whole `update`.
///
/// Callers run this inside a bounded blocking task. The lock is a file lock
/// plus an in-process mutex; the atomic rename inside `update` is separate.
pub fn with_changes_lock<T>(
    session_path: &Path,
    update: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let key = changes_path_for(session_path);
    let mutex = process_mutex(&key);
    let _process = mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _file = lock_file(session_path)?;
    update()
}

fn process_mutex(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = map.get(path).and_then(Weak::upgrade) {
        return existing;
    }
    if map.len() > 256 {
        map.retain(|_, weak| weak.strong_count() > 0);
    }
    let mutex = Arc::new(Mutex::new(()));
    map.insert(path.to_path_buf(), Arc::downgrade(&mutex));
    mutex
}

fn lock_file(session_path: &Path) -> io::Result<FileLock> {
    let path = changes_lock_path(session_path);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    for _ in 0..16 {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(&path)?;
        let meta = file.metadata()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "changes lock must be a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            match std::fs::symlink_metadata(&path) {
                Ok(path_meta)
                    if !path_meta.file_type().is_symlink()
                        && path_meta.is_file()
                        && path_meta.dev() == meta.dev()
                        && path_meta.ino() == meta.ino() =>
                {
                    return Ok(FileLock { file });
                }
                Ok(path_meta) if path_meta.file_type().is_symlink() || !path_meta.is_file() => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "changes lock must be a regular file",
                    ));
                }
                _ => continue,
            }
        }
        #[cfg(not(unix))]
        return Ok(FileLock { file });
    }
    Err(io::Error::other(
        "changes lock file replaced while acquiring lock",
    ))
}

struct FileLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

impl Drop for FileLock {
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{
        changes_lock_path, changes_path_for, read_changes_bytes, with_changes_lock,
        write_changes_bytes_atomic,
    };
    use crate::persist::fault;
    use crate::remove_session_artifacts;

    #[test]
    fn session_changes_store_roundtrips_private_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("sess.jsonl");
        std::fs::write(&session, b"session").unwrap();
        let path = changes_path_for(&session);
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("sess.jsonl.changes.json")
        );
        let payload = b"{\"schema\":1,\"keep\":true}";
        write_changes_bytes_atomic(&session, payload).unwrap();
        assert_eq!(
            read_changes_bytes(&session).unwrap().as_deref(),
            Some(payload.as_slice())
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn session_changes_store_atomic_failure_preserves_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("sess.jsonl");
        let path = changes_path_for(&session);
        write_changes_bytes_atomic(&session, b"previous").unwrap();
        let before = std::fs::read(&path).unwrap();
        fault::fail_atomic_replace_for(path.clone());
        let error = write_changes_bytes_atomic(&session, b"next").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("injected atomic replace failure"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn session_changes_store_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("sess.jsonl");
        let path = changes_path_for(&session);
        let target = dir.path().join("real.json");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let error = read_changes_bytes(&session).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
        let error = write_changes_bytes_atomic(&session, b"overwrite").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    }

    #[test]
    fn session_changes_store_lock_rejects_symlink_without_changing_target() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("sess.jsonl");
        let target = dir.path().join("outside.txt");
        std::fs::write(&target, b"unchanged").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&target, changes_lock_path(&session)).unwrap();
        let mut entered = false;
        let result = with_changes_lock(&session, || {
            entered = true;
            Ok(())
        });
        assert!(result.is_err(), "a symlink must not become the ledger lock");
        assert!(
            !entered,
            "the transaction must not run with an invalid lock"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"unchanged");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[tokio::test]
    async fn session_changes_store_delete_cleans_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("sess.jsonl");
        std::fs::write(&session, b"session").unwrap();
        write_changes_bytes_atomic(&session, b"ledger").unwrap();
        let lock = changes_lock_path(&session);
        std::fs::write(&lock, b"lock").unwrap();
        let temp = dir.path().join("sess.jsonl.changes.json.atomic-test.tmp");
        std::fs::write(&temp, b"temp").unwrap();
        remove_session_artifacts(&session).await.unwrap();
        assert!(!changes_path_for(&session).exists());
        assert!(lock.exists(), "live changes lock anchor must be preserved");
        assert!(!temp.exists());
        assert!(!session.exists());
        remove_session_artifacts(&session).await.unwrap();
    }
}
