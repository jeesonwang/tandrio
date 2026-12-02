use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::catalog::SkillCatalog;
use crate::config::SkillsConfig;
use crate::parse::{hash_bytes, normalize_skill_name, parse_skill_with_diagnostics};
use crate::source::{DiscoverySource, SkillSourceError};
use crate::types::{
    SkillDiagnostic, SkillDiagnosticKind, SkillError, SkillInfo, MAX_SKILLS, MAX_SKILL_DEPTH,
    MAX_SKILL_ENTRIES_PER_ROOT, MAX_SKILL_FILE_BYTES,
};

const SKILL_FILE: &str = "SKILL.md";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiscoveryRoots {
    pub cwd: PathBuf,
    pub git_root: Option<PathBuf>,
    pub user_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
}

struct ScanRoot {
    path: PathBuf,
    source: String,
    model_source: String,
    priority: u32,
}

struct Candidate {
    info: SkillInfo,
    canonical: PathBuf,
    relative: String,
    priority: u32,
}

pub fn discover(roots: &DiscoveryRoots, config: &SkillsConfig) -> Result<SkillCatalog, SkillError> {
    if !config.enabled {
        return Ok(SkillCatalog::default());
    }

    let scan_roots = collect_scan_roots(roots, config, false)?;
    let ignore = resolve_ignore(config, roots, false)?;
    let mut candidates = Vec::new();
    let mut diagnostics = Vec::new();
    for root in &scan_roots {
        if let Err(error) = collect_from_root(root, roots, &mut candidates, &mut diagnostics) {
            diagnostics.push(skill_error_diagnostic(&root.path, error));
        }
    }
    resolve_catalog(candidates, diagnostics, &ignore, &config.disabled)
}

/// Walk already-authorized roots through `source`. Paths that escape a root are not read.
pub async fn discover_with(
    source: &dyn DiscoverySource,
    roots: &DiscoveryRoots,
    config: &SkillsConfig,
) -> Result<SkillCatalog, SkillError> {
    if !config.enabled {
        return Ok(SkillCatalog::default());
    }
    let scan_roots = collect_scan_roots(roots, config, true)?;
    let ignore = resolve_ignore(config, roots, true)?;
    let mut candidates = Vec::new();
    let mut diagnostics = Vec::new();
    for root in &scan_roots {
        match collect_from_source(source, root, roots, &mut candidates, &mut diagnostics).await {
            Ok(()) => {}
            Err(SkillError::Cancelled) => return Err(SkillError::Cancelled),
            Err(error) => diagnostics.push(skill_error_diagnostic(&root.path, error)),
        }
    }
    resolve_catalog(candidates, diagnostics, &ignore, &config.disabled)
}

async fn collect_from_source(
    source: &dyn DiscoverySource,
    root: &ScanRoot,
    roots: &DiscoveryRoots,
    candidates: &mut Vec<Candidate>,
    diagnostics: &mut Vec<SkillDiagnostic>,
) -> Result<(), SkillError> {
    let listed = match source.list(root.path.clone()).await {
        Ok(entries) => entries,
        Err(error) if source_missing(&error) => return Ok(()),
        Err(error) if error.is_cancelled() => return Err(SkillError::Cancelled),
        Err(error) => {
            return Err(SkillError::Io(format!(
                "{}: {}",
                root.source, error.message
            )))
        }
    };
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    let mut files = Vec::new();
    let mut entries = 0usize;
    for entry in listed {
        entries += 1;
        if entries > MAX_SKILL_ENTRIES_PER_ROOT {
            return Err(SkillError::Limit(format!(
                "{}: exceeds {MAX_SKILL_ENTRIES_PER_ROOT} directory entries",
                root.source
            )));
        }
        if !lexical_under(&root.path, &entry.path) {
            diagnostics.push(SkillDiagnostic {
                path: entry.path,
                kind: SkillDiagnosticKind::OutsideRoot,
                message: format!("path is outside skill root {}", root.path.display()),
            });
            continue;
        }
        classify_entry(&entry, 0, &mut stack, &mut files);
    }
    while let Some((dir, depth)) = stack.pop() {
        let children = match source.list(dir.clone()).await {
            Ok(entries) => entries,
            Err(error) if source_missing(&error) => continue,
            Err(error) if error.is_cancelled() => return Err(SkillError::Cancelled),
            Err(error) => {
                return Err(SkillError::Io(format!(
                    "{}: {}",
                    root.source, error.message
                )))
            }
        };
        for entry in children {
            entries += 1;
            if entries > MAX_SKILL_ENTRIES_PER_ROOT {
                return Err(SkillError::Limit(format!(
                    "{}: exceeds {MAX_SKILL_ENTRIES_PER_ROOT} directory entries",
                    root.source
                )));
            }
            if !lexical_under(&root.path, &entry.path) {
                diagnostics.push(SkillDiagnostic {
                    path: entry.path,
                    kind: SkillDiagnosticKind::OutsideRoot,
                    message: format!("path is outside skill root {}", root.path.display()),
                });
                continue;
            }
            if entry.is_dir && depth >= MAX_SKILL_DEPTH {
                return Err(SkillError::Limit(format!(
                    "{}: exceeds depth {MAX_SKILL_DEPTH}",
                    root.source
                )));
            }
            classify_entry(&entry, depth + 1, &mut stack, &mut files);
        }
    }
    for file in files {
        let bytes = match source.read(file.clone()).await {
            Ok(bytes) => bytes,
            Err(error) if error.is_cancelled() => return Err(SkillError::Cancelled),
            Err(error) => {
                diagnostics.push(SkillDiagnostic {
                    path: file,
                    kind: SkillDiagnosticKind::Io,
                    message: error.message,
                });
                continue;
            }
        };
        ingest_bytes(
            &file,
            &root.path,
            root,
            roots,
            &bytes,
            candidates,
            diagnostics,
        )?;
    }
    Ok(())
}

