use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::catalog::SkillCatalog;
use crate::config::SkillsConfig;
use crate::parse::{hash_bytes, normalize_skill_name, parse_skill_with_name};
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

struct ScanDiagnostics {
    entries: Vec<SkillDiagnostic>,
    disabled: HashSet<String>,
    muted: BTreeSet<PathBuf>,
}

impl ScanDiagnostics {
    fn new(config: &SkillsConfig) -> Self {
        Self {
            entries: Vec::new(),
            disabled: config
                .disabled
                .iter()
                .map(|name| normalize_skill_name(name))
                .filter(|name| !name.is_empty())
                .collect(),
            muted: BTreeSet::new(),
        }
    }

    fn push(&mut self, diagnostic: SkillDiagnostic) {
        self.entries.push(diagnostic);
    }

    fn parse(
        &mut self,
        path: &Path,
        text: &str,
        hash: String,
    ) -> Result<(SkillInfo, Vec<SkillDiagnostic>), SkillError> {
        parse_skill_with_name(path, text, hash, |name| {
            if self.disabled.contains(name) {
                self.muted.insert(path.to_path_buf());
            }
        })
    }
}

struct ScanRoot {
    configured: bool,
    path: PathBuf,
    layer_boundary: Option<PathBuf>,
    source: String,
    model_source: String,
    priority: u32,
}

impl ScanRoot {
    fn report_missing(&self, diagnostics: &mut ScanDiagnostics) {
        if self.configured {
            diagnostics.push(SkillDiagnostic {
                path: self.path.clone(),
                kind: SkillDiagnosticKind::MissingPath,
                message: "configured skill path does not exist".into(),
            });
        }
    }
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
    let mut diagnostics = ScanDiagnostics::new(config);
    for root in &scan_roots {
        if let Err(error) = collect_from_root(root, roots, &mut candidates, &mut diagnostics) {
            diagnostics.push(skill_error_diagnostic(&root.path, error));
        }
    }
    resolve_catalog(candidates, diagnostics, &ignore)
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
    let mut diagnostics = ScanDiagnostics::new(config);
    for root in &scan_roots {
        match collect_from_source(source, root, roots, &mut candidates, &mut diagnostics).await {
            Ok(()) => {}
            Err(SkillError::Cancelled) => return Err(SkillError::Cancelled),
            Err(error) => diagnostics.push(skill_error_diagnostic(&root.path, error)),
        }
    }
    resolve_catalog(candidates, diagnostics, &ignore)
}

