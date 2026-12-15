use std::io;
use std::path::{Component, Path, PathBuf};

use protocol::WorkspaceIdentity;

use crate::backends::PathIdentity;
use crate::paths::{canonicalize_nearest_existing, logical_workspace_path, normalize_lexically};
use crate::registry::ToolOrigin;
use crate::rules::ToolAccess;

const MAX_SYMLINK_HOPS: usize = 16;

pub const AUTO_SAFE_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "get_task_output",
    "kill_task",
    "load_skill",
    "todo_write",
    "ask_user",
    "tool_search",
    "list_agents",
    "wait_agent",
    "interrupt_agent",
];

pub fn is_auto_safe_tool(name: &str) -> bool {
    AUTO_SAFE_TOOLS.contains(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifiedEditTarget<'a> {
    Local(&'a Path),
    Remote(&'a PathIdentity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastPathEscalation {
    ProtectedPath {
        requested: PathBuf,
        resolved: PathBuf,
        rule: &'static str,
    },
    OutsideWorkspace {
        requested: PathBuf,
        resolved: PathBuf,
    },
    UnverifiableTarget {
        requested: PathBuf,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastPathOutcome {
    Allow,
    NotApplicable,
    Escalate(FastPathEscalation),
}

pub fn is_auto_protected_write_path(
    path: &Path,
    tandrio_home: Option<&Path>,
    extra_protected_roots: &[PathBuf],
) -> Option<&'static str> {
    let tandrio_home_roots = build_local_protected_roots(tandrio_home.into_iter());
    let extra_roots =
        build_local_protected_roots(extra_protected_roots.iter().map(PathBuf::as_path));

    let normalized = normalize_lexically(path);
    let parent_realpath_leaf = parent_realpath_plus_leaf(path);
    let canon_nearest = canonicalize_nearest_existing(path).ok();
    let symlink_resolved = resolve_local_target(path).ok();

    let candidates: [&Path; 5] = [
        path,
        &normalized,
        parent_realpath_leaf.as_deref().unwrap_or(path),
        canon_nearest.as_deref().unwrap_or(path),
        symlink_resolved.as_deref().unwrap_or(path),
    ];

    for candidate in candidates {
        if let Some(rule) = match_protected_candidate(
            candidate,
            &tandrio_home_roots,
            &extra_roots,
            cfg!(any(target_os = "macos", windows)),
        ) {
            return Some(rule);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_workspace_edit_fast_path(
    origin: &ToolOrigin,
    tool_name: &str,
    accesses: &[ToolAccess],
    verified_target: Option<VerifiedEditTarget<'_>>,
    cwd: &Path,
    repo_root: Option<&Path>,
    tandrio_home: Option<&Path>,
    extra_protected_roots: &[PathBuf],
    workspace: Option<&WorkspaceIdentity>,
    remote: bool,
) -> FastPathOutcome {
    if *origin != ToolOrigin::Builtin || !matches!(tool_name, "write_file" | "edit_file") {
        return FastPathOutcome::NotApplicable;
    }

    let edit_paths: Vec<&PathBuf> = accesses
        .iter()
        .filter_map(|access| match access {
            ToolAccess::Edit(path) => Some(path),
            _ => None,
        })
        .collect();
    if edit_paths.is_empty() {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: PathBuf::new(),
            reason: "missing edit access path".to_string(),
        });
    }
    if edit_paths.len() > 1 {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: edit_paths[0].clone(),
            reason: "multiple edit access paths cannot use fast path".to_string(),
        });
    }
    let requested = edit_paths[0];
    if requested.as_os_str().is_empty() {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: requested.clone(),
            reason: "empty edit access path".to_string(),
        });
    }

    let Some(target) = verified_target else {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: requested.clone(),
            reason: "missing verified edit target".to_string(),
        });
    };

    match (remote, target) {
        (false, VerifiedEditTarget::Local(verified_path)) => evaluate_local_fast_path(
            requested,
            verified_path,
            cwd,
            repo_root,
            tandrio_home,
            extra_protected_roots,
        ),
        (true, VerifiedEditTarget::Remote(identity)) => evaluate_remote_fast_path(
            requested,
            identity,
            cwd,
            repo_root,
            tandrio_home,
            extra_protected_roots,
            workspace,
        ),
        (true, VerifiedEditTarget::Local(_)) => {
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.clone(),
                reason: "remote edit requires remote PathIdentity".to_string(),
            })
        }
        (false, VerifiedEditTarget::Remote(_)) => {
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.clone(),
                reason: "local edit requires local verified target".to_string(),
            })
        }
    }
}

