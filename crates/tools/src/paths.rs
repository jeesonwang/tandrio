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

// Session labels must retain literal Unix backslashes. Only Windows uses
// them as separators. Policy matching has its own path normalization.
fn native_path_text(path: &Path) -> String {
    if cfg!(windows) {
        path_to_unix(path)
    } else {
        path.to_string_lossy().into_owned()
    }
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
                native_path_text(&rel)
            };
        }
    }
    if let Some(home) = session_home {
        if !home.as_os_str().is_empty() && home.is_absolute() {
            if let Some(rel) = strip_relative_to_root(&norm, &resolved, home, allow_canonicalize) {
                return if rel.as_os_str().is_empty() {
                    "$HOME".to_string()
                } else {
                    format!("$HOME/{}", native_path_text(&rel))
                };
            }
        }
    }
    native_path_text(&norm)
}

pub fn scrub_home_dir_text(text: &str, session_home: Option<&Path>) -> String {
    scrub_home_dir_text_with_mode(text, session_home, true)
}

pub fn scrub_home_dir_text_lexical(text: &str, session_home: Option<&Path>) -> String {
    scrub_home_dir_text_with_mode(text, session_home, false)
}

fn is_home_dir_path(home: &Path) -> bool {
    if home.as_os_str().is_empty() {
        return false;
    }
    if home.is_absolute() {
        return true;
    }
    let s = home.to_string_lossy();
    let bare = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix("//?/"))
        .unwrap_or(&s);
    bare.len() >= 2 && bare.as_bytes()[0].is_ascii_alphabetic() && bare.as_bytes()[1] == b':'
}

pub fn scrub_home_dir_text_with_mode(
    text: &str,
    session_home: Option<&Path>,
    allow_canonicalize: bool,
) -> String {
    let Some(home) = session_home else {
        return text.to_string();
    };
    if !is_home_dir_path(home) {
        return text.to_string();
    }
    let mut candidates = Vec::new();
    let push_candidate = |out: &mut Vec<String>, p: &Path| {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches(['/', '\\']).to_string();
        let bare = trimmed
            .strip_prefix(r"\\?\")
            .or_else(|| trimmed.strip_prefix("//?/"))
            .unwrap_or(&trimmed);
        let is_drive_root = bare.len() == 2
            && bare.as_bytes()[0].is_ascii_alphabetic()
            && bare.as_bytes()[1] == b':';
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
        } else if trimmed.contains('/')
            && bare.len() >= 2
            && bare.as_bytes()[0].is_ascii_alphabetic()
            && bare.as_bytes()[1] == b':'
        {
            let win = trimmed.replace('/', "\\");
            if !out.contains(&win) {
                out.push(win);
            }
        }
    };
    push_candidate(&mut candidates, &normalize_lexically(home));
    push_candidate(&mut candidates, home);
    if allow_canonicalize {
        if let Ok(canon) = std::fs::canonicalize(home) {
            push_candidate(&mut candidates, &canon);
        }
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
    let Some(first_ch) = needle.chars().next() else {
        return input.to_string();
    };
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
            rest = after;
        } else {
            out.push(first_ch);
            rest = &rest[idx + first_ch.len_utf8()..];
        }
    }
    if out.is_empty() {
        return input.to_string();
    }
    out.push_str(rest);
    out
}

fn strip_lexical_prefix(
    norm_path: &Path,
    norm_root: &Path,
    root_is_empty: bool,
) -> Option<PathBuf> {
    if root_is_empty {
        return None;
    }
    if norm_root.as_os_str().is_empty() {
        return (!norm_path.is_absolute()
            && !matches!(
                norm_path.components().next(),
                Some(std::path::Component::ParentDir)
            ))
        .then(|| norm_path.to_path_buf());
    }
    if norm_path.is_absolute() != norm_root.is_absolute() {
        return None;
    }
    norm_path
        .strip_prefix(norm_root)
        .ok()
        .map(Path::to_path_buf)
}

fn resolve_local_canonical_or_ancestor(raw_path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(raw_path) {
        return canon;
    }
    let mut cur = PathBuf::new();
    let mut missing_depth = 0usize;
    for comp in raw_path.components() {
        match comp {
            std::path::Component::Prefix(p) => {
                cur.push(p.as_os_str());
            }
            std::path::Component::RootDir => {
                cur.push(comp.as_os_str());
            }
            std::path::Component::CurDir => {
                if cur.as_os_str().is_empty() {
                    if let Ok(canon) = std::fs::canonicalize(".") {
                        cur = canon;
                    } else {
                        cur.push(".");
                    }
                }
            }
            std::path::Component::ParentDir => {
                if missing_depth > 0 {
                    cur.pop();
                    missing_depth -= 1;
                } else {
                    if cur.as_os_str().is_empty() {
                        if let Ok(canon) = std::fs::canonicalize(".") {
                            cur = canon;
                        }
                    }
                    cur.push("..");
                    if let Ok(canon) = std::fs::canonicalize(&cur) {
                        cur = canon;
                    } else {
                        missing_depth = 1;
                    }
                }
            }
            std::path::Component::Normal(part) => {
                if cur.as_os_str().is_empty() && !raw_path.is_absolute() {
                    if let Ok(canon) = std::fs::canonicalize(".") {
                        cur = canon;
                    }
                }
                if missing_depth == 0 {
                    let next = cur.join(part);
                    if let Ok(canon) = std::fs::canonicalize(&next) {
                        cur = canon;
                    } else {
                        cur = next;
                        missing_depth = 1;
                    }
                } else {
                    cur.push(part);
                    missing_depth += 1;
                }
            }
        }
    }
    cur
}

