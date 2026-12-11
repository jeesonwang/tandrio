use std::borrow::Cow;
#[cfg(test)]
use std::fs;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::process::{Command, Stdio};
#[cfg(test)]
use std::sync::mpsc;
use std::time::Duration;

use protocol::file_mention::{parse_line_suffix, parse_quoted_path, MentionLines};

pub(crate) mod cache;
#[cfg(test)]
mod perf_tests;
pub(crate) mod search;
pub(crate) mod worker;

#[allow(unused_imports, dead_code)]
// Consumed by background worker & TUI completion in Tasks 2-3.
pub(crate) use cache::{CachedDirScan, DirCacheKey, MentionDirCache};
#[allow(unused_imports, dead_code)]
// Consumed by background worker & TUI completion in Tasks 2-3.
pub(crate) use search::{
    list_shallow_dir_entries, rank_bounded_mentions, MentionRankSignals, OwnedMentionHit,
};
#[cfg(test)]
#[allow(unused_imports, dead_code)]
pub(crate) use worker::MentionWorkerHooks;
#[allow(unused_imports, dead_code)]
// Consumed by Task 3 TUI completion integration.
pub(crate) use worker::{
    ComposerTarget, MentionQuery, MentionSearchEngine, MentionSearchPhase, MentionSearchUpdate,
};

#[allow(dead_code)] // Consumed by Task 2 background search worker.
pub(crate) const DEEP_SEARCH_TIMEOUT: Duration = Duration::from_millis(1500);
#[allow(dead_code)] // Consumed by Task 2/3 candidate capping.
pub(crate) const MAX_MENTION_CANDIDATES: usize = 25;
pub(crate) const DIR_CACHE_TTL: Duration = Duration::from_secs(2);
pub(crate) const MAX_DIR_CACHE_ENTRIES: usize = 100;

#[cfg(test)]
const MAX_MENTION_FILES: usize = 5000;
#[cfg(test)]
const GIT_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) const SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "dist",
    "build",
    "__pycache__",
];

#[cfg(test)]
pub fn list_mention_files(cwd: &Path) -> (Vec<String>, bool) {
    match list_git_mention_files(cwd) {
        Some(result) => result,
        None => walk_mention_files(cwd),
    }
}

#[cfg(test)]
pub fn filter_mention_files<'a>(files: &'a [String], needle: &str) -> Vec<&'a str> {
    rank_mention_files(files, needle)
        .into_iter()
        .map(|hit| hit.path)
        .collect()
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MentionHit<'a> {
    pub path: &'a str,
    pub indices: Vec<usize>,
}

#[cfg(test)]
pub(crate) fn rank_mention_files<'a>(files: &'a [String], needle: &str) -> Vec<MentionHit<'a>> {
    let needle = needle
        .strip_prefix("@\"")
        .and_then(parse_quoted_path)
        .map_or_else(
            || Cow::Borrowed(mention_filter_needle(needle)),
            |(path, _)| path,
        );
    if needle.is_empty() {
        return files
            .iter()
            .map(|path| MentionHit {
                path,
                indices: Vec::new(),
            })
            .collect();
    }
    let mut hits: Vec<(i32, usize, MentionHit<'a>)> = files
        .iter()
        .enumerate()
        .filter_map(|(orig, path)| {
            fuzzy_match(path, &needle)
                .map(|(score, indices)| (score, orig, MentionHit { path, indices }))
        })
        .collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|(_, _, hit)| hit).collect()
}

pub(crate) fn fuzzy_match(path: &str, needle: &str) -> Option<(i32, Vec<usize>)> {
    fuzzy_match_impl(path, needle, true)
}

pub(crate) fn fuzzy_match_score(path: &str, needle: &str) -> Option<i32> {
    fuzzy_match_impl(path, needle, false).map(|(score, _)| score)
}