fn evaluate_local_fast_path(
    requested: &Path,
    verified_path: &Path,
    cwd: &Path,
    repo_root: Option<&Path>,
    tandrio_home: Option<&Path>,
    extra_protected_roots: &[PathBuf],
) -> FastPathOutcome {
    if requested.as_os_str().is_empty() || verified_path.as_os_str().is_empty() {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: requested.to_path_buf(),
            reason: "empty edit target path".to_string(),
        });
    }
    let abs_requested = absolutize(cwd, requested);
    let abs_verified = absolutize(cwd, verified_path);

    if path_has_symlink_before_parent_dir(&abs_requested)
        || path_has_symlink_before_parent_dir(&abs_verified)
    {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: requested.to_path_buf(),
            reason: "symlinked parent directory before '..' cannot use fast path".to_string(),
        });
    }

    let resolved_requested = match resolve_local_target(&abs_requested) {
        Ok(path) => path,
        Err(reason) => {
            return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.to_path_buf(),
                reason,
            });
        }
    };
    let resolved_verified = match resolve_local_target(&abs_verified) {
        Ok(path) => path,
        Err(reason) => {
            return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.to_path_buf(),
                reason,
            });
        }
    };

    let canon_cwd = match resolve_local_target(cwd) {
        Ok(path) => path,
        Err(reason) => {
            return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.to_path_buf(),
                reason: format!("failed to resolve cwd: {reason}"),
            });
        }
    };
    let canon_repo_root = repo_root.and_then(|root| resolve_local_target(root).ok());

    let in_repo_or_cwd = |candidate: &Path| {
        candidate.starts_with(&canon_cwd)
            || canon_repo_root
                .as_ref()
                .is_some_and(|root| candidate.starts_with(root))
    };

    if !in_repo_or_cwd(&resolved_requested) {
        return FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace {
            requested: requested.to_path_buf(),
            resolved: resolved_requested,
        });
    }
    if !in_repo_or_cwd(&resolved_verified) {
        return FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace {
            requested: requested.to_path_buf(),
            resolved: resolved_verified,
        });
    }

    if let Some(rule) =
        is_auto_protected_write_path(&abs_requested, tandrio_home, extra_protected_roots)
    {
        return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
            requested: requested.to_path_buf(),
            resolved: resolved_requested,
            rule,
        });
    }
    if let Some(rule) =
        is_auto_protected_write_path(&abs_verified, tandrio_home, extra_protected_roots)
    {
        return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
            requested: requested.to_path_buf(),
            resolved: resolved_verified,
            rule,
        });
    }

    FastPathOutcome::Allow
}