fn classify_entry(
    entry: &crate::source::SkillSourceEntry,
    depth: usize,
    stack: &mut Vec<(PathBuf, usize)>,
    files: &mut Vec<PathBuf>,
) {
    let is_skill = entry.path.file_name().and_then(|name| name.to_str()) == Some(SKILL_FILE);
    if entry.is_dir {
        stack.push((entry.path.clone(), depth));
    } else if is_skill {
        files.push(entry.path.clone());
    }
}

fn source_missing(error: &SkillSourceError) -> bool {
    error.is_not_found()
}

fn lexical_under(root: &Path, path: &Path) -> bool {
    let root = normalize_lexical(root);
    let path = normalize_lexical(path);
    path.starts_with(&root)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<std::path::Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match stack.last() {
                Some(std::path::Component::Normal(_)) => {
                    stack.pop();
                }
                Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
                _ => stack.push(component),
            },
            other => stack.push(other),
        }
    }
    stack
        .iter()
        .map(|component| component.as_os_str())
        .collect()
}

fn ingest_bytes(
    path: &Path,
    trust_root: &Path,
    root: &ScanRoot,
    roots: &DiscoveryRoots,
    bytes: &[u8],
    candidates: &mut Vec<Candidate>,
    diagnostics: &mut Vec<SkillDiagnostic>,
) -> Result<(), SkillError> {
    if !lexical_under(trust_root, path) {
        diagnostics.push(SkillDiagnostic {
            path: path.to_path_buf(),
            kind: SkillDiagnosticKind::OutsideRoot,
            message: format!(
                "{} is outside skill root {}",
                path.display(),
                trust_root.display()
            ),
        });
        return Ok(());
    }
    if bytes.len() > MAX_SKILL_FILE_BYTES {
        diagnostics.push(SkillDiagnostic {
            path: path.to_path_buf(),
            kind: SkillDiagnosticKind::Limit,
            message: format!("file exceeds {MAX_SKILL_FILE_BYTES} bytes"),
        });
        return Ok(());
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            diagnostics.push(SkillDiagnostic {
                path: path.to_path_buf(),
                kind: SkillDiagnosticKind::NotUtf8,
                message: "SKILL.md is not valid UTF-8".into(),
            });
            return Ok(());
        }
    };
    match parse_skill_with_diagnostics(path, text, hash_bytes(bytes)) {
        Ok((mut info, mut parsed_diagnostics)) => {
            info.source = root.source.clone();
            info.model_source = root.model_source.clone();
            info.path = path.to_path_buf();
            info.base_directory = path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| path.to_path_buf());
            info.model_base_directory =
                format_skill_model_dir_with_mode(&info.base_directory, roots, true);
            let relative = path
                .strip_prefix(trust_root)
                .map(path_to_unix)
                .unwrap_or_else(|_| path_to_unix(path));
            diagnostics.append(&mut parsed_diagnostics);
            candidates.push(Candidate {
                info,
                canonical: path.to_path_buf(),
                relative,
                priority: root.priority,
            });
        }
        Err(SkillError::InvalidMetadata(message)) => {
            diagnostics.push(SkillDiagnostic {
                path: path.to_path_buf(),
                kind: SkillDiagnosticKind::InvalidMetadata,
                message,
            });
        }
        Err(SkillError::InvalidName(message)) => {
            diagnostics.push(SkillDiagnostic {
                path: path.to_path_buf(),
                kind: SkillDiagnosticKind::InvalidName,
                message,
            });
        }
        Err(other) => return Err(other),
    }
    Ok(())
}

