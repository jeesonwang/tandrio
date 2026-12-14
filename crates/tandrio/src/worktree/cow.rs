use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use ignore::gitignore::GitignoreBuilder;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorktreeSetupReport {
    pub(crate) cloned_dirs: Vec<String>,
    pub(crate) included_files: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

pub(crate) const CLONEABLE_DEP_DIR_NAMES: &[&str] = &[
    "target",
    "node_modules",
    ".venv",
    "venv",
    ".turbo",
    ".next",
    ".nuxt",
    "dist",
    "build",
    ".gradle",
    ".pnpm-store",
    "vendor",
    ".cache",
    ".parcel-cache",
    ".svelte-kit",
    ".output",
    "__pycache__",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CowCloneError {
    Unsupported(String),
    Failed(String),
}

fn git_stdout_z(dir: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| format!("failed to run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("git exited with {}", output.status)
        } else {
            stderr
        };
        return Err(detail);
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

fn is_safe_relative_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                if seg == ".git" {
                    return None;
                }
                normalized.push(seg);
            }
            _ => return None,
        }
    }
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}

fn path_has_symlink_component(root: &Path, rel: &Path) -> Result<bool, String> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Ok(true);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(format!("lstat {}: {err}", cur.display())),
        }
    }
    Ok(false)
}

fn destination_escapes_root(dest: &Path, canonical_root: &Path) -> Result<bool, String> {
    let mut parent = dest.parent();
    while let Some(cur) = parent {
        match fs::canonicalize(cur) {
            Ok(canon_parent) => {
                if !canon_parent.starts_with(canonical_root) {
                    return Ok(true);
                }
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(cur) {
                    // Existing dangling or cyclic symlink cannot be canonicalized.
                    Ok(_) => return Ok(true),
                    Err(lerr) if lerr.kind() == io::ErrorKind::NotFound => {}
                    Err(lerr) => return Err(format!("lstat {}: {lerr}", cur.display())),
                }
                parent = cur.parent();
            }
            Err(err) => return Err(format!("canonicalize {}: {err}", cur.display())),
        }
    }
    match fs::symlink_metadata(dest) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("lstat {}: {err}", dest.display())),
    }
}

fn is_cloneable_dep_dir_name(name: &str) -> bool {
    CLONEABLE_DEP_DIR_NAMES.contains(&name)
}

/// Return the subset of `paths` that `git check-ignore` reports as ignored when
/// evaluated inside `dir`. Directory paths should carry a trailing `/` so
/// directory-only rules match paths that do not exist yet.
fn git_check_ignored(dir: &Path, paths: &[String]) -> Result<BTreeSet<String>, String> {
    use std::io::Write;
    use std::process::Stdio;

    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["check-ignore", "-z", "--stdin"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to run git: {err}"))?;
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "git check-ignore stdin unavailable".to_string())?;
    // Write on a separate thread so a large stdout cannot deadlock the pipe.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .map_err(|err| format!("git check-ignore failed: {err}"))?;
    let write_result = writer
        .join()
        .map_err(|_| "git check-ignore writer panicked".to_string())?;
    // Exit 1 means "nothing ignored"; anything else non-zero is a real failure.
    match output.status.code() {
        Some(0) | Some(1) => {}
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("git check-ignore exited with {}", output.status)
            } else {
                stderr
            });
        }
    }
    write_result.map_err(|err| format!("git check-ignore input: {err}"))?;
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

fn select_cloneable_dep_dirs(source_root: &Path, entries: &[String]) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for entry in entries {
        if !entry.ends_with('/') {
            continue;
        }
        let Some(rel) = is_safe_relative_path(entry) else {
            continue;
        };
        let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_cloneable_dep_dir_name(name) {
            continue;
        }
        if path_has_symlink_component(source_root, &rel).unwrap_or(true) {
            continue;
        }
        let src = source_root.join(&rel);
        if !src.is_dir() || src.join(".git").exists() {
            continue;
        }
        candidates.push(rel);
    }
    candidates.sort_by_key(|p| (p.components().count(), p.as_os_str().to_os_string()));
    let mut selected: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        if selected.iter().any(|parent| candidate.starts_with(parent)) {
            continue;
        }
        selected.push(candidate);
    }
    selected
}