fn evaluate_remote_fast_path(
    requested: &Path,
    identity: &PathIdentity,
    cwd: &Path,
    repo_root: Option<&Path>,
    tandrio_home: Option<&Path>,
    extra_protected_roots: &[PathBuf],
    workspace: Option<&WorkspaceIdentity>,
) -> FastPathOutcome {
    if identity.logical_path.as_os_str().is_empty()
        || !identity.logical_path.is_absolute()
        || identity.verified.trim().is_empty()
    {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: requested.to_path_buf(),
            reason: "remote PathIdentity is missing verified logical path".to_string(),
        });
    }

    if let Some(ws) = workspace {
        if !ws.namespace().is_empty() && identity.namespace != ws.namespace() {
            return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.to_path_buf(),
                reason: "remote PathIdentity namespace mismatch".to_string(),
            });
        }
    }

    let logical_requested = logical_workspace_path(cwd, requested);
    let logical_identity = normalize_lexically(&identity.logical_path);
    let verified_path = Path::new(&identity.verified);

    let local_namespace =
        workspace.is_none_or(|ws| matches!(ws.namespace(), "" | "native" | "local"));

    let tandrio_home_roots = if local_namespace {
        build_local_protected_roots(tandrio_home.into_iter())
    } else {
        build_lexical_protected_roots(tandrio_home.into_iter())
    };
    let extra_roots = if local_namespace {
        build_local_protected_roots(extra_protected_roots.iter().map(PathBuf::as_path))
    } else {
        build_lexical_protected_roots(extra_protected_roots.iter().map(PathBuf::as_path))
    };

    let remote_protected_ignore_case = true;
    let primary_root = workspace
        .and_then(|ws| ws.roots().first())
        .map(PathBuf::as_path)
        .unwrap_or(cwd);
    let mut allowed_roots = vec![normalize_lexically(primary_root)];
    if let Some(repo) = repo_root {
        let normalized_repo = normalize_lexically(repo);
        if !allowed_roots.contains(&normalized_repo) {
            allowed_roots.push(normalized_repo);
        }
    }

    let within_roots =
        |candidate: &Path| allowed_roots.iter().any(|root| candidate.starts_with(root));

    if !within_roots(&logical_requested) || !within_roots(&logical_identity) {
        return FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace {
            requested: requested.to_path_buf(),
            resolved: logical_identity,
        });
    }
    if verified_path.is_absolute() {
        let normalized_verified = normalize_lexically(verified_path);
        if !within_roots(&normalized_verified) {
            return FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace {
                requested: requested.to_path_buf(),
                resolved: normalized_verified,
            });
        }
    } else if let Some(rel) = parse_native_pinned_relative(&identity.verified) {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel.contains('\\')
            || rel_path
                .components()
                .any(|comp| matches!(comp, Component::ParentDir))
        {
            return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.to_path_buf(),
                reason: "invalid relative path inside pinned identity".to_string(),
            });
        }
        let matches_logical = allowed_roots.iter().any(|root| {
            logical_identity
                .strip_prefix(root)
                .ok()
                .is_some_and(|stripped| stripped == rel_path)
        });
        if !matches_logical {
            return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
                requested: requested.to_path_buf(),
                reason: "pinned identity relative path does not match logical target".to_string(),
            });
        }
        if let Some(rule) = match_protected_candidate(
            rel_path,
            &tandrio_home_roots,
            &extra_roots,
            remote_protected_ignore_case,
        ) {
            return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                requested: requested.to_path_buf(),
                resolved: logical_identity,
                rule,
            });
        }
    } else if verified_path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
        || identity.verified.contains('/')
        || identity.verified.contains('\\')
    {
        return FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget {
            requested: requested.to_path_buf(),
            reason: "remote verified target must not be a relative path".to_string(),
        });
    }

    for (candidate, resolved) in [
        (requested, &logical_identity),
        (logical_requested.as_path(), &logical_identity),
        (identity.logical_path.as_path(), &logical_identity),
        (logical_identity.as_path(), &logical_identity),
    ] {
        if let Some(rule) = match_protected_candidate(
            candidate,
            &tandrio_home_roots,
            &extra_roots,
            remote_protected_ignore_case,
        ) {
            return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                requested: requested.to_path_buf(),
                resolved: resolved.clone(),
                rule,
            });
        }
        if local_namespace {
            if let Some(rule) =
                is_auto_protected_write_path(candidate, tandrio_home, extra_protected_roots)
            {
                let resolved_local =
                    resolve_local_target(candidate).unwrap_or_else(|_| resolved.clone());
                return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                    requested: requested.to_path_buf(),
                    resolved: resolved_local,
                    rule,
                });
            }
        }
    }

    if let Some(rule) = match_protected_candidate(
        verified_path,
        &tandrio_home_roots,
        &extra_roots,
        remote_protected_ignore_case,
    ) {
        let resolved = if verified_path.is_absolute() {
            normalize_lexically(verified_path)
        } else {
            logical_identity.clone()
        };
        return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
            requested: requested.to_path_buf(),
            resolved,
            rule,
        });
    }
    if local_namespace && verified_path.is_absolute() {
        if let Some(rule) =
            is_auto_protected_write_path(verified_path, tandrio_home, extra_protected_roots)
        {
            let resolved_local = resolve_local_target(verified_path)
                .unwrap_or_else(|_| normalize_lexically(verified_path));
            return FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                requested: requested.to_path_buf(),
                resolved: resolved_local,
                rule,
            });
        }
    }

    FastPathOutcome::Allow
}