fn fuzzy_match_impl(path: &str, needle: &str, collect_indices: bool) -> Option<(i32, Vec<usize>)> {
    if needle.is_empty() {
        return Some((32 - path.chars().count() as i32, Vec::new()));
    }

    let basename_byte = path.rfind('/');
    let mut needle_chars = needle.chars();
    let mut want = needle_chars.next();
    let mut prev_char: Option<char> = None;
    let mut prev_match_idx: Option<usize> = None;
    let mut score = 0i32;
    let mut all_in_basename = true;
    let mut total_chars = 0usize;
    let mut indices = if collect_indices {
        Vec::with_capacity(needle.chars().count())
    } else {
        Vec::new()
    };

    for (char_idx, (byte_pos, got)) in path.char_indices().enumerate() {
        if let Some(w) = want {
            if got.eq_ignore_ascii_case(&w) {
                if collect_indices {
                    indices.push(char_idx);
                }
                if prev_match_idx == Some(char_idx.saturating_sub(1)) {
                    score += 16;
                } else {
                    score += 1;
                }
                let at_boundary = char_idx == 0
                    || prev_char.is_some_and(|ch| matches!(ch, '/' | '_' | '-' | '.'));
                if at_boundary {
                    score += 8;
                }
                let in_basename = basename_byte.is_none_or(|b| byte_pos > b);
                if in_basename {
                    score += 4;
                } else {
                    all_in_basename = false;
                }
                prev_match_idx = Some(char_idx);
                want = needle_chars.next();
                if want.is_none() {
                    total_chars = char_idx + 1 + path[byte_pos + got.len_utf8()..].chars().count();
                    break;
                }
            }
        }
        prev_char = Some(got);
        total_chars = char_idx + 1;
    }

    if want.is_some() {
        return None;
    }
    if all_in_basename {
        score += 32;
    }
    score -= total_chars as i32;
    Some((score, indices))
}

#[allow(dead_code)] // Consumed by Task 2/3 prefix-scoped search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MentionScope {
    pub dir_prefix: String,
    pub dir_path: PathBuf,
    pub local_needle: String,
    pub normalized_needle: String,
    pub escaped_workspace: bool,
}

fn decode_mention_scope_input(raw_needle: &str) -> Cow<'_, str> {
    let trimmed = mention_filter_needle(raw_needle);
    if let Some(contents) = trimmed.strip_prefix('"') {
        if let Some((path, _)) = parse_quoted_path(contents) {
            return path;
        }
    }
    Cow::Borrowed(trimmed)
}

fn has_workspace_escape(decoded: &str) -> bool {
    if decoded.starts_with('/') || decoded.starts_with("\\\\") {
        return true;
    }
    let bytes = decoded.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'/' | b'\\'))
    {
        return true;
    }
    if decoded.split('/').any(|seg| seg == "..") {
        return true;
    }
    #[cfg(windows)]
    if Path::new(decoded).components().any(|c| {
        matches!(
            c,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    }) {
        return true;
    }
    false
}

pub(super) fn resolve_prefix_dir(
    workspace_root: &Path,
    raw_prefix: &str,
) -> Option<(String, PathBuf)> {
    if has_workspace_escape(raw_prefix) {
        return None;
    }
    let dir_prefix = raw_prefix
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/");
    let dir_path = if dir_prefix.is_empty() {
        workspace_root.to_path_buf()
    } else {
        dir_prefix
            .split('/')
            .fold(workspace_root.to_path_buf(), |acc, seg| acc.join(seg))
    };
    Some((dir_prefix, dir_path))
}

/// Parses a raw `@` mention query into a workspace-bounded directory scope.
#[allow(dead_code)] // Consumed by Task 2/3 prefix-scoped search.
pub(crate) fn parse_mention_scope(workspace_root: &Path, raw_needle: &str) -> MentionScope {
    let decoded = decode_mention_scope_input(raw_needle);
    if has_workspace_escape(&decoded) {
        return MentionScope {
            dir_prefix: String::new(),
            dir_path: PathBuf::new(),
            local_needle: String::new(),
            normalized_needle: String::new(),
            escaped_workspace: true,
        };
    }

    let (dir_prefix, dir_path, local_needle) = if let Some((raw_dir, raw_local)) =
        decoded.rsplit_once('/')
    {
        let Some((normalized_dir, dir_path)) = resolve_prefix_dir(workspace_root, raw_dir) else {
            return MentionScope {
                dir_prefix: String::new(),
                dir_path: PathBuf::new(),
                local_needle: String::new(),
                normalized_needle: String::new(),
                escaped_workspace: true,
            };
        };
        (normalized_dir, dir_path, raw_local.to_string())
    } else {
        (
            String::new(),
            workspace_root.to_path_buf(),
            decoded.into_owned(),
        )
    };

    let normalized_needle = if dir_prefix.is_empty() {
        local_needle.clone()
    } else {
        format!("{dir_prefix}/{local_needle}")
    };

    MentionScope {
        dir_prefix,
        dir_path,
        local_needle,
        normalized_needle,
        escaped_workspace: false,
    }
}

