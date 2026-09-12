use std::io;
use std::path::{Component, Path, PathBuf};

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
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(component),
            },
            other => stack.push(other),
        }
    }
    stack.iter().map(|c| c.as_os_str()).collect()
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
