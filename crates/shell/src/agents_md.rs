use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(crate) struct StartupAgentsSnapshot {
    pub(crate) formatted: tools::FormattedStartupAgentsMd,
    pub(crate) git_root: Option<PathBuf>,
    pub(crate) dirs: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanMode {
    BestEffort,
    Strict,
}

/// Scan local startup files with the Git root already selected by the caller.
pub(crate) fn scan_local_startup(
    cwd: &Path,
    user_dir: Option<&Path>,
    home: Option<&Path>,
    git_root: Option<PathBuf>,
    mode: ScanMode,
) -> Result<StartupAgentsSnapshot, String> {
    let mut dirs = tools::ancestor_dirs(cwd, git_root.as_deref().unwrap_or(cwd), usize::MAX);
    if dirs.is_empty() {
        dirs.push(cwd.to_path_buf());
    }
    dirs.reverse();

    let candidates = tools::startup_candidate_paths(user_dir, &dirs);
    let mut entries = Vec::with_capacity(candidates.len());
    for path in candidates {
        if mode == ScanMode::Strict {
            match fs::metadata(&path) {
                Ok(meta) if !meta.is_file() => continue,
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
            }
        }
        match fs::read_to_string(&path) {
            Ok(content) => entries.push((path, content)),
            Err(err) if mode == ScanMode::Strict && err.kind() != ErrorKind::NotFound => {
                return Err(format!("failed to read {}: {err}", path.display()));
            }
            Err(_) => {}
        }
    }
    let formatted = tools::format_startup_agents_md(
        cwd,
        home,
        &entries,
        tools::DEFAULT_STARTUP_AGENTS_MD_MAX_BYTES,
    );
    Ok(StartupAgentsSnapshot {
        formatted,
        git_root,
        dirs,
    })
}