pub fn mention_filter_needle(text: &str) -> &str {
    let rest = text.strip_prefix('@').unwrap_or(text);
    strip_trailing_range(rest)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MentionChipPart {
    At,
    Path,
    RangeSep,
    Range,
}

pub(crate) fn mention_chip_parts(token: &str) -> Vec<(&str, MentionChipPart)> {
    let Some(rest) = token.strip_prefix('@') else {
        return Vec::new();
    };
    let mut parts = vec![("@", MentionChipPart::At)];
    if rest.is_empty() {
        return parts;
    }
    let path = mention_filter_needle(token);
    if let Some(suffix) = rest
        .strip_prefix(path)
        .and_then(|s| s.strip_prefix(':'))
        .filter(|s| !s.is_empty())
    {
        parts.push((path, MentionChipPart::Path));
        parts.push((":", MentionChipPart::RangeSep));
        parts.push((suffix, MentionChipPart::Range));
    } else {
        parts.push((rest, MentionChipPart::Path));
    }
    parts
}

fn strip_trailing_range(rest: &str) -> &str {
    let range = if let Some(contents) = rest.strip_prefix('"') {
        parse_quoted_path(contents).and_then(|(_, tail)| {
            let tail = tail?;
            Some((&rest[..rest.len() - tail.len()], tail.strip_prefix(':')?))
        })
    } else {
        rest.rsplit_once(':')
    };
    match range {
        Some((path, suffix))
            if !path.is_empty()
                && matches!(
                    parse_line_suffix(suffix),
                    Some(MentionLines::Inclusive { .. })
                ) =>
        {
            path
        }
        _ => rest,
    }
}

#[cfg(test)]
fn list_git_mention_files(cwd: &Path) -> Option<(Vec<String>, bool)> {
    let output = run_git_timeout(
        cwd,
        &[
            "-c",
            "core.quotePath=false",
            "ls-files",
            "-co",
            "-z",
            "--exclude-standard",
            "--",
            ".",
        ],
    )?;
    let root = cwd.canonicalize().ok()?;
    let mut files = Vec::new();
    let mut truncated = false;
    for bytes in output.stdout.split(|&byte| byte == 0) {
        let Ok(name) = std::str::from_utf8(bytes) else {
            continue;
        };
        let Some(posix) = relative_posix(Path::new(""), Path::new(name)) else {
            continue;
        };
        if !cwd
            .join(name)
            .canonicalize()
            .is_ok_and(|path| path.starts_with(&root) && path.is_file())
        {
            continue;
        }
        if files.len() >= MAX_MENTION_FILES {
            truncated = true;
            break;
        }
        files.push(posix);
    }
    Some((files, truncated))
}

#[cfg(test)]
fn run_git_timeout(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    let cwd = cwd.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let output = Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(&args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let _ = tx.send(output);
    });
    match rx.recv_timeout(GIT_TIMEOUT) {
        Ok(Ok(out)) if out.status.success() => Some(out),
        _ => None,
    }
}

#[cfg(test)]
fn walk_mention_files(cwd: &Path) -> (Vec<String>, bool) {
    let mut files = Vec::new();
    let mut truncated = false;
    let mut stack = vec![cwd.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name
                .to_str()
                .filter(|name| !name.chars().any(char::is_control))
            else {
                continue;
            };
            let is_dot = name.starts_with('.');
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if is_dot || SKIP_DIR_NAMES.contains(&name) {
                    continue;
                }
                if files.len() >= MAX_MENTION_FILES {
                    truncated = true;
                    break;
                }
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() || is_dot {
                continue;
            }
            if files.len() >= MAX_MENTION_FILES {
                truncated = true;
                break;
            }
            if let Some(rel) = relative_posix(cwd, &entry.path()) {
                files.push(rel);
            }
        }
        if truncated {
            break;
        }
    }
    (files, truncated)
}