fn collect_scan_roots(
    roots: &DiscoveryRoots,
    config: &SkillsConfig,
    remote: bool,
) -> Result<Vec<ScanRoot>, SkillError> {
    let mut out = Vec::new();
    let mut priority = 0u32;
    for layer in project_layers(&roots.cwd, roots.git_root.as_deref(), remote) {
        push_root(
            &mut out,
            roots,
            layer.join(".tandrio").join("skills"),
            &mut priority,
            remote,
        );
        push_root(
            &mut out,
            roots,
            layer.join(".agents").join("skills"),
            &mut priority,
            remote,
        );
    }
    if let Some(user_dir) = &roots.user_dir {
        push_root(
            &mut out,
            roots,
            user_dir.join("skills"),
            &mut priority,
            remote,
        );
    }
    if let Some(home) = &roots.home {
        push_root(
            &mut out,
            roots,
            home.join(".agents").join("skills"),
            &mut priority,
            remote,
        );
    }
    let base = roots
        .config_dir
        .as_deref()
        .or(roots.user_dir.as_deref())
        .unwrap_or(roots.cwd.as_path());
    for raw in &config.paths {
        let path = expand_path(raw, roots.home.as_deref(), base)?;
        push_root(&mut out, roots, path, &mut priority, remote);
    }
    Ok(out)
}

pub fn discovery_root_paths(
    roots: &DiscoveryRoots,
    config: &SkillsConfig,
    remote: bool,
) -> Vec<PathBuf> {
    collect_scan_roots(roots, config, remote)
        .map(|items| items.into_iter().map(|r| r.path).collect())
        .unwrap_or_default()
}

fn push_root(
    out: &mut Vec<ScanRoot>,
    roots: &DiscoveryRoots,
    path: PathBuf,
    priority: &mut u32,
    remote: bool,
) {
    let model_source = format_skill_model_dir_with_mode(&path, roots, remote);
    out.push(ScanRoot {
        source: path.display().to_string(),
        model_source,
        path,
        priority: *priority,
    });
    *priority += 1;
}

pub fn format_skill_model_dir(path: &Path, roots: &DiscoveryRoots) -> String {
    format_skill_model_dir_with_mode(path, roots, false)
}

pub fn format_skill_model_dir_with_mode(
    path: &Path,
    roots: &DiscoveryRoots,
    remote: bool,
) -> String {
    let allow_canonicalize = !remote;
    let norm = normalize_lexical(path);
    if !roots.cwd.as_os_str().is_empty() {
        if let Some(rel) = strip_relative_root(&norm, path, &roots.cwd, allow_canonicalize) {
            return if rel.is_empty() { ".".to_string() } else { rel };
        }
    }
    if let Some(home) = &roots.home {
        if !home.as_os_str().is_empty() {
            if let Some(rel) = strip_relative_root(&norm, path, home, allow_canonicalize) {
                return if rel.is_empty() {
                    "$HOME".to_string()
                } else {
                    format!("$HOME/{rel}")
                };
            }
        }
    }
    norm.to_string_lossy().replace('\\', "/")
}

fn strip_relative_root(
    norm_path: &Path,
    raw_path: &Path,
    root: &Path,
    allow_canonicalize: bool,
) -> Option<String> {
    let norm_root = normalize_lexical(root);
    if let Ok(rel) = norm_path.strip_prefix(&norm_root) {
        return Some(path_to_unix(rel));
    }
    if !allow_canonicalize {
        return None;
    }
    if let Ok(canon_root) = fs::canonicalize(root) {
        if let Ok(rel) = norm_path.strip_prefix(&canon_root) {
            return Some(path_to_unix(rel));
        }
        let canon_or_ancestor = fs::canonicalize(raw_path)
            .unwrap_or_else(|_| normalize_existing_or_ancestor(norm_path));
        if let Ok(rel) = canon_or_ancestor.strip_prefix(&canon_root) {
            return Some(path_to_unix(rel));
        }
    }
    None
}

