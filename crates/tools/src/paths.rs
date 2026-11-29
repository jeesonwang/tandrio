use std::io;
use std::path::{Path, PathBuf};

pub fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    if raw.is_empty() || raw == "." {
        return cwd.to_path_buf();
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(raw)
    }
}

pub fn workspace_display_path(cwd: &Path, raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let cwd = normalize_lexically(cwd);
    let resolved = normalize_lexically(&resolve_path(&cwd, raw));
    match resolved.strip_prefix(&cwd) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_string(),
        Ok(relative) => path_to_unix(relative),
        Err(_) => path_to_unix(&resolved),
    }
}

pub fn normalize_lexically(path: &Path) -> PathBuf {
    protocol::workspace::normalize_lexically(path)
}

/// Logical path under `root`. Relative inputs join `root`; `.` and `..` collapse.
/// This never canonicalizes, so it cannot prove a remote path on this machine.
pub fn logical_workspace_path(root: &Path, raw: &Path) -> PathBuf {
    let joined = if raw.as_os_str().is_empty() || raw == Path::new(".") {
        root.to_path_buf()
    } else if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    normalize_lexically(&joined)
}

pub fn normalize_path(path: PathBuf) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    let mut rest = Vec::new();
    let mut cursor = path.as_path();
    while let Some(name) = cursor.file_name() {
        rest.push(name.to_os_string());
        match cursor.parent() {
            Some(parent) => {
                if let Ok(canon) = parent.canonicalize() {
                    let mut out = canon;
                    for part in rest.iter().rev() {
                        out.push(part);
                    }
                    return out;
                }
                cursor = parent;
            }
            None => break,
        }
    }
    path
}

/// Canonicalize the nearest existing ancestor, then append the missing suffix.
/// Any permission or illegal-path error fails closed.
pub fn canonicalize_nearest_existing(path: &Path) -> io::Result<PathBuf> {
    let path = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalize_lexically(path)
    };
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path;
    loop {
        match cursor.symlink_metadata() {
            Ok(_) => {
                let canon = std::fs::canonicalize(&cursor)?;
                let mut out = canon;
                for part in rest.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let name = cursor.file_name().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no existing ancestor for {}", cursor.display()),
                    )
                })?;
                rest.push(name.to_os_string());
                match cursor.parent() {
                    Some(parent) if parent.as_os_str() != cursor.as_os_str() => {
                        cursor = parent.to_path_buf();
                    }
                    _ => return Err(err),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Canonicalize the parent (possibly still absent), retaining the literal leaf name.
pub(crate) fn canonical_directory_entry(path: &Path) -> io::Result<PathBuf> {
    let normalized = normalize_lexically(path);
    let (Some(parent), Some(leaf)) = (normalized.parent(), normalized.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path requires a file name",
        ));
    };
    Ok(canonicalize_nearest_existing(parent)?.join(leaf))
}

/// Opaque, lossless identity for a native directory entry. UTF-8 paths keep
/// their existing spelling; the fallback cannot collide with an absolute path.
pub(crate) fn native_entry_identity(path: &Path) -> String {
    match path.to_str() {
        Some(path) => path.to_owned(),
        None => {
            use std::fmt::Write;
            let mut identity = String::from("native-entry:");
            for byte in path.as_os_str().as_encoded_bytes() {
                write!(&mut identity, "{byte:02x}").expect("write to String");
            }
            identity
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn native_entry_identity_preserves_non_utf8_components() {
    use std::os::unix::ffi::OsStringExt;
    let first = PathBuf::from(std::ffi::OsString::from_vec(b"/root-\xff/note".to_vec()));
    let second = PathBuf::from(std::ffi::OsString::from_vec(b"/root-\xfe/note".to_vec()));
    assert_eq!(first.to_string_lossy(), second.to_string_lossy());
    assert_ne!(
        native_entry_identity(&first),
        native_entry_identity(&second)
    );
    assert_ne!(
        native_entry_identity(&first),
        native_entry_identity(Path::new(&*first.to_string_lossy()))
    );
    assert_eq!(native_entry_identity(Path::new("/root/note")), "/root/note");
}

pub fn path_to_unix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}