pub(super) fn relative_posix(cwd: &Path, path: &Path) -> Option<String> {
    let mut posix = String::new();
    for component in path.strip_prefix(cwd).ok()?.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let name = name.to_str()?;
        if name.chars().any(char::is_control) {
            return None;
        }
        if !posix.is_empty() {
            posix.push('/');
        }
        posix.push_str(name);
    }
    (!posix.is_empty()).then_some(posix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_init(dir: &Path) {
        git(dir, &["init"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "user.name", "t"]);
        let excludes = dir.join(".git/info/empty-excludes");
        fs::write(&excludes, "").unwrap();
        git(
            dir,
            &[
                "config",
                "core.excludesFile",
                excludes.to_str().expect("utf-8 path"),
            ],
        );
    }

    #[test]
    fn git_repo_lists_untracked_and_omits_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_init(p);
        fs::create_dir(p.join("src")).unwrap();
        fs::write(p.join("src/hello.rs"), "fn main() {}\n").unwrap();
        fs::write(p.join(".gitignore"), "ignored_secret.bin\n").unwrap();
        git(p, &["add", "src/hello.rs", ".gitignore"]);
        fs::write(p.join("untracked_note.rs"), "note\n").unwrap();
        fs::write(p.join("ignored_secret.bin"), "nope\n").unwrap();

        let (files, truncated) = list_mention_files(p);
        assert!(!truncated);
        assert!(
            files.contains(&"src/hello.rs".to_string()),
            "tracked file missing: {files:?}"
        );
        assert!(
            files.contains(&"untracked_note.rs".to_string()),
            "untracked file missing: {files:?}"
        );
        assert!(
            files.contains(&".gitignore".to_string()),
            "tracked dotfile missing: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f == "ignored_secret.bin"),
            "ignored file present: {files:?}"
        );
    }

    #[test]
    fn git_repo_lists_non_ascii_and_space_paths_unquoted() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_init(p);
        fs::write(p.join("中文.rs"), "fn x() {}\n").unwrap();
        fs::write(p.join("my file.rs"), "fn y() {}\n").unwrap();
        git(p, &["add", "--", "中文.rs", "my file.rs"]);

        let (files, truncated) = list_mention_files(p);
        assert!(!truncated);
        assert!(
            files.contains(&"中文.rs".to_string()),
            "non-ASCII path missing or C-quoted: {files:?}"
        );
        assert!(
            files.contains(&"my file.rs".to_string()),
            "space path missing or quoted: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f.contains('\\') || f.contains('"')),
            "git quotePath leaked into mention list: {files:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_and_walk_preserve_distinct_unix_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("a")).unwrap();
        for path in [
            r"a\b.rs",
            "a/b.rs",
            "设计 notes.rs",
            "a\"quote.rs",
            "notes:3",
        ] {
            fs::write(root.join(path), "file").unwrap();
        }
        for path in ["new\nline.rs", "tab\tname.rs"] {
            fs::write(root.join(path), "file").unwrap();
        }
        let invalid = root.join(OsStr::from_bytes(b"invalid\xff.rs"));
        #[cfg(not(target_os = "macos"))]
        fs::write(&invalid, "file").unwrap();
        symlink(outside.path(), root.join("escape.rs")).unwrap();
        git_init(root);
        git(root, &["add", "--", "a/b.rs", "escape.rs"]);

        for (candidates, truncated) in [
            list_git_mention_files(root).unwrap(),
            walk_mention_files(root),
        ] {
            assert!(!truncated);
            assert!(candidates.iter().any(|path| path == r"a\b.rs"));
            assert!(candidates.iter().any(|path| path == "a/b.rs"));
            assert!(!candidates
                .iter()
                .any(|path| path.contains('\u{fffd}') || path.contains('\n')));
            assert!(!candidates
                .iter()
                .any(|path| path.contains('\t') || path == "escape.rs"));
            for exact in ["设计 notes.rs", "a\"quote.rs", "notes:3"] {
                assert!(
                    candidates.iter().any(|path| path == exact),
                    "{exact}: {candidates:?}"
                );
            }
        }
        assert_eq!(relative_posix(root, &invalid), None);
    }

    #[cfg(windows)]
    #[test]
    fn relative_candidates_join_native_components_with_slashes() {
        let root = Path::new(r"C:\workspace");
        let nested = root.join("docs").join("design notes.md");
        assert_eq!(
            relative_posix(root, &nested).as_deref(),
            Some("docs/design notes.md")
        );
        assert_eq!(
            relative_posix(root, &root.join("..").join("outside.md")),
            None
        );
    }

    #[test]
    fn non_git_tree_skips_node_modules() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir(p.join("src")).unwrap();
        fs::write(p.join("src/lib.rs"), "x\n").unwrap();
        fs::write(p.join("readme.txt"), "hi\n").unwrap();
        fs::create_dir(p.join("node_modules")).unwrap();
        fs::write(p.join("node_modules/x"), "pkg\n").unwrap();
        fs::create_dir(p.join("target")).unwrap();
        fs::write(p.join("target/out"), "o\n").unwrap();
        fs::create_dir(p.join("dist")).unwrap();
        fs::write(p.join("dist/a"), "a\n").unwrap();
        fs::create_dir(p.join("build")).unwrap();
        fs::write(p.join("build/a"), "a\n").unwrap();
        fs::create_dir(p.join("__pycache__")).unwrap();
        fs::write(p.join("__pycache__/a"), "a\n").unwrap();
        fs::create_dir(p.join(".venv")).unwrap();
        fs::write(p.join(".venv/a"), "a\n").unwrap();
        fs::write(p.join(".hidden"), "dot\n").unwrap();

        let (files, truncated) = list_mention_files(p);
        assert!(!truncated);
        assert!(
            files.contains(&"src/lib.rs".to_string()),
            "workspace file missing: {files:?}"
        );
        assert!(
            files.contains(&"readme.txt".to_string()),
            "workspace file missing: {files:?}"
        );
        assert!(
            !files
                .iter()
                .any(|f| f == "node_modules/x" || f.contains("node_modules")),
            "node_modules/x present: {files:?}"
        );
        assert!(!files.iter().any(|f| f.contains("target")));
        assert!(!files.iter().any(|f| f.contains("dist")));
        assert!(!files.iter().any(|f| f.contains("build")));
        assert!(!files.iter().any(|f| f.contains("__pycache__")));
        assert!(!files.iter().any(|f| f.contains(".venv")));
        assert!(!files.iter().any(|f| f == ".hidden" || f.starts_with('.')));
    }

    #[test]
    fn git_subdir_cwd_keeps_only_files_under_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_init(p);
        fs::create_dir(p.join("nested")).unwrap();
        fs::write(p.join("outer.rs"), "o\n").unwrap();
        fs::write(p.join("nested/inner.rs"), "i\n").unwrap();
        git(p, &["add", "outer.rs", "nested/inner.rs"]);

        let (files, truncated) = list_mention_files(&p.join("nested"));
        assert!(!truncated);
        assert!(
            files.contains(&"inner.rs".to_string()),
            "cwd-relative file missing: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f.contains("outer")),
            "file outside cwd present: {files:?}"
        );
    }

    #[test]
    fn list_mention_files_caps_at_5000() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        for i in 0..5001 {
            fs::write(p.join(format!("f{i:04}")), b"x").unwrap();
        }
        let (files, truncated) = list_mention_files(p);
        assert!(truncated);
        assert_eq!(files.len(), 5000);
    }

    #[test]
    fn filter_mention_files_matches_case_insensitive_substring() {
        let files = vec![
            "src/Main.rs".to_string(),
            "lib.rs".to_string(),
            "README.md".to_string(),
        ];
        assert_eq!(filter_mention_files(&files, "main"), vec!["src/Main.rs"]);
        assert_eq!(
            filter_mention_files(&files, "@"),
            vec!["src/Main.rs", "lib.rs", "README.md"]
        );
    }

    #[test]
    fn filter_mention_files_matches_fuzzy_subsequence() {
        let files = vec![
            "src/Main.rs".to_string(),
            "lib.rs".to_string(),
            "README.md".to_string(),
        ];
        assert_eq!(filter_mention_files(&files, "mn"), vec!["src/Main.rs"]);
        assert_eq!(filter_mention_files(&files, "@mn"), vec!["src/Main.rs"]);
    }

    #[test]
    fn rank_mention_files_records_match_char_indices() {
        let files = vec!["src/Main.rs".to_string()];
        let hits = rank_mention_files(&files, "mn");
        assert_eq!(hits[0].path, "src/Main.rs");
        assert_eq!(hits[0].indices, vec![4, 7]);
    }

    #[test]
    fn filter_mention_files_ranks_consecutive_basename_first() {
        let files = vec![
            "a/x/b/y.rs".to_string(),
            "src/main.rs".to_string(),
            "ab.rs".to_string(),
            "main.rs".to_string(),
        ];
        assert_eq!(
            filter_mention_files(&files, "ab"),
            vec!["ab.rs", "a/x/b/y.rs"]
        );
        assert_eq!(
            filter_mention_files(&files, "main"),
            vec!["main.rs", "src/main.rs"]
        );
    }

    #[test]
    fn mention_filter_needle_strips_at_and_trailing_range() {
        assert_eq!(mention_filter_needle("@src/a.rs:2-3"), "src/a.rs");
        assert_eq!(mention_filter_needle("src/a.rs:10"), "src/a.rs");
        assert_eq!(mention_filter_needle("@src/a.rs:foo"), "src/a.rs:foo");
        assert_eq!(mention_filter_needle("@src/a.rs:0-1"), "src/a.rs:0-1");
        assert_eq!(mention_filter_needle("@"), "");
        let files = vec!["src/a.rs".to_string(), "lib.rs".to_string()];
        assert_eq!(
            filter_mention_files(&files, "@src/a.rs:2-3"),
            vec!["src/a.rs"]
        );
    }

    #[test]
    fn quoted_mention_search_uses_the_decoded_path() {
        let files = vec![
            "design notes.md".to_string(),
            r#"docs/"plan" \ notes.md"#.to_string(),
        ];
        for query in [
            r#"@"design notes.md""#,
            r#"@"design notes.md":L3-L8"#,
            r#"@"design notes"#,
        ] {
            assert_eq!(filter_mention_files(&files, query), ["design notes.md"]);
        }
        let query = protocol::file_mention::encode_quoted_mention(&files[1], ":3-8");
        assert_eq!(filter_mention_files(&files, &query), [files[1].as_str()]);
    }

    #[test]
    fn mention_chip_parts_splits_at_path_and_range() {
        use MentionChipPart::{At, Path, Range, RangeSep};
        assert_eq!(
            mention_chip_parts("@src/main.rs"),
            vec![("@", At), ("src/main.rs", Path)]
        );
        assert_eq!(
            mention_chip_parts("@src/main.rs:10-50"),
            vec![
                ("@", At),
                ("src/main.rs", Path),
                (":", RangeSep),
                ("10-50", Range)
            ]
        );
        assert_eq!(
            mention_chip_parts("@src/main.rs:10"),
            vec![
                ("@", At),
                ("src/main.rs", Path),
                (":", RangeSep),
                ("10", Range)
            ]
        );
        for token in [
            "@src/main.rs:foo",
            "@src/main.rs:0-1",
            "@src/main.rs:",
            "@src/main.rs:10-",
            "@src/main.rs:10-3",
        ] {
            let rest = token.strip_prefix('@').unwrap();
            assert_eq!(
                mention_chip_parts(token),
                vec![("@", At), (rest, Path)],
                "{token}"
            );
        }
        assert_eq!(
            mention_chip_parts("@foo:bar:2"),
            vec![("@", At), ("foo:bar", Path), (":", RangeSep), ("2", Range)]
        );
        assert_eq!(mention_chip_parts("@"), vec![("@", At)]);
        assert!(mention_chip_parts("src/main.rs").is_empty());
        assert_eq!(mention_filter_needle("@src/a.rs:10-50"), "src/a.rs");
        assert_eq!(mention_chip_parts("@@foo"), vec![("@", At), ("@foo", Path)]);
    }

    #[test]
    fn parse_mention_scope_extracts_prefix_and_rejects_escape() {
        let root = Path::new("/tmp/workspace");

        let s = parse_mention_scope(root, "@foo");
        assert_eq!(s.dir_prefix, "");
        assert_eq!(s.dir_path, root);
        assert_eq!(s.local_needle, "foo");
        assert_eq!(s.normalized_needle, "foo");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, "@src/ui/card");
        assert_eq!(s.dir_prefix, "src/ui");
        assert_eq!(s.dir_path, root.join("src").join("ui"));
        assert_eq!(s.local_needle, "card");
        assert_eq!(s.normalized_needle, "src/ui/card");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, "@./src/");
        assert_eq!(s.dir_prefix, "src");
        assert_eq!(s.dir_path, root.join("src"));
        assert_eq!(s.local_needle, "");
        assert_eq!(s.normalized_needle, "src/");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, "@./foo");
        assert_eq!(s.dir_prefix, "");
        assert_eq!(s.dir_path, root);
        assert_eq!(s.local_needle, "foo");
        assert_eq!(s.normalized_needle, "foo");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, r#"@"docs/sub dir/note""#);
        assert_eq!(s.dir_prefix, "docs/sub dir");
        assert_eq!(s.dir_path, root.join("docs").join("sub dir"));
        assert_eq!(s.local_needle, "note");
        assert_eq!(s.normalized_needle, "docs/sub dir/note");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, r#"@"docs/sub dir/note":L3-L8"#);
        assert_eq!(s.dir_prefix, "docs/sub dir");
        assert_eq!(s.local_needle, "note");
        assert_eq!(s.normalized_needle, "docs/sub dir/note");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, r#"@"docs/\"plan\"/note":3-8"#);
        assert_eq!(s.dir_prefix, r#"docs/"plan""#);
        assert_eq!(s.local_needle, "note");
        assert_eq!(s.normalized_needle, r#"docs/"plan"/note"#);
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, "@.");
        assert_eq!(s.dir_prefix, "");
        assert_eq!(s.local_needle, ".");
        assert_eq!(s.normalized_needle, ".");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, "@./");
        assert_eq!(s.dir_prefix, "");
        assert_eq!(s.local_needle, "");
        assert_eq!(s.normalized_needle, "");
        assert!(!s.escaped_workspace);

        let s = parse_mention_scope(root, r"@a\b.rs");
        assert_eq!(s.dir_prefix, "");
        assert_eq!(s.local_needle, r"a\b.rs");
        assert_eq!(s.normalized_needle, r"a\b.rs");
        assert!(!s.escaped_workspace);

        for escaped in [
            "@../outside/a",
            "@./../outside/a",
            "@src/../../outside",
            "@src/..",
            "@/etc/passwd",
            "@C:/Windows/System32",
            r"@C:\Windows\System32",
            r"@\\server\share\file",
        ] {
            let s = parse_mention_scope(root, escaped);
            assert!(s.escaped_workspace, "expected escape for {escaped}: {s:?}");
        }
    }

    #[test]
    fn fuzzy_match_matches_reference_scoring_and_indices() {
        fn reference_fuzzy_match(path: &str, needle: &str) -> Option<(i32, Vec<usize>)> {
            let hay: Vec<char> = path.chars().collect();
            let mut indices = Vec::with_capacity(needle.chars().count());
            let mut pos = 0;
            for want in needle.chars() {
                let found = hay[pos..]
                    .iter()
                    .position(|got| got.eq_ignore_ascii_case(&want))?;
                let idx = pos + found;
                indices.push(idx);
                pos = idx + 1;
            }
            let basename_start = path
                .rfind('/')
                .map(|byte| path[..byte + 1].chars().count())
                .unwrap_or(0);
            let mut score = 0i32;
            let mut prev = None;
            for &idx in &indices {
                if prev == Some(idx.saturating_sub(1)) {
                    score += 16;
                } else {
                    score += 1;
                }
                let at_boundary = idx == 0
                    || hay
                        .get(idx - 1)
                        .is_some_and(|ch| matches!(ch, '/' | '_' | '-' | '.'));
                if at_boundary {
                    score += 8;
                }
                if idx >= basename_start {
                    score += 4;
                }
                prev = Some(idx);
            }
            if indices.iter().all(|&idx| idx >= basename_start) {
                score += 32;
            }
            score -= hay.len() as i32;
            Some((score, indices))
        }

        let cases = [
            ("src/Main.rs", "mn"),
            ("src/Main.rs", "main"),
            ("src/Main.rs", ""),
            ("a/中文/设计 notes.rs", "设n"),
            ("a/中文/设计 notes.rs", "a设s"),
            ("main.rs", "main"),
            ("ab.rs", "ab"),
            ("a/x/b/y.rs", "ab"),
            ("missing.rs", "xyz"),
        ];
        for (path, needle) in cases {
            let expected = reference_fuzzy_match(path, needle);
            assert_eq!(fuzzy_match(path, needle), expected, "{path:?} / {needle:?}");
            assert_eq!(
                fuzzy_match_score(path, needle),
                expected.map(|(s, _)| s),
                "score mismatch for {path:?} / {needle:?}"
            );
        }
    }
}