fn normalize_existing_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut rest = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        rest.push(name.to_os_string());
        match cursor.parent() {
            Some(parent) => {
                if let Ok(canon) = fs::canonicalize(parent) {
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
    path.to_path_buf()
}

fn project_layers(cwd: &Path, git_root: Option<&Path>, remote: bool) -> Vec<PathBuf> {
    let normalize = |path: &Path| {
        if remote {
            normalize_lexical(path)
        } else {
            normalize_existing(path)
        }
    };
    let cwd = normalize(cwd);
    let mut layers = vec![cwd.clone()];
    let Some(git_root) = git_root else {
        return layers;
    };
    let git_root = normalize(git_root);
    if !cwd.starts_with(&git_root) {
        return layers;
    }
    let mut current = cwd;
    while current != git_root {
        match current.parent() {
            Some(parent) => {
                current = parent.to_path_buf();
                layers.push(current.clone());
            }
            None => break,
        }
    }
    layers
}

fn normalize_existing(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn expand_path(raw: &str, home: Option<&Path>, base: &Path) -> Result<PathBuf, SkillError> {
    if raw == "~" {
        return home
            .map(Path::to_path_buf)
            .ok_or_else(|| SkillError::Io("cannot expand ~ without an injected home".into()));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home =
            home.ok_or_else(|| SkillError::Io("cannot expand ~/ without an injected home".into()))?;
        return Ok(home.join(rest));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(base.join(path))
    }
}

fn resolve_ignore(
    config: &SkillsConfig,
    roots: &DiscoveryRoots,
    remote: bool,
) -> Result<Vec<PathBuf>, SkillError> {
    let base = roots
        .config_dir
        .as_deref()
        .or(roots.user_dir.as_deref())
        .unwrap_or(roots.cwd.as_path());
    let mut out = Vec::new();
    for raw in &config.ignore {
        let path = expand_path(raw, roots.home.as_deref(), base)?;
        out.push(if remote {
            normalize_lexical(&path)
        } else {
            fs::canonicalize(&path).unwrap_or(path)
        });
    }
    Ok(out)
}

fn is_ignored(canonical: &Path, ignore: &[PathBuf]) -> bool {
    ignore
        .iter()
        .any(|prefix| canonical == prefix || canonical.starts_with(prefix))
}

fn collect_from_root(
    root: &ScanRoot,
    roots: &DiscoveryRoots,
    candidates: &mut Vec<Candidate>,
    diagnostics: &mut Vec<SkillDiagnostic>,
) -> Result<(), SkillError> {
    match fs::symlink_metadata(&root.path) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error(&root.source, err)),
    }
    let followed = match fs::metadata(&root.path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error(&root.source, err)),
    };

    if followed.is_file() {
        if root.path.file_name().and_then(|name| name.to_str()) != Some(SKILL_FILE) {
            return Ok(());
        }
        let canonical = match fs::canonicalize(&root.path) {
            Ok(path) => path,
            Err(err) => {
                diagnostics.push(io_diagnostic(&root.path, err));
                return Ok(());
            }
        };
        let trust_root = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| canonical.clone());
        ingest_file(
            &canonical,
            &trust_root,
            root,
            roots,
            candidates,
            diagnostics,
        )?;
        return Ok(());
    }

    if !followed.is_dir() {
        return Ok(());
    }

    let trust_root = fs::canonicalize(&root.path).map_err(|err| io_error(&root.source, err))?;
    for file in walk_skill_files(&trust_root, &root.source)? {
        ingest_file(&file, &trust_root, root, roots, candidates, diagnostics)?;
    }
    Ok(())
}