pub(super) fn make_tree_writable_and_remove(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fn chmod_dirs_writable(dir: &Path) {
            let Ok(meta) = fs::symlink_metadata(dir) else {
                return;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return;
            }
            let mode = meta.permissions().mode();
            if mode & 0o700 != 0o700 {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700));
            }
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    chmod_dirs_writable(&entry.path());
                }
            }
        }

        chmod_dirs_writable(path);
    }
    fs::remove_dir_all(path)
}

#[cfg(target_os = "macos")]
fn cow_clone_dir_impl(src: &Path, dst: &Path) -> Result<(), CowCloneError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    const CLONE_NOFOLLOW: u32 = 0x0001;

    let src_meta = fs::symlink_metadata(src)
        .map_err(|err| CowCloneError::Failed(format!("stat {}: {err}", src.display())))?;
    let dst_parent = dst
        .parent()
        .ok_or_else(|| CowCloneError::Failed("destination has no parent".into()))?;
    let dst_parent_meta = fs::metadata(dst_parent)
        .map_err(|err| CowCloneError::Failed(format!("stat {}: {err}", dst_parent.display())))?;
    if src_meta.dev() != dst_parent_meta.dev() {
        return Err(CowCloneError::Unsupported(
            "source and worktree are on different devices".into(),
        ));
    }

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| CowCloneError::Failed("source path contains interior NUL byte".into()))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| CowCloneError::Failed("destination path contains interior NUL byte".into()))?;

    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings that stay alive for
    // the synchronous `clonefile` syscall, which retains neither pointer.
    let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    let _ = make_tree_writable_and_remove(dst);
    let unsupported = err
        .raw_os_error()
        .is_some_and(|code| matches!(code, libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV));
    if unsupported {
        Err(CowCloneError::Unsupported(err.to_string()))
    } else {
        Err(CowCloneError::Failed(err.to_string()))
    }
}