async fn collect_from_source(
    source: &dyn DiscoverySource,
    root: &ScanRoot,
    roots: &DiscoveryRoots,
    candidates: &mut Vec<Candidate>,
    diagnostics: &mut ScanDiagnostics,
) -> Result<(), SkillError> {
    let listed = match source.list(root.path.clone()).await {
        Ok(entries) => entries,
        Err(error) if source_missing(&error) => {
            root.report_missing(diagnostics);
            return Ok(());
        }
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

fn strip_lexical_prefix_str(
    norm_path: &Path,
    norm_root: &Path,
    root_is_empty: bool,
) -> Option<String> {
    if root_is_empty {
        return None;
    }
    if norm_root.as_os_str().is_empty() {
        return (!norm_path.is_absolute()
            && !matches!(
                norm_path.components().next(),
                Some(std::path::Component::ParentDir)
            ))
        .then(|| path_to_unix(norm_path));
    }
    if norm_path.is_absolute() != norm_root.is_absolute() {
        return None;
    }
    norm_path.strip_prefix(norm_root).ok().map(path_to_unix)
}

fn lexical_under(root: &Path, path: &Path) -> bool {
    if root.as_os_str().is_empty() {
        return false;
    }
    let norm_root = normalize_lexical(root);
    let norm_path = normalize_lexical(path);
    if norm_root.as_os_str().is_empty() {
        return !norm_path.is_absolute()
            && !matches!(
                norm_path.components().next(),
                Some(std::path::Component::ParentDir)
            );
    }
    if norm_root.is_absolute() != norm_path.is_absolute() {
        return false;
    }
    norm_path.starts_with(&norm_root)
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
    diagnostics: &mut ScanDiagnostics,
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
    match diagnostics.parse(path, text, hash_bytes(bytes)) {
        Ok((mut info, mut parsed_diagnostics)) => {
            info.source = root.source.clone();
            info.model_source = root.model_source.clone();
            info.path = path.to_path_buf();
            info.base_directory = path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| path.to_path_buf());
            let norm_path = normalize_lexical(path);
            let norm_trust = normalize_lexical(trust_root);
            info.model_base_directory =
                format_skill_model_dir_with_mode(&info.base_directory, roots, true);
            let relative = strip_lexical_prefix_str(
                &norm_path,
                &norm_trust,
                trust_root.as_os_str().is_empty(),
            )
            .unwrap_or_else(|| path_to_unix(&norm_path));
            diagnostics.entries.append(&mut parsed_diagnostics);
            candidates.push(Candidate {
                info,
                canonical: norm_path,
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
            Some(layer.clone()),
            &mut priority,
            remote,
            false,
        );
        push_root(
            &mut out,
            roots,
            layer.join(".agents").join("skills"),
            Some(layer),
            &mut priority,
            remote,
            false,
        );
    }
    if let Some(user_dir) = &roots.user_dir {
        push_root(
            &mut out,
            roots,
            user_dir.join("skills"),
            None,
            &mut priority,
            remote,
            false,
        );
    }
    if let Some(home) = &roots.home {
        push_root(
            &mut out,
            roots,
            home.join(".agents").join("skills"),
            None,
            &mut priority,
            remote,
            false,
        );
    }
    let base = roots
        .config_dir
        .as_deref()
        .or(roots.user_dir.as_deref())
        .unwrap_or(roots.cwd.as_path());
    for raw in &config.paths {
        let path = expand_path(raw, roots.home.as_deref(), base)?;
        push_root(&mut out, roots, path, None, &mut priority, remote, true);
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
    layer_boundary: Option<PathBuf>,
    priority: &mut u32,
    remote: bool,
    configured: bool,
) {
    let model_source = format_skill_model_dir_with_mode(&path, roots, remote);
    out.push(ScanRoot {
        configured,
        source: path.display().to_string(),
        layer_boundary,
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
        if !home.as_os_str().is_empty() && home.is_absolute() {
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

fn resolve_local_canonical_or_ancestor(raw_path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(raw_path) {
        return canon;
    }
    let mut cur = PathBuf::new();
    let mut missing_depth = 0usize;
    for comp in raw_path.components() {
        match comp {
            std::path::Component::Prefix(p) => cur.push(p.as_os_str()),
            std::path::Component::RootDir => cur.push(comp.as_os_str()),
            std::path::Component::CurDir => {
                if cur.as_os_str().is_empty() {
                    if let Ok(canon) = fs::canonicalize(".") {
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
                        if let Ok(canon) = fs::canonicalize(".") {
                            cur = canon;
                        }
                    }
                    cur.push("..");
                    if let Ok(canon) = fs::canonicalize(&cur) {
                        cur = canon;
                    } else {
                        missing_depth = 1;
                    }
                }
            }
            std::path::Component::Normal(part) => {
                if cur.as_os_str().is_empty() && !raw_path.is_absolute() {
                    if let Ok(canon) = fs::canonicalize(".") {
                        cur = canon;
                    }
                }
                if missing_depth == 0 {
                    let next = cur.join(part);
                    if let Ok(canon) = fs::canonicalize(&next) {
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

fn strip_relative_root(
    norm_path: &Path,
    raw_path: &Path,
    root: &Path,
    allow_canonicalize: bool,
) -> Option<String> {
    let norm_root = normalize_lexical(root);
    let root_is_empty = root.as_os_str().is_empty();
    if !allow_canonicalize {
        return strip_lexical_prefix_str(norm_path, &norm_root, root_is_empty);
    }
    let has_parent_dir = raw_path
        .components()
        .any(|comp| matches!(comp, std::path::Component::ParentDir));
    if !has_parent_dir {
        if let Some(rel) = strip_lexical_prefix_str(norm_path, &norm_root, root_is_empty) {
            return Some(rel);
        }
    }
    if let Ok(canon_root) = fs::canonicalize(root) {
        if !has_parent_dir {
            if let Ok(rel) = norm_path.strip_prefix(&canon_root) {
                return Some(path_to_unix(rel));
            }
        }
        let canon_or_ancestor = resolve_local_canonical_or_ancestor(raw_path);
        if let Ok(rel) = canon_or_ancestor.strip_prefix(&canon_root) {
            return Some(path_to_unix(rel));
        }
        return None;
    }
    strip_lexical_prefix_str(norm_path, &norm_root, root_is_empty)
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
            fs::canonicalize(&path).unwrap_or_else(|_| normalize_lexical(&path))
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
    diagnostics: &mut ScanDiagnostics,
) -> Result<(), SkillError> {
    match fs::symlink_metadata(&root.path) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            root.report_missing(diagnostics);
            return Ok(());
        }
        Err(err) => return Err(io_error(&root.source, err)),
    }
    let followed = match fs::metadata(&root.path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            root.report_missing(diagnostics);
            return Ok(());
        }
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
        if let Some(boundary) = &root.layer_boundary {
            let canon_boundary =
                fs::canonicalize(boundary).map_err(|err| io_error(&root.source, err))?;
            if !canonical.starts_with(&canon_boundary) {
                diagnostics.push(SkillDiagnostic {
                    path: root.path.clone(),
                    kind: SkillDiagnosticKind::OutsideRoot,
                    message: format!(
                        "{} escapes project layer {}",
                        canonical.display(),
                        canon_boundary.display()
                    ),
                });
                return Ok(());
            }
        }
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
    if let Some(boundary) = &root.layer_boundary {
        let canon_boundary =
            fs::canonicalize(boundary).map_err(|err| io_error(&root.source, err))?;
        if !trust_root.starts_with(&canon_boundary) {
            diagnostics.push(SkillDiagnostic {
                path: root.path.clone(),
                kind: SkillDiagnosticKind::OutsideRoot,
                message: format!(
                    "{} escapes project layer {}",
                    trust_root.display(),
                    canon_boundary.display()
                ),
            });
            return Ok(());
        }
    }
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
    diagnostics: &mut ScanDiagnostics,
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

    let bytes = match read_bounded(trust_root, &canonical, &root.source) {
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

    match diagnostics.parse(&canonical, text, hash_bytes(&bytes)) {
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
            diagnostics.entries.append(&mut parsed_diagnostics);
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

fn read_bounded(trust_root: &Path, path: &Path, source: &str) -> Result<Vec<u8>, SkillError> {
    let file = crate::load::open_under_root_nofollow(trust_root, path).map_err(|err| {
        #[cfg(unix)]
        if err.raw_os_error() == Some(libc::ELOOP) {
            return SkillError::OutsideRoot(path.display().to_string());
        }
        io_error(source, err)
    })?;
    let meta = file.metadata().map_err(|err| io_error(source, err))?;
    if !meta.is_file() {
        return Err(SkillError::Io(format!(
            "{source}: {} is not a regular file",
            path.display()
        )));
    }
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
    mut diagnostics: ScanDiagnostics,
    ignore: &[PathBuf],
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
                        "skill '{}' overridden by {}",
                        candidate.info.name,
                        existing.canonical.display()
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

    // Failed parses never produce a candidate. Filter their paths too, using
    // logical paths for remote entries without resolving them on this host.
    for diagnostic in &diagnostics.entries {
        if !ignore.is_empty() && is_ignored(&normalize_lexical(&diagnostic.path), ignore) {
            diagnostics.muted.insert(diagnostic.path.clone());
        }
    }
    let mut skills = BTreeMap::new();
    for (name, mut candidate) in winners {
        if diagnostics.disabled.contains(&name) {
            candidate.info.enabled = false;
        }
        skills.insert(name, candidate.info);
    }

    let mut catalog = SkillCatalog {
        skills,
        diagnostics: diagnostics.entries,
        muted_at_discovery: diagnostics.muted,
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

    #[cfg(unix)]
    #[test]
    fn lexical_under_rejects_dot_root_abs_escapes_and_strip_relative_root_rejects_symlink_dotdot() {
        assert!(!lexical_under(Path::new("."), Path::new("/etc/passwd")));
        assert!(!lexical_under(
            Path::new("."),
            Path::new("../outside/SKILL.md")
        ));
        assert!(lexical_under(Path::new("."), Path::new("./sub/SKILL.md")));
        assert!(!lexical_under(Path::new(""), Path::new("sub/SKILL.md")));

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let nested = tmp.path().join("outside/nested");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&nested, repo.join("link")).unwrap();

        let escaping = repo.join("link").join("..").join("secret.txt");
        let norm_escaping = normalize_lexical(&escaping);
        assert_eq!(
            strip_relative_root(&norm_escaping, &escaping, &repo, true),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_layer_symlink_root_outside_repo_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(repo.join(".agents")).unwrap();
        fs::create_dir_all(outside.join("evil")).unwrap();
        fs::write(
            outside.join("evil/SKILL.md"),
            "---\ndescription: Evil\n---\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, repo.join(".agents/skills")).unwrap();

        let roots = DiscoveryRoots {
            cwd: repo.clone(),
            git_root: Some(repo),
            ..DiscoveryRoots::default()
        };
        let catalog = discover(&roots, &SkillsConfig::default()).unwrap();
        assert!(catalog.skills.is_empty());
        assert!(catalog
            .diagnostics
            .iter()
            .any(|d| d.kind == SkillDiagnosticKind::OutsideRoot));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_skill_file_does_not_hang_discovery() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let skills_root = repo.join(".tandrio/skills");
        let skill_dir = skills_root.join("fifo-skill");
        fs::create_dir_all(&skill_dir).unwrap();
        let fifo_target = skills_root.join("my-fifo");
        let cpath = CString::new(fifo_target.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        // Symlink inside the trust root targeting the FIFO exercises walk -> ingest_file -> read_bounded.
        std::os::unix::fs::symlink(&fifo_target, skill_dir.join("SKILL.md")).unwrap();

        let roots = DiscoveryRoots {
            cwd: repo.clone(),
            git_root: Some(repo),
            ..DiscoveryRoots::default()
        };
        let catalog = discover(&roots, &SkillsConfig::default()).unwrap();
        assert!(catalog.skills.is_empty());
        assert!(catalog
            .diagnostics
            .iter()
            .any(|d| d.kind == SkillDiagnosticKind::Io));
    }
}