fn parse_native_pinned_relative(verified: &str) -> Option<&str> {
    let rest = verified.strip_prefix("native:")?;
    let (dev, rest) = rest.split_once(':')?;
    let (ino, rel) = rest.split_once(':')?;
    if dev.is_empty()
        || ino.is_empty()
        || !dev.bytes().all(|b| b.is_ascii_digit())
        || !ino.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(rel)
}

fn path_has_symlink_before_parent_dir(path: &Path) -> bool {
    let comps: Vec<Component<'_>> = path.components().collect();
    let Some(last_parent_idx) = comps
        .iter()
        .rposition(|comp| matches!(comp, Component::ParentDir))
    else {
        return false;
    };
    let mut prefix = PathBuf::new();
    for comp in &comps[..last_parent_idx] {
        match comp {
            Component::ParentDir => {
                prefix.pop();
            }
            Component::CurDir => {}
            other => {
                prefix.push(other.as_os_str());
                match std::fs::symlink_metadata(&prefix) {
                    Ok(meta) if meta.file_type().is_symlink() => return true,
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return true,
                }
            }
        }
    }
    false
}

fn absolutize(cwd: &Path, path: &Path) -> PathBuf {
    if path == Path::new(".") {
        cwd.to_path_buf()
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn build_lexical_protected_roots<'a>(roots: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        out.push(root.to_path_buf());
        let norm = normalize_lexically(root);
        if norm != root {
            out.push(norm);
        }
    }
    out
}

fn build_local_protected_roots<'a>(roots: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let mut out = build_lexical_protected_roots(roots);
    let len = out.len();
    for idx in 0..len {
        if let Ok(resolved) = resolve_local_target(&out[idx]) {
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
    }
    out
}

fn parent_realpath_plus_leaf(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let leaf = path.file_name()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    let resolved_parent = resolve_local_target(parent).ok()?;
    Some(resolved_parent.join(leaf))
}

