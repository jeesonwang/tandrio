//! Runtime discovery of directory-level `AGENTS.md` files.
//!
//! Aligns with Grok Build's `AgentsMdTracker`: walk from an accessed path up
//! to the git root, report newly found `AGENTS.md` paths once, skip gitignored
//! files, and no-op when there is no git root. First version recognizes only
//! the filename `AGENTS.md`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::paths::normalize_path;

pub const AGENTS_MD_FILENAME: &str = "AGENTS.md";
pub const AGENTS_MD_DISCOVERY_PREFIX: &str =
    "Discovered project instruction files (read them if they apply to the current task):";

const MAX_WALK_DEPTH: usize = 10;

pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let mut cur = cwd.to_path_buf();
    if cur.join(".git").exists() {
        return Some(cur);
    }
    while let Some(parent) = cur.parent() {
        cur = parent.to_path_buf();
        if cur.join(".git").exists() {
            return Some(cur);
        }
    }
    None
}

/// Directories from git root down to cwd (inclusive). Without a git root,
/// only cwd.
pub fn startup_dir_chain(cwd: &Path) -> (Option<PathBuf>, Vec<PathBuf>) {
    match git_root(cwd) {
        Some(root) => {
            let mut dirs = Vec::new();
            let mut cur = cwd.to_path_buf();
            loop {
                let at_root = cur == root;
                dirs.push(cur.clone());
                if at_root {
                    break;
                }
                match cur.parent() {
                    Some(parent) => cur = parent.to_path_buf(),
                    None => break,
                }
            }
            dirs.reverse();
            (Some(root), dirs)
        }
        None => (None, vec![cwd.to_path_buf()]),
    }
}

pub fn build_gitignore(repo_root: &Path) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(repo_root);
    let gitignore = repo_root.join(".gitignore");
    if gitignore.exists() {
        let _ = builder.add(&gitignore);
    }
    builder.build().ok()
}

pub fn is_ignored(gitignore: &Gitignore, path: &Path, git_root: Option<&Path>) -> bool {
    let check_path = match git_root {
        Some(root) => match path.strip_prefix(root) {
            Ok(relative) => relative,
            Err(_) => return false,
        },
        None => {
            if path.is_absolute() {
                return false;
            }
            path
        }
    };
    gitignore
        .matched_path_or_any_parents(check_path, check_path.is_dir())
        .is_ignore()
}

pub fn format_agents_md_discovery_reminder(paths: &[PathBuf]) -> String {
    let mut out = String::from(AGENTS_MD_DISCOVERY_PREFIX);
    out.push('\n');
    for path in paths {
        out.push_str("- ");
        out.push_str(&path.display().to_string());
        out.push('\n');
    }
    out
}

pub fn parse_agents_md_discovery_reminder(content: &str) -> Option<Vec<PathBuf>> {
    let rest = content.strip_prefix(AGENTS_MD_DISCOVERY_PREFIX)?;
    let paths: Vec<PathBuf> = rest
        .lines()
        .filter_map(|line| line.strip_prefix("- ").map(PathBuf::from))
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

#[derive(Debug, Default)]
pub struct AgentsMdTracker {
    checked_dirs: HashSet<PathBuf>,
    initial_discovery: HashSet<PathBuf>,
    reminded: HashSet<PathBuf>,
    git_root: Option<PathBuf>,
    gitignore: Option<Gitignore>,
    history_restored: bool,
}

impl AgentsMdTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed(
        &mut self,
        initial_paths: Vec<PathBuf>,
        git_root: Option<PathBuf>,
        initial_chain: Vec<PathBuf>,
        gitignore: Option<Gitignore>,
    ) {
        for path in initial_paths {
            let canonical = normalize_path(path);
            self.initial_discovery.insert(canonical.clone());
            if let Some(parent) = canonical.parent() {
                self.checked_dirs.insert(parent.to_path_buf());
            }
        }
        for dir in initial_chain {
            self.checked_dirs.insert(normalize_path(dir));
        }
        self.git_root = git_root.map(normalize_path);
        self.gitignore = gitignore;
    }

    pub fn restore_reminded(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            self.reminded.insert(normalize_path(path));
        }
        self.history_restored = true;
    }

    pub fn needs_history_restore(&self) -> bool {
        !self.history_restored
    }

    pub fn mark_history_restored(&mut self) {
        self.history_restored = true;
    }

    pub fn check_path(&mut self, target_path: &Path) -> Vec<PathBuf> {
        let git_root = match &self.git_root {
            Some(root) => root.clone(),
            None => return vec![],
        };

        let is_dir = target_path.is_dir();
        let raw_start_dir = if is_dir {
            target_path.to_path_buf()
        } else {
            match target_path.parent() {
                Some(parent) => parent.to_path_buf(),
                None => return vec![],
            }
        };
        let start_dir = normalize_path(raw_start_dir);
        if !start_dir.starts_with(&git_root) {
            return vec![];
        }

        let mut discoveries = Vec::new();
        let mut current = Some(start_dir.as_path());
        let mut depth = 0;
        while let Some(dir) = current {
            if !dir.starts_with(&git_root) {
                break;
            }
            if depth >= MAX_WALK_DEPTH {
                break;
            }
            depth += 1;

            let dir_buf = dir.to_path_buf();
            if !self.checked_dirs.contains(&dir_buf) {
                self.checked_dirs.insert(dir_buf);

                let agents_path = dir.join(AGENTS_MD_FILENAME);
                if agents_path.is_file() {
                    let canonical = normalize_path(agents_path);
                    if !self.is_ignored(&canonical)
                        && !self.initial_discovery.contains(&canonical)
                        && !self.reminded.contains(&canonical)
                    {
                        discoveries.push(canonical.clone());
                        self.reminded.insert(canonical);
                    }
                }
            }

            if dir == git_root.as_path() {
                break;
            }
            current = dir.parent();
        }

        discoveries.reverse();
        discoveries
    }

    pub fn on_compaction(&mut self) {
        self.reminded.clear();
        self.checked_dirs.clear();
        self.history_restored = true;
    }

    pub fn reminded_paths(&self) -> &HashSet<PathBuf> {
        &self.reminded
    }

    fn is_ignored(&self, path: &Path) -> bool {
        let Some(gi) = &self.gitignore else {
            return false;
        };
        is_ignored(gi, path, self.git_root.as_deref())
    }
}
