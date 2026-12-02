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

pub fn resolve_session_path(cwd: &Path, session_home: Option<&Path>, raw: &str) -> PathBuf {
    if raw.is_empty() || raw == "." {
        return cwd.to_path_buf();
    }
    if let Some(home) = session_home {
        if !home.as_os_str().is_empty() {
            if matches!(raw, "~" | "$HOME" | "${HOME}") {
                return home.to_path_buf();
            }
            if let Some(rest) = raw
                .strip_prefix("~/")
                .or_else(|| raw.strip_prefix("$HOME/"))
                .or_else(|| raw.strip_prefix("${HOME}/"))
            {
                return if rest.is_empty() {
                    home.to_path_buf()
                } else {
                    home.join(rest)
                };
            }
        }
    }
    resolve_path(cwd, raw)
}

pub fn format_session_display_path(cwd: &Path, session_home: Option<&Path>, path: &Path) -> String {
    format_session_display_path_inner(cwd, session_home, path, true)
}

pub fn format_session_display_path_lexical(
    cwd: &Path,
    session_home: Option<&Path>,
    path: &Path,
) -> String {
    format_session_display_path_inner(cwd, session_home, path, false)
}

fn format_session_display_path_inner(
    cwd: &Path,
    session_home: Option<&Path>,
    path: &Path,
    allow_canonicalize: bool,
) -> String {
    let resolved = if path.as_os_str().is_empty() {
        cwd.to_path_buf()
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let norm = normalize_lexically(&resolved);
    if norm.as_os_str().is_empty() {
        return ".".to_string();
    }
    if !cwd.as_os_str().is_empty() {
        if let Some(rel) = strip_relative_to_root(&norm, &resolved, cwd, allow_canonicalize) {
            return if rel.as_os_str().is_empty() {
                ".".to_string()
            } else {
                path_to_unix(&rel)
            };
        }
    }
    if let Some(home) = session_home {
        if !home.as_os_str().is_empty() {
            if let Some(rel) = strip_relative_to_root(&norm, &resolved, home, allow_canonicalize) {
                return if rel.as_os_str().is_empty() {
                    "$HOME".to_string()
                } else {
                    format!("$HOME/{}", path_to_unix(&rel))
                };
            }
        }
    }
    path_to_unix(&norm)
}

pub fn scrub_home_dir_text(text: &str, session_home: Option<&Path>) -> String {
    let Some(home) = session_home else {
        return text.to_string();
    };
    if home.as_os_str().is_empty() {
        return text.to_string();
    }
    let mut candidates = Vec::new();
    let push_candidate = |out: &mut Vec<String>, p: &Path| {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches(['/', '\\']).to_string();
        let is_drive_root = trimmed.len() == 2
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':';
        if trimmed.is_empty() || trimmed == "/" || is_drive_root {
            return;
        }
        if !out.contains(&trimmed) {
            out.push(trimmed.clone());
        }
        if trimmed.contains('\\') {
            let unix = trimmed.replace('\\', "/");
            if !out.contains(&unix) {
                out.push(unix);
            }
        }
    };
    push_candidate(&mut candidates, &normalize_lexically(home));
    push_candidate(&mut candidates, home);
    if let Ok(canon) = std::fs::canonicalize(home) {
        push_candidate(&mut candidates, &canon);
    }
    if candidates.is_empty() {
        return text.to_string();
    }
    candidates.sort_by_key(|b| std::cmp::Reverse(b.len()));

    let mut out = text.to_string();
    for needle in candidates {
        out = replace_home_prefix_boundary(&out, &needle);
    }
    out
}

fn replace_home_prefix_boundary(input: &str, needle: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(needle) {
        let after = &rest[idx + needle.len()..];
        let prev_char = rest[..idx]
            .chars()
            .next_back()
            .or_else(|| out.chars().next_back());
        let left_boundary_ok = prev_char
            .is_none_or(|ch| !ch.is_alphanumeric() && !matches!(ch, '_' | '-' | '.' | '/' | '\\'));
        let right_boundary_ok = after
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_alphanumeric() && !matches!(ch, '_' | '-' | '.'));
        out.push_str(&rest[..idx]);
        if left_boundary_ok && right_boundary_ok {
            out.push_str("$HOME");
        } else {
            out.push_str(needle);
        }
        rest = after;
    }
    if rest.len() == input.len() {
        return input.to_string();
    }
    out.push_str(rest);
    out
}