#[cfg(target_os = "linux")]
fn cow_clone_dir_impl(src: &Path, dst: &Path) -> Result<(), CowCloneError> {
    use std::fs::{File, FileTimes};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const FICLONE: libc::Ioctl = 0x4004_9409;

    let src_meta = fs::symlink_metadata(src)
        .map_err(|err| CowCloneError::Failed(format!("stat {}: {err}", src.display())))?;
    let dst_parent = dst
        .parent()
        .ok_or_else(|| CowCloneError::Failed("destination has no parent".into()))?;
    let dst_parent_meta = fs::metadata(dst_parent)
        .map_err(|err| CowCloneError::Failed(format!("stat {}: {err}", dst_parent.display())))?;
    if src_meta.dev() != dst_parent_meta.dev() {
        return Err(CowCloneError::Unsupported(
            "source and worktree are on different devices".into(),
        ));
    }

    fn is_ficlone_unsupported(err: &io::Error) -> bool {
        err.raw_os_error().is_some_and(|code| {
            matches!(
                code,
                libc::EXDEV | libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::ENOSYS
            )
        })
    }

    fn copy_tree_ficlone(
        src: &Path,
        dst: &Path,
        dir_modes: &mut Vec<(PathBuf, u32)>,
    ) -> Result<(), CowCloneError> {
        let src_meta = fs::symlink_metadata(src)
            .map_err(|err| CowCloneError::Failed(format!("lstat {}: {err}", src.display())))?;
        fs::create_dir(dst)
            .map_err(|err| CowCloneError::Failed(format!("mkdir {}: {err}", dst.display())))?;
        dir_modes.push((dst.to_path_buf(), src_meta.permissions().mode()));
        let entries = fs::read_dir(src)
            .map_err(|err| CowCloneError::Failed(format!("readdir {}: {err}", src.display())))?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                CowCloneError::Failed(format!("readdir {}: {err}", src.display()))
            })?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            let file_type = entry.file_type().map_err(|err| {
                CowCloneError::Failed(format!("file_type {}: {err}", child_src.display()))
            })?;
            if file_type.is_dir() {
                copy_tree_ficlone(&child_src, &child_dst, dir_modes)?;
            } else if file_type.is_symlink() {
                let target = fs::read_link(&child_src).map_err(|err| {
                    CowCloneError::Failed(format!("read_link {}: {err}", child_src.display()))
                })?;
                std::os::unix::fs::symlink(&target, &child_dst).map_err(|err| {
                    CowCloneError::Failed(format!("symlink {}: {err}", child_dst.display()))
                })?;
            } else if file_type.is_file() {
                let src_file = File::open(&child_src).map_err(|err| {
                    CowCloneError::Failed(format!("open {}: {err}", child_src.display()))
                })?;
                let dst_file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&child_dst)
                    .map_err(|err| {
                        CowCloneError::Failed(format!("create {}: {err}", child_dst.display()))
                    })?;
                // SAFETY: `src_file` and `dst_file` are live open file descriptors for the
                // duration of the synchronous `FICLONE` ioctl, and the kernel retains neither.
                let rc =
                    unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    return if is_ficlone_unsupported(&err) {
                        Err(CowCloneError::Unsupported(err.to_string()))
                    } else {
                        Err(CowCloneError::Failed(format!(
                            "FICLONE {} -> {}: {err}",
                            child_src.display(),
                            child_dst.display()
                        )))
                    };
                }
                let meta = src_file.metadata().map_err(|err| {
                    CowCloneError::Failed(format!("metadata {}: {err}", child_src.display()))
                })?;
                dst_file
                    .set_permissions(meta.permissions())
                    .map_err(|err| {
                        CowCloneError::Failed(format!(
                            "set permissions {}: {err}",
                            child_dst.display()
                        ))
                    })?;
                let mut times = FileTimes::new();
                if let Ok(accessed) = meta.accessed() {
                    times = times.set_accessed(accessed);
                }
                if let Ok(modified) = meta.modified() {
                    times = times.set_modified(modified);
                }
                let _ = dst_file.set_times(times);
            }
        }
        Ok(())
    }

    let mut dir_modes = Vec::new();
    let result = copy_tree_ficlone(src, dst, &mut dir_modes);
    if result.is_ok() {
        // Apply directory permissions bottom-up after copying so read-only subdirs do not
        // prevent child creation or rollback cleanup if a sibling fails.
        for (dir, mode) in dir_modes.into_iter().rev() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode));
        }
    } else {
        let _ = make_tree_writable_and_remove(dst);
    }
    result
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn cow_clone_dir_impl(_src: &Path, _dst: &Path) -> Result<(), CowCloneError> {
    Err(CowCloneError::Unsupported(
        "copy-on-write cloning is only supported on macOS APFS and Linux FICLONE filesystems"
            .into(),
    ))
}

fn pattern_may_match_inside_any_dir(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || trimmed.starts_with('!') {
        return false;
    }
    let without_trailing = trimmed.trim_end_matches('/');
    let (anchored, body) = match without_trailing.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, without_trailing),
    };
    let Some((first_seg, _)) = body.split_once('/') else {
        return !anchored;
    };
    body.starts_with("**/") || first_seg.contains(['*', '?', '['])
}

fn dir_is_dep_dir(dir: &str) -> bool {
    let dir_trimmed = dir.trim_end_matches('/');
    dir_trimmed
        .rsplit('/')
        .next()
        .is_some_and(is_cloneable_dep_dir_name)
}

fn pattern_explicitly_targets_dir(dir: &str, patterns: &[&str]) -> bool {
    let dir_trimmed = dir.trim_end_matches('/');
    let Some(last_seg) = dir_trimmed.rsplit('/').next() else {
        return false;
    };
    patterns.iter().any(|p| {
        if p.starts_with('!') {
            return false;
        }
        let normalized = p.strip_prefix('/').unwrap_or(p).trim_end_matches('/');
        if normalized == dir_trimmed || normalized.starts_with(dir) {
            return true;
        }
        normalized.contains('/') && normalized.split('/').any(|seg| seg == last_seg)
    })
}