fn strip_relative_to_root(
    norm_path: &Path,
    raw_path: &Path,
    root: &Path,
    allow_canonicalize: bool,
) -> Option<PathBuf> {
    let norm_root = normalize_lexically(root);
    if !allow_canonicalize {
        return strip_lexical_prefix(norm_path, &norm_root, root.as_os_str().is_empty());
    }
    let has_parent_dir = raw_path
        .components()
        .any(|comp| matches!(comp, std::path::Component::ParentDir));
    if !has_parent_dir {
        if let Some(rel) = strip_lexical_prefix(norm_path, &norm_root, root.as_os_str().is_empty())
        {
            return Some(rel);
        }
    }
    if let Ok(canon_root) = std::fs::canonicalize(root) {
        if !has_parent_dir {
            if let Ok(rel) = norm_path.strip_prefix(&canon_root) {
                return Some(rel.to_path_buf());
            }
        }
        let canon_or_ancestor = resolve_local_canonical_or_ancestor(raw_path);
        if let Ok(rel) = canon_or_ancestor.strip_prefix(&canon_root) {
            return Some(rel.to_path_buf());
        }
        return None;
    }
    strip_lexical_prefix(norm_path, &norm_root, root.as_os_str().is_empty())
}

pub fn workspace_display_path(cwd: &Path, raw: &str) -> String {
    workspace_path_text(cwd, raw, path_to_unix)
}

/// Format a file target for a single line of a terminal.
/// Reserve the approval question mark and the wrapped-space marker. Escape
/// literal backslashes as well so escape sequences cannot alias filenames.
pub fn terminal_file_path(cwd: Option<&Path>, raw: &str) -> String {
    let path = match cwd {
        Some(cwd) => workspace_path_text(cwd, raw, native_path_text),
        None => native_path_text(Path::new(raw)),
    };
    // Format controls, default-ignorables and the blank braille cell can
    // otherwise leave two different approval targets visually identical.
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Default_Ignorable_Code_Point}\p{Cf}\u{2800}]")
            .expect("valid Unicode file path properties")
    });
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '\\' | '\r' | '\n' | '\t' => out.extend(c.escape_debug()),
            '?' | '␠' => out.extend(c.escape_unicode()),
            ' '..='~' => out.push(c),
            _ if c.is_whitespace()
                || c.is_control()
                || INVISIBLE.is_match(c.encode_utf8(&mut [0; 4])) =>
            {
                out.extend(c.escape_unicode())
            }
            _ => out.push(c),
        }
    }
    out
}

fn workspace_path_text(cwd: &Path, raw: &str, display: fn(&Path) -> String) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let cwd = normalize_lexically(cwd);
    let resolved = normalize_lexically(&resolve_path(&cwd, raw));
    match resolved.strip_prefix(&cwd) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_string(),
        Ok(relative) => display(relative),
        Err(_) => display(&resolved),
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

/// Native history and locks name the entry, even when a save replaces its inode.
/// Only macOS probes the volume for case and Unicode aliases. Other platforms
/// and failed lookups retain the requested leaf spelling.
pub(crate) fn native_file_path(path: &Path) -> PathBuf {
    let Ok(entry) = canonical_directory_entry(path) else {
        return normalize_lexically(path);
    };
    #[cfg(target_os = "macos")]
    if let Some(name) = stored_entry_name(libc::AT_FDCWD, &entry) {
        return entry.with_file_name(name);
    }
    entry
}

/// Only for conservative invalidation membership, never for granting
/// permission or reusing coverage. The volume can retain a new Unicode
/// spelling after a rename, even if it resolves both spellings identically.
#[cfg(target_os = "macos")]
pub(crate) fn native_invalidation_spelling(path: &Path) -> Vec<u8> {
    use core_foundation::base::TCFType;
    use core_foundation::string::{
        CFString, CFStringGetFileSystemRepresentation,
        CFStringGetMaximumSizeOfFileSystemRepresentation,
    };

    let folded = path.to_string_lossy().to_lowercase().to_uppercase();
    if folded.is_ascii() {
        return folded.into_bytes();
    }
    let text = CFString::new(&folded);
    let string = text.as_concrete_TypeRef();
    // SAFETY: text owns the immutable CFString throughout both calls.
    let capacity = unsafe { CFStringGetMaximumSizeOfFileSystemRepresentation(string) };
    if capacity <= 0 {
        return folded.into_bytes();
    }
    let mut bytes = vec![0u8; capacity as usize];
    // SAFETY: bytes has exactly capacity writable bytes, including space
    // for the trailing NUL requested by Core Foundation.
    if unsafe { CFStringGetFileSystemRepresentation(string, bytes.as_mut_ptr().cast(), capacity) }
        == 0
    {
        return folded.into_bytes();
    }
    if let Some(end) = bytes.iter().position(|b| *b == 0) {
        bytes.truncate(end);
    }
    bytes
}