fn strip_relative_to_root(
    norm_path: &Path,
    raw_path: &Path,
    root: &Path,
    allow_canonicalize: bool,
) -> Option<PathBuf> {
    let norm_root = normalize_lexically(root);
    if let Ok(rel) = norm_path.strip_prefix(&norm_root) {
        return Some(rel.to_path_buf());
    }
    if !allow_canonicalize {
        return None;
    }
    if let Ok(canon_root) = std::fs::canonicalize(root) {
        if let Ok(rel) = norm_path.strip_prefix(&canon_root) {
            return Some(rel.to_path_buf());
        }
        let canon_or_ancestor = std::fs::canonicalize(raw_path)
            .unwrap_or_else(|_| normalize_path(norm_path.to_path_buf()));
        if let Ok(rel) = canon_or_ancestor.strip_prefix(&canon_root) {
            return Some(rel.to_path_buf());
        }
    }
    None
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

#[cfg(test)]
mod path_regression_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn format_session_display_path_lexical_never_canonicalizes_and_local_keeps_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let real_root = tmp.path().join("real");
        let link_root = tmp.path().join("link");
        std::fs::create_dir_all(real_root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
        let target = real_root.join("sub/file.txt");
        std::fs::write(&target, "hi").unwrap();

        assert_eq!(
            format_session_display_path(&link_root, None, &target),
            "sub/file.txt"
        );
        let lexical = format_session_display_path_lexical(&link_root, None, &target);
        assert_ne!(lexical, "sub/file.txt");
        assert!(lexical.ends_with("/real/sub/file.txt"), "{lexical}");
        assert_eq!(
            format_session_display_path_lexical(&link_root, None, &link_root.join("sub/file.txt")),
            "sub/file.txt"
        );
        assert_eq!(
            format_session_display_path(&link_root, None, &real_root.join("missing/next.txt")),
            "missing/next.txt"
        );
    }

    #[test]
    fn scrub_home_dir_text_enforces_left_and_right_boundaries() {
        let home = Path::new("/Users/alice");
        let input = "/Users/alice/work \"/Users/alice/.env\" foo/Users/alice/bar my_prefix/Users/alice/baz /Users/alice_extra/x";
        let scrubbed = scrub_home_dir_text(input, Some(home));
        assert_eq!(
            scrubbed,
            "$HOME/work \"$HOME/.env\" foo/Users/alice/bar my_prefix/Users/alice/baz /Users/alice_extra/x"
        );
    }

    #[cfg(unix)]
    #[test]
    fn strip_relative_to_root_resolves_dotdot_in_missing_subtree_under_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let target = link
            .join("missing_a")
            .join("..")
            .join("missing_b")
            .join("f.txt");
        let norm_target = normalize_lexically(&target);
        assert_eq!(
            strip_relative_to_root(&norm_target, &target, &real, true),
            Some(PathBuf::from("missing_b/f.txt"))
        );
        assert_eq!(
            strip_relative_to_root(&norm_target, &target, &real, false),
            None
        );
    }

    #[test]
    fn scrub_home_dir_text_skips_drive_root_and_scrubs_forward_slash_variant() {
        let drive_root = Path::new(r"C:\");
        let input = r"C:\work\file";
        assert_eq!(scrub_home_dir_text(input, Some(drive_root)), input);

        let win_home = Path::new(r"C:\Users\alice");
        assert_eq!(
            scrub_home_dir_text("path C:/Users/alice/repo here", Some(win_home)),
            "path $HOME/repo here"
        );
    }
}