fn dir_might_match_patterns(
    dir: &str,
    patterns: &[&str],
    matcher: &ignore::gitignore::Gitignore,
    source_root: &Path,
) -> bool {
    let dir_trimmed = dir.trim_end_matches('/');
    if matcher
        .matched_path_or_any_parents(source_root.join(dir_trimmed), true)
        .is_ignore()
    {
        return true;
    }
    patterns.iter().any(|p| {
        if p.starts_with('!') {
            return false;
        }
        let normalized = p.strip_prefix('/').unwrap_or(p);
        if normalized.starts_with(dir) || normalized == dir_trimmed {
            return true;
        }
        if let Some(glob_idx) = normalized.find(['*', '?', '[']) {
            let prefix = &normalized[..glob_idx];
            return !prefix.is_empty() && (dir.starts_with(prefix) || prefix.starts_with(dir));
        }
        false
    })
}

fn copy_worktree_include_files(
    source_root: &Path,
    canonical_source_root: &Path,
    worktree_root: &Path,
    canonical_worktree_root: &Path,
    first_pass_entries: &[String],
    report: &mut WorktreeSetupReport,
) {
    let include_path = source_root.join(".worktreeinclude");
    match fs::symlink_metadata(&include_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            report
                .warnings
                .push("skipped .worktreeinclude: file is a symlink".into());
            return;
        }
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            report
                .warnings
                .push(format!("cannot read .worktreeinclude: {err}"));
            return;
        }
    }

    let content = match fs::read_to_string(&include_path) {
        Ok(content) => content,
        Err(err) => {
            report
                .warnings
                .push(format!("cannot read .worktreeinclude: {err}"));
            return;
        }
    };
    let patterns: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    if patterns.is_empty() {
        return;
    }

    let mut builder = GitignoreBuilder::new(source_root);
    for line in &patterns {
        if let Err(err) = builder.add_line(None, line) {
            report
                .warnings
                .push(format!("invalid .worktreeinclude pattern {line:?}: {err}"));
        }
    }
    let matcher = match builder.build() {
        Ok(m) => m,
        Err(err) => {
            report.warnings.push(format!(
                "failed to compile .worktreeinclude patterns: {err}"
            ));
            return;
        }
    };

    let mut files = BTreeSet::new();
    let mut collapsed_dirs = Vec::new();
    for entry in first_pass_entries {
        if entry.ends_with('/') {
            collapsed_dirs.push(entry.as_str());
        } else if matcher
            .matched_path_or_any_parents(source_root.join(entry), false)
            .is_ignore()
        {
            files.insert(entry.clone());
        }
    }

    let expand_all = patterns.iter().any(|p| pattern_may_match_inside_any_dir(p));
    let dirs_to_expand: Vec<&str> = collapsed_dirs
        .into_iter()
        .filter(|dir| {
            let dir_trimmed = dir.trim_end_matches('/');
            let is_dep_or_cloned = dir_is_dep_dir(dir)
                || report
                    .cloned_dirs
                    .iter()
                    .any(|cloned| cloned.trim_end_matches('/') == dir_trimmed);
            if is_dep_or_cloned {
                pattern_explicitly_targets_dir(dir, &patterns)
            } else {
                expand_all || dir_might_match_patterns(dir, &patterns, &matcher, source_root)
            }
        })
        .collect();

    if !dirs_to_expand.is_empty() {
        let mut args = vec![
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
            "--",
        ];
        args.extend(dirs_to_expand);
        match git_stdout_z(source_root, &args) {
            Ok(expanded) => {
                for entry in expanded {
                    if !entry.ends_with('/')
                        && matcher
                            .matched_path_or_any_parents(source_root.join(&entry), false)
                            .is_ignore()
                    {
                        files.insert(entry);
                    }
                }
            }
            Err(err) => {
                report.warnings.push(format!(
                    "failed to expand ignored directories for .worktreeinclude: {err}"
                ));
            }
        }
    }

    // Only copy files the new worktree also ignores; otherwise an uncommitted
    // `.gitignore` edit in the source would make the fresh worktree dirty and
    // block automatic cleanup forever.
    let candidates: Vec<String> = files.into_iter().collect();
    let ignored_in_worktree = match git_check_ignored(worktree_root, &candidates) {
        Ok(set) => set,
        Err(err) => {
            if !candidates.is_empty() {
                report.warnings.push(format!(
                    "skipped .worktreeinclude copies: cannot check ignore rules in worktree: {err}"
                ));
            }
            return;
        }
    };

    for rel_str in candidates {
        if !ignored_in_worktree.contains(&rel_str) {
            report.warnings.push(format!(
                "skipped .worktreeinclude {rel_str}: not ignored in the new worktree (uncommitted .gitignore change?)"
            ));
            continue;
        }
        let Some(rel_path) = is_safe_relative_path(&rel_str) else {
            report
                .warnings
                .push(format!("skipped unsafe .worktreeinclude path: {rel_str}"));
            continue;
        };
        match path_has_symlink_component(source_root, &rel_path) {
            Ok(true) => {
                report
                    .warnings
                    .push(format!("skipped symlink in .worktreeinclude: {rel_str}"));
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                report
                    .warnings
                    .push(format!("skipped .worktreeinclude {rel_str}: {err}"));
                continue;
            }
        }
        let src = source_root.join(&rel_path);
        match fs::symlink_metadata(&src) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => continue,
            Err(err) => {
                report
                    .warnings
                    .push(format!("skipped .worktreeinclude {rel_str}: {err}"));
                continue;
            }
        }
        let Ok(canon_src) = fs::canonicalize(&src) else {
            report.warnings.push(format!(
                "skipped .worktreeinclude {rel_str}: cannot canonicalize source"
            ));
            continue;
        };
        if !canon_src.starts_with(canonical_source_root) {
            report.warnings.push(format!(
                "skipped .worktreeinclude {rel_str}: source escapes repository"
            ));
            continue;
        }

        let dst = worktree_root.join(&rel_path);
        match destination_escapes_root(&dst, canonical_worktree_root) {
            Ok(true) => {
                report.warnings.push(format!(
                    "skipped .worktreeinclude {rel_str}: destination escapes worktree via symlink"
                ));
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                report
                    .warnings
                    .push(format!("skipped .worktreeinclude {rel_str}: {err}"));
                continue;
            }
        }

        if dst.exists() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                report.warnings.push(format!(
                    "failed to create directory for .worktreeinclude {rel_str}: {err}"
                ));
                continue;
            }
        }
        if let Err(err) = fs::copy(&src, &dst) {
            report
                .warnings
                .push(format!("failed to copy .worktreeinclude {rel_str}: {err}"));
            continue;
        }
        if let Ok(meta) = fs::metadata(&src) {
            let _ = fs::set_permissions(&dst, meta.permissions());
        }
        report.included_files.push(rel_str);
    }
}