/// Resolve a local workspace path across symlink hops and dangling leaf symlinks.
pub fn resolve_local_target(path: &Path) -> Result<PathBuf, String> {
    if path_has_symlink_before_parent_dir(path) {
        return Err("symlinked parent directory before '..'".to_string());
    }
    let mut current = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalize_lexically(path)
    };

    for _ in 0..MAX_SYMLINK_HOPS {
        match canonicalize_nearest_existing(&current) {
            Ok(resolved) => return Ok(resolved),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // Handle dangling symlinks along `current` by inspecting the nearest
                // existing ancestor with `symlink_metadata`.
                match step_dangling_symlink(&current) {
                    Ok(Some(next)) => current = next,
                    Ok(None) => return Err(err.to_string()),
                    Err(link_err) => return Err(link_err),
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    Err(format!(
        "symlink resolution exceeded {MAX_SYMLINK_HOPS} hops for {}",
        path.display()
    ))
}

fn step_dangling_symlink(path: &Path) -> Result<Option<PathBuf>, String> {
    let mut rest = Vec::new();
    let mut cursor = path.to_path_buf();

    loop {
        match cursor.symlink_metadata() {
            Ok(meta) => {
                if !meta.file_type().is_symlink() {
                    return Ok(None);
                }
                let target = std::fs::read_link(&cursor).map_err(|e| e.to_string())?;
                let joined = if target.is_absolute() {
                    target
                } else if let Some(parent) = cursor.parent() {
                    let base = canonicalize_nearest_existing(parent)
                        .unwrap_or_else(|_| parent.to_path_buf());
                    base.join(target)
                } else {
                    target
                };
                if path_has_symlink_before_parent_dir(&joined) {
                    return Err("symlink target contains symlink before '..'".to_string());
                }
                let mut next = normalize_lexically(&joined);
                for part in rest.iter().rev() {
                    next.push(part);
                }
                return Ok(Some(next));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name() else {
                    return Ok(None);
                };
                rest.push(name.to_os_string());
                match cursor.parent() {
                    Some(parent) if parent.as_os_str() != cursor.as_os_str() => {
                        cursor = parent.to_path_buf();
                    }
                    _ => return Ok(None),
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn path_starts_with_ci(path: &Path, root: &Path, ignore_case: bool) -> bool {
    if !ignore_case {
        return path.starts_with(root);
    }
    let mut path_comps = path.components();
    for root_comp in root.components() {
        let Some(path_comp) = path_comps.next() else {
            return false;
        };
        let same = match (path_comp, root_comp) {
            (Component::Normal(a), Component::Normal(b)) => match (a.to_str(), b.to_str()) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => a == b,
            },
            (a, b) => a == b,
        };
        if !same {
            return false;
        }
    }
    true
}

fn match_protected_candidate(
    candidate: &Path,
    tandrio_home_roots: &[PathBuf],
    extra_roots: &[PathBuf],
    ignore_case: bool,
) -> Option<&'static str> {
    let normalized = normalize_lexically(candidate);
    for path in [candidate, normalized.as_path()] {
        if tandrio_home_roots
            .iter()
            .any(|root| path_starts_with_ci(path, root, ignore_case))
        {
            return Some("$TANDRIO_HOME");
        }
        if extra_roots
            .iter()
            .any(|root| path_starts_with_ci(path, root, ignore_case))
        {
            return Some("protected_skill_root");
        }
        if let Some(rule) = match_path_patterns(path, ignore_case) {
            return Some(rule);
        }
    }
    None
}

fn match_path_patterns(path: &Path, ignore_case: bool) -> Option<&'static str> {
    let components: Vec<&str> = path
        .components()
        .filter_map(|comp| match comp {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();

    for component in &components {
        if component_eq(component, ".git", ignore_case) {
            return Some(".git");
        }
        if component_eq(component, ".husky", ignore_case) {
            return Some(".husky");
        }
        if component_eq(component, ".tandrio", ignore_case) {
            return Some(".tandrio");
        }
    }

    for pair in components.windows(2) {
        if component_eq(pair[0], ".github", ignore_case)
            && component_eq(pair[1], "workflows", ignore_case)
        {
            return Some(".github/workflows");
        }
        if component_eq(pair[0], ".agents", ignore_case)
            && component_eq(pair[1], "skills", ignore_case)
        {
            return Some(".agents/skills");
        }
        if component_eq(pair[0], ".agents", ignore_case)
            && component_eq(pair[1], "agents", ignore_case)
        {
            return Some(".agents/agents");
        }
    }

    let file_name = path.file_name().and_then(|os| os.to_str())?;
    if component_eq(file_name, "package.json", ignore_case) {
        return Some("package.json");
    }
    if component_eq(file_name, ".npmrc", ignore_case) {
        return Some(".npmrc");
    }
    if component_eq(file_name, "Makefile", ignore_case)
        || component_eq(file_name, "makefile", ignore_case)
    {
        return Some("Makefile");
    }
    if component_eq(file_name, "GNUmakefile", ignore_case) {
        return Some("GNUmakefile");
    }
    if component_eq(file_name, "Justfile", ignore_case)
        || component_eq(file_name, "justfile", ignore_case)
    {
        return Some("Justfile");
    }
    if component_eq(file_name, ".justfile", ignore_case) {
        return Some(".justfile");
    }
    if component_eq(file_name, "Taskfile.yml", ignore_case)
        || component_eq(file_name, "taskfile.yml", ignore_case)
    {
        return Some("Taskfile.yml");
    }
    if component_eq(file_name, "Taskfile.yaml", ignore_case)
        || component_eq(file_name, "taskfile.yaml", ignore_case)
    {
        return Some("Taskfile.yaml");
    }
    if component_eq(file_name, "AGENTS.md", ignore_case) {
        return Some("AGENTS.md");
    }
    if component_eq(file_name, ".mcp.json", ignore_case) {
        return Some(".mcp.json");
    }

    None
}

fn component_eq(actual: &str, expected: &str, ignore_case: bool) -> bool {
    if ignore_case {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}