fn walk_skill_files(root: &Path, source: &str) -> Result<Vec<PathBuf>, SkillError> {
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut entries = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let reader = fs::read_dir(&dir).map_err(|err| io_error(source, err))?;
        for entry in reader {
            let entry = entry.map_err(|err| io_error(source, err))?;
            entries += 1;
            if entries > MAX_SKILL_ENTRIES_PER_ROOT {
                return Err(SkillError::Limit(format!(
                    "{source}: exceeds {MAX_SKILL_ENTRIES_PER_ROOT} directory entries"
                )));
            }
            let path = entry.path();
            let file_type = entry.file_type().map_err(|err| io_error(source, err))?;
            let is_skill = entry.file_name() == SKILL_FILE;
            if file_type.is_symlink() {
                if is_skill {
                    files.push(path);
                }
                continue;
            }
            if file_type.is_dir() {
                if depth >= MAX_SKILL_DEPTH {
                    return Err(SkillError::Limit(format!(
                        "{source}: exceeds depth {MAX_SKILL_DEPTH}"
                    )));
                }
                stack.push((path, depth + 1));
            } else if file_type.is_file() && is_skill {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn ingest_file(
    path: &Path,
    trust_root: &Path,
    root: &ScanRoot,
    roots: &DiscoveryRoots,
    candidates: &mut Vec<Candidate>,
    diagnostics: &mut Vec<SkillDiagnostic>,
) -> Result<(), SkillError> {
    let canonical = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(err) => {
            diagnostics.push(io_diagnostic(path, err));
            return Ok(());
        }
    };
    if !canonical.starts_with(trust_root) {
        diagnostics.push(SkillDiagnostic {
            path: path.to_path_buf(),
            kind: SkillDiagnosticKind::OutsideRoot,
            message: format!(
                "{} is outside skill root {}",
                canonical.display(),
                trust_root.display()
            ),
        });
        return Ok(());
    }

    let bytes = match read_bounded(&canonical, &root.source) {
        Ok(bytes) => bytes,
        Err(error) => {
            diagnostics.push(skill_error_diagnostic(&canonical, error));
            return Ok(());
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(_) => {
            diagnostics.push(SkillDiagnostic {
                path: canonical,
                kind: SkillDiagnosticKind::NotUtf8,
                message: "SKILL.md is not valid UTF-8".into(),
            });
            return Ok(());
        }
    };

    match parse_skill_with_diagnostics(&canonical, text, hash_bytes(&bytes)) {
        Ok((mut info, mut parsed_diagnostics)) => {
            info.source = root.source.clone();
            info.model_source = root.model_source.clone();
            info.path = canonical.clone();
            info.base_directory = canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| canonical.clone());
            info.model_base_directory = format_skill_model_dir(&info.base_directory, roots);
            let relative = canonical
                .strip_prefix(trust_root)
                .map(path_to_unix)
                .unwrap_or_else(|_| path_to_unix(&canonical));
            diagnostics.append(&mut parsed_diagnostics);
            candidates.push(Candidate {
                info,
                canonical,
                relative,
                priority: root.priority,
            });
        }
        Err(SkillError::InvalidMetadata(message)) => {
            diagnostics.push(SkillDiagnostic {
                path: canonical,
                kind: SkillDiagnosticKind::InvalidMetadata,
                message,
            });
        }
        Err(SkillError::InvalidName(message)) => {
            diagnostics.push(SkillDiagnostic {
                path: canonical,
                kind: SkillDiagnosticKind::InvalidName,
                message,
            });
        }
        Err(other) => return Err(other),
    }
    Ok(())
}

fn read_bounded(path: &Path, source: &str) -> Result<Vec<u8>, SkillError> {
    let file = File::open(path).map_err(|err| io_error(source, err))?;
    let mut buf = Vec::new();
    file.take(MAX_SKILL_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_error(source, err))?;
    if buf.len() > MAX_SKILL_FILE_BYTES {
        return Err(SkillError::Limit(format!(
            "{source}: file {} exceeds {MAX_SKILL_FILE_BYTES} bytes",
            path.display()
        )));
    }
    Ok(buf)
}

fn resolve_catalog(
    candidates: Vec<Candidate>,
    mut diagnostics: Vec<SkillDiagnostic>,
    ignore: &[PathBuf],
    disabled: &[String],
) -> Result<SkillCatalog, SkillError> {
    let mut by_canon: BTreeMap<PathBuf, Candidate> = BTreeMap::new();
    for candidate in candidates {
        match by_canon.get(&candidate.canonical) {
            Some(existing)
                if existing.priority < candidate.priority
                    || (existing.priority == candidate.priority
                        && existing.relative <= candidate.relative) => {}
            _ => {
                by_canon.insert(candidate.canonical.clone(), candidate);
            }
        }
    }

    let mut kept = Vec::new();
    for candidate in by_canon.into_values() {
        if is_ignored(&candidate.canonical, ignore) {
            diagnostics.push(SkillDiagnostic {
                path: candidate.canonical.clone(),
                kind: SkillDiagnosticKind::Ignored,
                message: format!("ignored '{}'", candidate.info.name),
            });
            continue;
        }
        kept.push(candidate);
    }

    kept.sort_by(|left, right| {
        left.info
            .name
            .cmp(&right.info.name)
            .then(left.priority.cmp(&right.priority))
            .then(left.relative.cmp(&right.relative))
    });

    let mut winners: BTreeMap<String, Candidate> = BTreeMap::new();
    for candidate in kept {
        match winners.get(&candidate.info.name) {
            None => {
                winners.insert(candidate.info.name.clone(), candidate);
            }
            Some(existing) => {
                let kind = if existing.priority == candidate.priority {
                    SkillDiagnosticKind::Conflict
                } else {
                    SkillDiagnosticKind::Overridden
                };
                diagnostics.push(SkillDiagnostic {
                    path: candidate.canonical.clone(),
                    kind,
                    message: format!(
                        "skill '{}' from {} overridden by {}",
                        candidate.info.name, candidate.info.source, existing.info.source
                    ),
                });
            }
        }
    }

    if winners.len() > MAX_SKILLS {
        return Err(SkillError::Limit(format!(
            "catalog exceeds {MAX_SKILLS} skills"
        )));
    }

    let disabled: HashSet<String> = disabled
        .iter()
        .map(|name| normalize_skill_name(name))
        .filter(|name| !name.is_empty())
        .collect();
    let mut skills = BTreeMap::new();
    for (name, mut candidate) in winners {
        if disabled.contains(&name) {
            candidate.info.enabled = false;
        }
        skills.insert(name, candidate.info);
    }

    let mut catalog = SkillCatalog {
        skills,
        diagnostics,
    };
    if let Err(SkillError::Limit(message)) = catalog.model_listing() {
        catalog.diagnostics.push(SkillDiagnostic {
            path: PathBuf::from("<catalog>"),
            kind: SkillDiagnosticKind::Limit,
            message,
        });
    }
    Ok(catalog)
}

fn skill_error_diagnostic(path: &Path, error: SkillError) -> SkillDiagnostic {
    let (kind, message) = match error {
        SkillError::Limit(message) => (SkillDiagnosticKind::Limit, message),
        SkillError::Io(message) => (SkillDiagnosticKind::Io, message),
        other => (SkillDiagnosticKind::Io, other.to_string()),
    };
    SkillDiagnostic {
        path: path.to_path_buf(),
        kind,
        message,
    }
}

fn path_to_unix(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn io_error(source: &str, err: io::Error) -> SkillError {
    SkillError::Io(format!("{source}: {err}"))
}

fn io_diagnostic(path: &Path, err: io::Error) -> SkillDiagnostic {
    SkillDiagnostic {
        path: path.to_path_buf(),
        kind: SkillDiagnosticKind::Io,
        message: err.to_string(),
    }
}

#[cfg(all(test, unix))]
mod discovery_path_tests {
    use super::*;

    #[test]
    fn remote_skill_model_dir_uses_lexical_formatting_without_following_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::create_dir_all(real.join(".agents/skills/demo")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let roots = DiscoveryRoots {
            cwd: link.clone(),
            ..Default::default()
        };
        let target = real.join(".agents/skills/demo");
        assert_eq!(
            format_skill_model_dir_with_mode(&target, &roots, false),
            ".agents/skills/demo"
        );
        let remote_formatted = format_skill_model_dir_with_mode(&target, &roots, true);
        assert_ne!(remote_formatted, ".agents/skills/demo");
        assert!(
            remote_formatted.ends_with("/real/.agents/skills/demo"),
            "{remote_formatted}"
        );
        assert_eq!(
            format_skill_model_dir_with_mode(&link.join(".agents/skills/demo"), &roots, true),
            ".agents/skills/demo"
        );
    }

    #[cfg(unix)]
    #[test]
    fn normalize_lexical_preserves_leading_parent_dir_and_strip_relative_root_resolves_missing_under_symlink(
    ) {
        assert_eq!(
            normalize_lexical(Path::new("../outside/file")),
            PathBuf::from("../outside/file")
        );
        assert!(!lexical_under(Path::new("ws"), Path::new("../ws/file")));

        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let link_missing = link.join("missing_a").join("..").join("b").join("SKILL.md");
        let norm_missing = normalize_lexical(&link_missing);
        assert_eq!(
            strip_relative_root(&norm_missing, &link_missing, &real, true),
            Some("b/SKILL.md".to_string())
        );
        assert_eq!(
            strip_relative_root(&norm_missing, &link_missing, &real, false),
            None
        );
    }
}