pub(crate) fn populate_worktree_dependencies(
    source_root: &Path,
    worktree_root: &Path,
    clone_deps: bool,
) -> WorktreeSetupReport {
    populate_worktree_dependencies_with(source_root, worktree_root, clone_deps, cow_clone_dir_impl)
}

fn populate_worktree_dependencies_with<F>(
    source_root: &Path,
    worktree_root: &Path,
    clone_deps: bool,
    mut clone_fn: F,
) -> WorktreeSetupReport
where
    F: FnMut(&Path, &Path) -> Result<(), CowCloneError>,
{
    let mut report = WorktreeSetupReport::default();
    let canonical_source_root = match fs::canonicalize(source_root) {
        Ok(p) => p,
        Err(err) => {
            report
                .warnings
                .push(format!("skipped dependency setup: {err}"));
            return report;
        }
    };
    let canonical_worktree_root = match fs::canonicalize(worktree_root) {
        Ok(p) => p,
        Err(err) => {
            report
                .warnings
                .push(format!("skipped dependency setup: {err}"));
            return report;
        }
    };

    if !clone_deps
        && matches!(
            fs::symlink_metadata(canonical_source_root.join(".worktreeinclude")),
            Err(err) if err.kind() == io::ErrorKind::NotFound
        )
    {
        return report;
    }

    let entries = match git_stdout_z(
        &canonical_source_root,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ],
    ) {
        Ok(entries) => entries,
        Err(err) => {
            report
                .warnings
                .push(format!("skipped dependency setup: {err}"));
            return report;
        }
    };

    if clone_deps {
        let mut dep_dirs = select_cloneable_dep_dirs(&canonical_source_root, &entries);
        // Only clone directories the new worktree also ignores (see
        // `copy_worktree_include_files` for why).
        let dir_args: Vec<String> = dep_dirs
            .iter()
            .map(|rel| format!("{}/", rel.to_string_lossy()))
            .collect();
        match git_check_ignored(&canonical_worktree_root, &dir_args) {
            Ok(ignored) => dep_dirs.retain(|rel| {
                let keep = ignored.contains(&format!("{}/", rel.to_string_lossy()));
                if !keep {
                    report.warnings.push(format!(
                        "skipped CoW clone of {}: not ignored in the new worktree (uncommitted .gitignore change?)",
                        rel.display()
                    ));
                }
                keep
            }),
            Err(err) => {
                if !dep_dirs.is_empty() {
                    report.warnings.push(format!(
                        "skipped CoW dependency clone: cannot check ignore rules in worktree: {err}"
                    ));
                }
                dep_dirs.clear();
            }
        }
        for rel_dir in dep_dirs {
            let src = canonical_source_root.join(&rel_dir);
            let dst = canonical_worktree_root.join(&rel_dir);
            if dst.exists() {
                continue;
            }
            match destination_escapes_root(&dst, &canonical_worktree_root) {
                Ok(true) => {
                    report.warnings.push(format!(
                        "skipped CoW clone of {}: destination escapes worktree via symlink",
                        rel_dir.display()
                    ));
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    report
                        .warnings
                        .push(format!("skipped CoW clone of {}: {err}", rel_dir.display()));
                    continue;
                }
            }
            if let Some(parent) = dst.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    report
                        .warnings
                        .push(format!("skipped CoW clone of {}: {err}", rel_dir.display()));
                    continue;
                }
            }
            match clone_fn(&src, &dst) {
                Ok(()) => report
                    .cloned_dirs
                    .push(rel_dir.to_string_lossy().into_owned()),
                Err(CowCloneError::Unsupported(reason)) => {
                    let _ = make_tree_writable_and_remove(&dst);
                    report.warnings.push(format!(
                        "skipped CoW dependency clone (unsupported on this filesystem): {reason}"
                    ));
                    break;
                }
                Err(CowCloneError::Failed(reason)) => {
                    let _ = make_tree_writable_and_remove(&dst);
                    report.warnings.push(format!(
                        "skipped CoW clone of {}: {reason}",
                        rel_dir.display()
                    ));
                }
            }
        }
    }

    copy_worktree_include_files(
        &canonical_source_root,
        &canonical_source_root,
        &canonical_worktree_root,
        &canonical_worktree_root,
        &entries,
        &mut report,
    );

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::{create_detached_worktree_with_options, git_stdout, remove_worktree};

    fn init_repo_with_commit(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git_stdout(dir, &["init"]).unwrap();
        git_stdout(dir, &["config", "user.name", "Test User"]).unwrap();
        git_stdout(dir, &["config", "user.email", "test@example.com"]).unwrap();
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        git_stdout(dir, &["add", "README.md"]).unwrap();
        git_stdout(dir, &["commit", "-m", "init"]).unwrap();
    }

    #[test]
    fn cow_clones_gitignored_dep_dirs_independently_and_respects_toggle() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo_with_commit(&repo);
        fs::write(
            repo.join(".gitignore"),
            "target/\nnode_modules/\npackages/*/node_modules/\n",
        )
        .unwrap();
        git_stdout(&repo, &["add", ".gitignore"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "gitignore"]).unwrap();

        fs::create_dir_all(repo.join("target/debug")).unwrap();
        fs::write(repo.join("target/debug/app"), "binary-v1").unwrap();
        fs::create_dir_all(repo.join("packages/web/node_modules/pkg")).unwrap();
        fs::write(repo.join("packages/web/node_modules/pkg/index.js"), "v1").unwrap();
        // Ignored non-dependency dir should not be cloned.
        fs::create_dir_all(repo.join("scratch-logs")).unwrap();
        fs::write(repo.join("scratch-logs/out.log"), "log").unwrap();
        fs::write(
            repo.join(".gitignore"),
            "target/\nnode_modules/\npackages/*/node_modules/\nscratch-logs/\n",
        )
        .unwrap();

        let base = temp.path().join("worktrees");
        let wt_on = create_detached_worktree_with_options(&base, &repo, true).expect("create");
        assert!(!wt_on.root.join("scratch-logs").exists());

        if wt_on.setup.warnings.is_empty() {
            assert!(wt_on.setup.cloned_dirs.iter().any(|d| d == "target"));
            assert!(wt_on
                .setup
                .cloned_dirs
                .iter()
                .any(|d| d == "packages/web/node_modules"));
            let target_meta = fs::symlink_metadata(wt_on.root.join("target")).unwrap();
            assert!(target_meta.is_dir() && !target_meta.file_type().is_symlink());
            // Modifying cloned artifact must not mutate source.
            fs::write(wt_on.root.join("target/debug/app"), "binary-v2").unwrap();
            assert_eq!(
                fs::read_to_string(repo.join("target/debug/app")).unwrap(),
                "binary-v1"
            );
        } else {
            assert!(
                wt_on.setup.warnings[0].contains("unsupported"),
                "{:?}",
                wt_on.setup.warnings
            );
            assert!(!wt_on.root.join("target").exists());
        }
        remove_worktree(&wt_on.source_root, &wt_on.root).unwrap();

        let wt_off = create_detached_worktree_with_options(&base, &repo, false).expect("create");
        assert!(!wt_off.root.join("target").exists());
        assert!(!wt_off.root.join("packages/web/node_modules").exists());
        assert!(wt_off.setup.cloned_dirs.is_empty());
        remove_worktree(&wt_off.source_root, &wt_off.root).unwrap();
    }

    #[test]
    fn cow_failure_cleans_up_partial_dest_and_warns_without_blocking() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo_with_commit(&repo);
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        git_stdout(&repo, &["add", ".gitignore"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "gitignore"]).unwrap();
        fs::create_dir_all(repo.join("target")).unwrap();
        fs::write(repo.join("target/a"), "1").unwrap();

        let base = temp.path().join("worktrees");
        let wt = create_detached_worktree_with_options(&base, &repo, false).expect("create");
        let dst_root = wt.root.clone();
        let report = populate_worktree_dependencies_with(&repo, &dst_root, true, |_src, dst| {
            let ro_dir = dst.join("readonly-sub");
            fs::create_dir_all(&ro_dir).unwrap();
            fs::write(ro_dir.join("partial"), "x").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555));
            }
            Err(CowCloneError::Unsupported("EXDEV".into()))
        });
        assert!(report.cloned_dirs.is_empty());
        assert!(!dst_root.join("target").exists());
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("unsupported"));
        remove_worktree(&wt.source_root, &wt.root).unwrap();
    }

    #[test]
    fn cow_and_include_skip_paths_not_ignored_in_new_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo_with_commit(&repo);
        fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
        git_stdout(&repo, &["add", ".worktreeinclude"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "include"]).unwrap();
        // Ignore rules exist only as an uncommitted edit in the source checkout.
        fs::write(repo.join(".gitignore"), "node_modules/\n.env\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("node_modules/pkg/index.js"), "v1").unwrap();
        fs::write(repo.join(".env"), "K=1\n").unwrap();

        let base = temp.path().join("worktrees");
        let mut clone_calls = 0;
        let wt = create_detached_worktree_with_options(&base, &repo, false).expect("create");
        let report = populate_worktree_dependencies_with(&repo, &wt.root, true, |_src, _dst| {
            clone_calls += 1;
            Ok(())
        });
        assert_eq!(clone_calls, 0);
        assert!(report.cloned_dirs.is_empty());
        assert!(report.included_files.is_empty());
        assert!(!wt.root.join(".env").exists());
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("node_modules") && w.contains("not ignored")),
            "{:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains(".env") && w.contains("not ignored")),
            "{:?}",
            report.warnings
        );
        assert!(git_stdout(&wt.root, &["status", "--porcelain"])
            .unwrap()
            .is_empty());
        remove_worktree(&wt.source_root, &wt.root).unwrap();
    }

    #[test]
    fn worktreeinclude_does_not_expand_dep_dirs_for_unanchored_patterns() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo_with_commit(&repo);
        fs::write(
            repo.join(".gitignore"),
            ".env\ntarget/\nnode_modules/\nconfig/\n",
        )
        .unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
        git_stdout(&repo, &["add", ".gitignore", ".worktreeinclude"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "config"]).unwrap();

        fs::write(repo.join(".env"), "ROOT=1\n").unwrap();
        fs::create_dir_all(repo.join("config")).unwrap();
        fs::write(repo.join("config/.env"), "CFG=1\n").unwrap();
        fs::create_dir_all(repo.join("target/debug")).unwrap();
        fs::write(repo.join("target/debug/.env"), "SHOULD_SKIP=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("node_modules/pkg/.env"), "SHOULD_SKIP=1\n").unwrap();

        let base = temp.path().join("worktrees");
        let wt = create_detached_worktree_with_options(&base, &repo, false).expect("create");
        assert_eq!(
            fs::read_to_string(wt.root.join(".env")).unwrap(),
            "ROOT=1\n"
        );
        assert_eq!(
            fs::read_to_string(wt.root.join("config/.env")).unwrap(),
            "CFG=1\n"
        );
        assert!(!wt.root.join("target/debug/.env").exists());
        assert!(!wt.root.join("node_modules/pkg/.env").exists());
        remove_worktree(&wt.source_root, &wt.root).unwrap();

        // Explicit dep-dir rule still copies the targeted file.
        fs::write(
            repo.join(".worktreeinclude"),
            ".env\nnode_modules/pkg/.env\n",
        )
        .unwrap();
        git_stdout(&repo, &["add", ".worktreeinclude"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "explicit dep env"]).unwrap();
        let wt2 = create_detached_worktree_with_options(&base, &repo, false).expect("create");
        assert_eq!(
            fs::read_to_string(wt2.root.join("node_modules/pkg/.env")).unwrap(),
            "SHOULD_SKIP=1\n"
        );
        remove_worktree(&wt2.source_root, &wt2.root).unwrap();
    }

    #[test]
    fn worktreeinclude_copies_ignored_files_and_blocks_symlink_escapes() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo_with_commit(&repo);
        fs::write(
            repo.join(".gitignore"),
            ".env\nconfig/*.local\nsecret.txt\n",
        )
        .unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            ".env\nconfig/*.local\nREADME.md\n",
        )
        .unwrap();
        git_stdout(&repo, &["add", ".gitignore", ".worktreeinclude"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "config"]).unwrap();

        fs::write(repo.join(".env"), "API_KEY=local\n").unwrap();
        fs::create_dir_all(repo.join("config")).unwrap();
        fs::write(repo.join("config/dev.local"), "PORT=3000\n").unwrap();
        fs::write(repo.join("secret.txt"), "not-included\n").unwrap();

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside-secret");
            fs::write(&outside, "secret").unwrap();
            std::os::unix::fs::symlink(&outside, repo.join("config/link.local")).unwrap();
        }

        let base = temp.path().join("worktrees");
        let wt = create_detached_worktree_with_options(&base, &repo, false).expect("create");
        assert_eq!(
            fs::read_to_string(wt.root.join(".env")).unwrap(),
            "API_KEY=local\n"
        );
        assert_eq!(
            fs::read_to_string(wt.root.join("config/dev.local")).unwrap(),
            "PORT=3000\n"
        );
        assert!(!wt.root.join("secret.txt").exists());
        #[cfg(unix)]
        {
            assert!(!wt.root.join("config/link.local").exists());
            assert!(
                wt.setup
                    .warnings
                    .iter()
                    .any(|w| w.contains("symlink") && w.contains("config/link.local")),
                "{:?}",
                wt.setup.warnings
            );
        }

        // Verify destination symlink escape check directly.
        #[cfg(unix)]
        {
            let outside_dir = temp.path().join("outside-dst");
            fs::create_dir_all(&outside_dir).unwrap();
            std::os::unix::fs::symlink(&outside_dir, wt.root.join("escaped")).unwrap();
            assert!(destination_escapes_root(
                &wt.root.join("escaped/.env"),
                &fs::canonicalize(&wt.root).unwrap()
            )
            .unwrap());
        }

        remove_worktree(&wt.source_root, &wt.root).unwrap();
    }

    #[test]
    fn populate_worktree_dependencies_short_circuits_without_git_when_disabled_and_no_include() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        let report = populate_worktree_dependencies_with(&src, &dst, false, |_s, _d| {
            panic!("clone_fn must not run when clone_deps is false");
        });
        assert_eq!(report, WorktreeSetupReport::default());
    }
}