/// Query just the name of this entry. No directory listing, file contents or
/// symlink target are needed. The volume decides case and Unicode equivalence.
#[cfg(target_os = "macos")]
pub(crate) fn stored_entry_name(fd: libc::c_int, path: &Path) -> Option<std::ffi::OsString> {
    use std::ffi::{CStr, CString, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // getattrlist returns the total length, then an attrreference_t whose
    // signed offset is relative to the start of that reference.
    const BUF_SIZE: usize = 12 + libc::PATH_MAX as usize;
    #[repr(align(8))]
    struct AttrBuffer([u8; BUF_SIZE]);
    let mut storage = AttrBuffer([0; BUF_SIZE]);
    let buf = &mut storage.0;
    // SAFETY: path is NUL-terminated, attrs is initialized, and the buffer
    // is aligned and writable for the supplied length for the entire call.
    let status = unsafe {
        libc::getattrlistat(
            fd,
            path.as_ptr(),
            (&raw mut attrs).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            (libc::FSOPT_NOFOLLOW | libc::FSOPT_NOFOLLOW_ANY).into(),
        )
    };
    if status != 0 {
        return None;
    }
    let total = u32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    let offset = i32::from_ne_bytes(buf[4..8].try_into().ok()?);
    let len = u32::from_ne_bytes(buf[8..12].try_into().ok()?) as usize;
    let data = buf.get(4..total)?.get(usize::try_from(offset).ok()?..)?;
    let name = OsStr::from_bytes(CStr::from_bytes_with_nul(data.get(..len)?).ok()?.to_bytes());
    (Path::new(name).file_name() == Some(name)).then(|| name.to_owned())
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
fn edit_labels_distinguish_literal_escapes_and_invisible_unicode() {
    let targets = [
        "A/B",
        r"A\B",
        "A B",
        "A␠B",
        "AB",
        "A\u{200b}B",
        r"A\u{200b}B",
        "A\u{fe0f}B",
        "A\u{e0001}B",
        "A\u{115f}B",
        "A\u{2800}B",
        "A\u{ad}B",
    ];
    let labels: std::collections::HashSet<_> = targets
        .iter()
        .map(|path| terminal_file_path(Some(Path::new("/repo")), path))
        .collect();
    assert_eq!(labels.len(), targets.len());
    assert!(labels.iter().all(|label| label.is_ascii()), "{labels:?}");
    assert_eq!(
        terminal_file_path(None, "文档/O'Brien.txt"),
        "文档/O'Brien.txt"
    );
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

    #[cfg(unix)]
    #[test]
    fn strip_relative_to_root_rejects_dot_root_against_abs_and_handles_symlink_dotdot() {
        assert_eq!(
            format_session_display_path(
                Path::new("."),
                Some(Path::new("/Users/alice")),
                Path::new("/Users/alice/.env")
            ),
            "$HOME/.env"
        );
        assert_eq!(
            format_session_display_path(
                Path::new("/tmp"),
                Some(Path::new(".")),
                Path::new("/etc/passwd")
            ),
            "/etc/passwd"
        );

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let outside = dir.path().join("outside");
        let nested = outside.join("nested");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&nested, repo.join("link")).unwrap();

        let escaping = repo.join("link").join("..").join("secret.txt");
        let norm_escaping = normalize_lexically(&escaping);
        assert_eq!(
            strip_relative_to_root(&norm_escaping, &escaping, &repo, true),
            None
        );
        let displayed = format_session_display_path(&repo, None, &escaping);
        assert_ne!(
            displayed, "secret.txt",
            "escaping symlink/.. collapsed into cwd"
        );
    }

    #[cfg(unix)]
    #[test]
    fn scrub_home_dir_text_edge_cases_and_lexical_mode() {
        let verbatim = Path::new(r"\\?\C:\");
        assert_eq!(
            scrub_home_dir_text(r"\\?\C:\secret", Some(verbatim)),
            r"\\?\C:\secret"
        );

        let forward_win = Path::new("C:/Users/alice");
        assert_eq!(
            scrub_home_dir_text(r"at C:\Users\alice\repo\a.rs", Some(forward_win)),
            r"at $HOME\repo\a.rs"
        );

        let overlap_home = Path::new("/Users/a /Users/a");
        assert_eq!(
            scrub_home_dir_text("foo/Users/a /Users/a /Users/a/file", Some(overlap_home)),
            "foo/Users/a $HOME/file"
        );

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real_msg = format!("missing {}/f.txt", real.display());
        assert_eq!(
            scrub_home_dir_text_lexical(&real_msg, Some(&link)),
            real_msg
        );
    }
}
