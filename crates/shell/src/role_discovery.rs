//! Discover role files from local roots or an authorized discovery source.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
#[cfg(not(unix))]
use std::io::Read;
use std::path::{Path, PathBuf};

use agent::{
    ingest_role_bytes, AgentRole, RoleCatalog, RoleDiscoveryOutcome, RoleSource, RoleSourceKind,
    MAX_ROLE_FILE_BYTES,
};
use skills::{DiscoveryRoots, DiscoverySource, SkillSourceError};

const MAX_ROLES_PER_DIR: usize = 64;

fn canonicalize_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let normalized = protocol::workspace::normalize_lexically(path);
    let mut prefix = normalized.as_path();
    let mut suffix_parts = Vec::new();
    while !prefix.as_os_str().is_empty() {
        if let Ok(canon) = fs::canonicalize(prefix) {
            let mut out = canon;
            for part in suffix_parts.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = prefix.file_name() else {
            break;
        };
        suffix_parts.push(name.to_os_string());
        prefix = prefix.parent().unwrap_or_else(|| Path::new(""));
    }
    normalized
}

fn strip_prefix_flexible(path: &Path, base: &Path, remote: bool) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }
    let path_norm = protocol::workspace::normalize_lexically(path);
    let base_norm = protocol::workspace::normalize_lexically(base);
    if let Ok(rel) = path_norm.strip_prefix(&base_norm) {
        return Some(rel.to_path_buf());
    }
    if remote {
        return None;
    }
    let path_canon = canonicalize_or_ancestor(path);
    let base_canon = canonicalize_or_ancestor(base);
    path_canon
        .strip_prefix(&base_canon)
        .ok()
        .map(Path::to_path_buf)
}

/// Format a role source without resolving remote paths on the host.
fn format_role_source_location(
    kind: RoleSourceKind,
    path: &Path,
    roots: &DiscoveryRoots,
    remote: bool,
) -> String {
    match kind {
        RoleSourceKind::BuiltIn => "built-in".to_string(),
        RoleSourceKind::Config => {
            if path.as_os_str().is_empty() {
                "config.toml".to_string()
            } else {
                path.display().to_string()
            }
        }
        RoleSourceKind::Project => {
            if let Some(rel) = roots
                .git_root
                .as_deref()
                .and_then(|root| strip_prefix_flexible(path, root, remote))
                .or_else(|| strip_prefix_flexible(path, &roots.cwd, remote))
            {
                return rel.display().to_string();
            }
            path.display().to_string()
        }
        RoleSourceKind::User => {
            if let Some(home) = roots.home.as_deref() {
                if let Some(rel) = strip_prefix_flexible(path, home, remote) {
                    let rel_str = rel.display().to_string();
                    if rel_str.is_empty() {
                        return "~".to_string();
                    }
                    return format!("~/{rel_str}");
                }
            }
            path.display().to_string()
        }
        RoleSourceKind::Other => path.display().to_string(),
    }
}

/// Candidate agent-role directories with their [`RoleSourceKind`] ordered from lowest to highest precedence.
fn discover_agent_role_dirs_tagged(
    roots: &DiscoveryRoots,
    remote: bool,
) -> Vec<(RoleSourceKind, PathBuf)> {
    let mut dirs = Vec::new();
    if let Some(home) = &roots.home {
        dirs.push((RoleSourceKind::User, home.join(".agents").join("agents")));
    }
    if let Some(user_dir) = &roots.user_dir {
        dirs.push((RoleSourceKind::User, user_dir.join("agents")));
    }
    let mut layers = project_layers(&roots.cwd, roots.git_root.as_deref(), remote);
    layers.reverse();
    for layer in layers {
        dirs.push((
            RoleSourceKind::Project,
            layer.join(".agents").join("agents"),
        ));
        dirs.push((
            RoleSourceKind::Project,
            layer.join(".tandrio").join("agents"),
        ));
    }

    // Deduplicate while keeping the highest-precedence (last) occurrence of each path.
    let mut seen = BTreeSet::new();
    let mut deduped_rev = Vec::with_capacity(dirs.len());
    for (kind, dir) in dirs.into_iter().rev() {
        let key = if remote {
            protocol::workspace::normalize_lexically(&dir)
        } else {
            canonicalize_or_ancestor(&dir)
        };
        if seen.insert(key) {
            deduped_rev.push((kind, dir));
        }
    }
    deduped_rev.reverse();
    deduped_rev
}

/// Discover custom `.md` roles on the local filesystem and upsert them into `catalog`.
pub fn discover_custom_roles_local(
    roots: &DiscoveryRoots,
    catalog: &mut RoleCatalog,
) -> RoleDiscoveryOutcome {
    let mut outcome = RoleDiscoveryOutcome::default();
    for (kind, dir) in discover_agent_role_dirs_tagged(roots, false) {
        let trust_root = match fs::canonicalize(&dir) {
            Ok(root) => root,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                outcome.had_io_error = true;
                outcome.diagnostics.push(format!(
                    "{}: failed to resolve agent directory: {err}",
                    dir.display()
                ));
                continue;
            }
        };
        let entries = match fs::read_dir(&trust_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                outcome.had_io_error = true;
                outcome.diagnostics.push(format!(
                    "{}: failed to read agent directory: {err}",
                    dir.display()
                ));
                continue;
            }
        };
        let mut md_paths = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to inspect agent directory entry: {err}",
                        dir.display()
                    ));
                    continue;
                }
            };
            let path = entry.path();
            let is_md = path.extension().and_then(|ext| ext.to_str()) == Some("md");
            if !is_md {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) => {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to stat role file: {err}",
                        path.display()
                    ));
                    continue;
                }
            };
            if file_type.is_dir() || (file_type.is_symlink() && path.is_dir()) {
                continue;
            }
            md_paths.push(path);
        }
        md_paths.sort();
        if md_paths.len() > MAX_ROLES_PER_DIR {
            outcome.push_notice(format!(
                "{}: directory contains {} role files; capping at {MAX_ROLES_PER_DIR}",
                dir.display(),
                md_paths.len()
            ));
            md_paths.truncate(MAX_ROLES_PER_DIR);
        }
        for path in md_paths {
            let canonical = match fs::canonicalize(&path) {
                Ok(canon) => canon,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to resolve role file: {err}",
                        path.display()
                    ));
                    continue;
                }
            };
            if !canonical.starts_with(&trust_root) {
                outcome.warn_role_skip(
                    catalog,
                    &path,
                    &format!(
                        "role symlink escapes authorized directory {}",
                        dir.display()
                    ),
                );
                continue;
            }
            #[cfg(unix)]
            let bytes = match tools::read_regular_bounded_nofollow(
                &trust_root,
                &canonical,
                MAX_ROLE_FILE_BYTES,
            ) {
                Ok(tools::BoundedRegularRead::Bytes(bytes)) => bytes,
                Ok(tools::BoundedRegularRead::TooLarge { limit }) => {
                    outcome.warn_role_skip(
                        catalog,
                        &path,
                        &format!("role file exceeds {limit} bytes"),
                    );
                    continue;
                }
                Ok(tools::BoundedRegularRead::NotRegularFile) => {
                    outcome.warn_role_skip(catalog, &path, "role entry is not a regular file");
                    continue;
                }
                Ok(tools::BoundedRegularRead::NotUnderRoot) => {
                    outcome.warn_role_skip(
                        catalog,
                        &path,
                        &format!(
                            "role symlink escapes authorized directory {}",
                            dir.display()
                        ),
                    );
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to read role file: {err}",
                        path.display()
                    ));
                    continue;
                }
            };
            #[cfg(not(unix))]
            let bytes = {
                let meta = match fs::metadata(&canonical) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => {
                        outcome.had_io_error = true;
                        outcome.diagnostics.push(format!(
                            "{}: failed to inspect role file metadata: {err}",
                            path.display()
                        ));
                        continue;
                    }
                };
                if !meta.is_file() {
                    outcome.warn_role_skip(catalog, &path, "role entry is not a regular file");
                    continue;
                }
                let file = match fs::File::open(&canonical) {
                    Ok(file) => file,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => {
                        outcome.had_io_error = true;
                        outcome.diagnostics.push(format!(
                            "{}: failed to open role file: {err}",
                            path.display()
                        ));
                        continue;
                    }
                };
                let mut bytes = Vec::new();
                if let Err(err) = file
                    .take((MAX_ROLE_FILE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
                {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to read role file: {err}",
                        path.display()
                    ));
                    continue;
                }
                bytes
            };
            let source = RoleSource {
                kind,
                location: format_role_source_location(kind, &path, roots, false),
            };
            ingest_role_bytes(&path, &bytes, source, catalog, &mut outcome);
        }
    }
    outcome
}

/// Discover custom `.md` roles through a [`DiscoverySource`] (remote/authorized backend) and upsert them into `catalog`.
pub async fn discover_custom_roles_with(
    source: &dyn DiscoverySource,
    roots: &DiscoveryRoots,
    catalog: &mut RoleCatalog,
) -> Result<RoleDiscoveryOutcome, SkillSourceError> {
    let mut outcome = RoleDiscoveryOutcome::default();
    for (kind, dir) in discover_agent_role_dirs_tagged(roots, true) {
        let dir_norm = protocol::workspace::normalize_lexically(&dir);
        let listed = match source.list(dir.clone()).await {
            Ok(entries) => entries,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) if err.is_not_found() => continue,
            Err(err) => {
                outcome.had_io_error = true;
                outcome.diagnostics.push(format!(
                    "{}: failed to list agent directory: {}",
                    dir.display(),
                    err.message
                ));
                continue;
            }
        };
        let mut md_paths: Vec<PathBuf> = listed
            .into_iter()
            .filter(|entry| {
                !entry.is_dir
                    && entry.path.extension().and_then(|ext| ext.to_str()) == Some("md")
                    && protocol::workspace::normalize_lexically(&entry.path).starts_with(&dir_norm)
            })
            .map(|entry| entry.path)
            .collect();
        md_paths.sort();
        if md_paths.len() > MAX_ROLES_PER_DIR {
            outcome.push_notice(format!(
                "{}: directory contains {} role files; capping at {MAX_ROLES_PER_DIR}",
                dir.display(),
                md_paths.len()
            ));
            md_paths.truncate(MAX_ROLES_PER_DIR);
        }
        for path in md_paths {
            let bytes = match source.read(path.clone()).await {
                Ok(bytes) => bytes,
                Err(err) if err.is_cancelled() => return Err(err),
                Err(err) if err.is_not_found() => continue,
                Err(err) => {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to read role file: {}",
                        path.display(),
                        err.message
                    ));
                    continue;
                }
            };
            let source = RoleSource {
                kind,
                location: format_role_source_location(kind, &path, roots, true),
            };
            ingest_role_bytes(&path, &bytes, source, catalog, &mut outcome);
        }
    }
    Ok(outcome)
}

/// Discover all 6 layers of roles in precedence order:
/// `built-ins` < `config.toml` < `user ~/.agents/agents` < `user $TANDRIO_HOME/agents` <
/// `project .agents/agents` < `project .tandrio/agents`.
///
/// TOML built-in collisions return `Err` (failing startup), while invalid `.md` files emit
/// warnings naming the skipped path, role name, and fallback layer without failing startup.
pub fn discover_roles_with_precedence(
    toml_roles: &[AgentRole],
    roots: &DiscoveryRoots,
) -> Result<(RoleCatalog, RoleDiscoveryOutcome), String> {
    let mut catalog = RoleCatalog::builtin();
    for role in toml_roles {
        catalog.upsert_custom(role.clone())?;
    }
    let outcome = discover_custom_roles_local(roots, &mut catalog);
    Ok((catalog, outcome))
}

fn project_layers(cwd: &Path, git_root: Option<&Path>, remote: bool) -> Vec<PathBuf> {
    let normalize = |path: &Path| {
        if remote {
            protocol::workspace::normalize_lexically(path)
        } else {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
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

#[cfg(test)]
mod tests {
    use super::*;
    use skills::SkillSourceEntry;
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;

    #[derive(Default)]
    struct MemoryRoleSource {
        dirs: HashMap<PathBuf, Vec<SkillSourceEntry>>,
        files: HashMap<PathBuf, Vec<u8>>,
        list_errors: HashMap<PathBuf, SkillSourceError>,
        read_errors: HashMap<PathBuf, SkillSourceError>,
    }

    impl DiscoverySource for MemoryRoleSource {
        fn read(
            &self,
            path: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
            let res = if let Some(err) = self.read_errors.get(&path) {
                Err(err.clone())
            } else {
                self.files
                    .get(&path)
                    .cloned()
                    .ok_or_else(SkillSourceError::not_found)
            };
            Box::pin(async move { res })
        }

        fn list(
            &self,
            path: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>>
        {
            let res = if let Some(err) = self.list_errors.get(&path) {
                Err(err.clone())
            } else {
                self.dirs
                    .get(&path)
                    .cloned()
                    .ok_or_else(SkillSourceError::not_found)
            };
            Box::pin(async move { res })
        }
    }

    #[test]
    fn local_discovery_orders_six_layers_allows_md_builtin_overrides_and_warns_fallback_on_skip() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let user_dir = home.join(".tandrio");
        let repo = tmp.path().join("repo");
        let pkg = repo.join("crates").join("pkg");
        fs::create_dir_all(home.join(".agents").join("agents")).unwrap();
        fs::create_dir_all(user_dir.join("agents")).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join(".agents").join("agents")).unwrap();
        fs::create_dir_all(pkg.join(".tandrio").join("agents")).unwrap();

        fs::write(
            home.join(".agents").join("agents").join("custom.md"),
            "---\nname: custom\ndescription: from home\n---\nhome prompt",
        )
        .unwrap();
        fs::write(
            user_dir.join("agents").join("custom.md"),
            "---\nname: custom\ndescription: from user\n---\nuser prompt",
        )
        .unwrap();
        fs::write(
            repo.join(".agents").join("agents").join("custom.md"),
            "---\nname: custom\ndescription: from repo\n---\nrepo prompt",
        )
        .unwrap();
        fs::write(
            pkg.join(".tandrio").join("agents").join("custom.md"),
            "---\nname: custom\ndescription: from cwd tandrio\n---\ncwd prompt",
        )
        .unwrap();
        // Valid project .tandrio/agents/explorer.md overrides built-in explorer.
        fs::write(
            pkg.join(".tandrio").join("agents").join("explorer.md"),
            "---\nname: explorer\ndescription: project explorer override\ntools: [read_file]\n---\nfast scan",
        )
        .unwrap();
        // Invalid higher-layer default.md warns with path, role name, and fallback ("built-in") and skips.
        fs::write(
            pkg.join(".tandrio").join("agents").join("default.md"),
            "---\nname: default\ndescription: invalid\ntools: [unknown_tool_xyz]\n---\nbad",
        )
        .unwrap();

        let roots = DiscoveryRoots {
            cwd: pkg,
            git_root: Some(repo),
            user_dir: Some(user_dir),
            home: Some(home),
            config_dir: None,
        };
        let toml_custom = AgentRole {
            name: "custom".into(),
            description: "from toml".into(),
            ..Default::default()
        };
        let roles = [toml_custom];
        let (catalog, outcome) = discover_roles_with_precedence(&roles, &roots).unwrap();
        assert!(!outcome.had_io_error);
        assert_eq!(outcome.diagnostics.len(), 1, "{:?}", outcome.diagnostics);
        assert!(outcome.diagnostics[0].contains("default.md"));
        assert!(outcome.diagnostics[0].contains("default"));
        assert!(outcome.diagnostics[0].contains("built-in"));
        let custom = catalog.get("custom").unwrap();
        assert_eq!(custom.description, "from cwd tandrio");
        assert_eq!(custom.instructions, "cwd prompt");
        assert_eq!(
            catalog.get("explorer").unwrap().description,
            "project explorer override"
        );
        for (directory, expected) in [
            (roots.cwd.join(".tandrio/agents"), "from repo"),
            (
                roots.git_root.as_ref().unwrap().join(".agents/agents"),
                "from user",
            ),
            (roots.user_dir.as_ref().unwrap().join("agents"), "from home"),
            (
                roots.home.as_ref().unwrap().join(".agents/agents"),
                "from toml",
            ),
        ] {
            fs::remove_file(directory.join("custom.md")).unwrap();
            let (catalog, _) = discover_roles_with_precedence(&roles, &roots).unwrap();
            assert_eq!(catalog.get("custom").unwrap().description, expected);
        }
    }

    #[tokio::test]
    async fn remote_discovery_tracks_io_errors_and_reads_via_source() {
        let remote_cwd = PathBuf::from("/remote/repo");
        let md_dir = remote_cwd.join(".tandrio").join("agents");
        let failing_dir = remote_cwd.join(".agents").join("agents");
        let md_path = md_dir.join("remote_helper.md");
        let mut source = MemoryRoleSource {
            list_errors: HashMap::from([(
                failing_dir,
                SkillSourceError::new("remote list failure"),
            )]),
            ..Default::default()
        };
        source.dirs.insert(
            md_dir,
            vec![SkillSourceEntry {
                path: md_path.clone(),
                is_dir: false,
            }],
        );
        source.files.insert(
            md_path,
            b"---\nname: remote_helper\ndescription: Remote helper\nmax_turns: 4\n---\nRun remotely."
                .to_vec(),
        );
        let roots = DiscoveryRoots {
            cwd: remote_cwd,
            ..Default::default()
        };
        let mut catalog = RoleCatalog::builtin();
        let outcome = discover_custom_roles_with(&source, &roots, &mut catalog)
            .await
            .unwrap();
        assert!(outcome.had_io_error);
        assert_eq!(outcome.diagnostics.len(), 1);
        let helper = catalog.get("remote_helper").unwrap();
        assert_eq!(helper.description, "Remote helper");
        assert_eq!(helper.max_turns, Some(4));
        assert_eq!(
            catalog.source("remote_helper"),
            Some(&RoleSource {
                kind: RoleSourceKind::Project,
                location: ".tandrio/agents/remote_helper.md".into(),
            })
        );
    }

    #[tokio::test]
    async fn remote_role_discovery_distinguishes_cancelled_not_found_and_io() {
        let roots = DiscoveryRoots {
            cwd: PathBuf::from("/remote/repo"),
            ..Default::default()
        };
        let dir = roots.cwd.join(".tandrio/agents");
        let path = dir.join("helper.md");
        for during_list in [true, false] {
            for error in [
                SkillSourceError::cancelled(),
                SkillSourceError::not_found(),
                SkillSourceError::new("cancelled"),
            ] {
                let mut source = MemoryRoleSource::default();
                if during_list {
                    source.list_errors.insert(dir.clone(), error.clone());
                } else {
                    source.dirs.insert(
                        dir.clone(),
                        vec![SkillSourceEntry {
                            path: path.clone(),
                            is_dir: false,
                        }],
                    );
                    source.read_errors.insert(path.clone(), error.clone());
                }
                let result =
                    discover_custom_roles_with(&source, &roots, &mut RoleCatalog::builtin()).await;
                if error.is_cancelled() {
                    assert_eq!(result, Err(error));
                } else {
                    let outcome = result.unwrap();
                    assert_eq!(outcome.had_io_error, !error.is_not_found());
                    assert_eq!(
                        outcome.diagnostics.len(),
                        usize::from(!error.is_not_found())
                    );
                }
            }
        }
    }

    #[test]
    fn roles_md_validation_caps_symlink_escape_multiline_desc_and_bash_disallowed() {
        for bad in ["../evil", "root", "Upper", "has space", &"a".repeat(65)] {
            assert!(
                agent::validate_role_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".tandrio/agents");
        fs::create_dir_all(&dir).unwrap();

        // 1. Oversized file is diagnosed and skipped.
        let big_body = format!(
            "---\nname: too_big\ndescription: big\n---\n{}",
            "x".repeat(MAX_ROLE_FILE_BYTES + 32)
        );
        fs::write(dir.join("too_big.md"), big_body).unwrap();

        // 2. Multi-line description collapses to a single line and disallowed bash disables background bash.
        fs::write(
            dir.join("multiline.md"),
            "---\nname: multiline\ndescription: |\n  line one\n  line two\ndisallowed_tools:\n  - bash\n---\nbody",
        )
        .unwrap();

        // 3. Symlink escaping trust root is rejected.
        let outside_tmp = tempfile::tempdir().unwrap();
        let outside = outside_tmp.path().join("escaped.md");
        fs::write(
            &outside,
            "---\nname: escaped\ndescription: outside\n---\nescaped",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("escaped.md")).unwrap();

        let roots = DiscoveryRoots {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let mut catalog = RoleCatalog::builtin();
        let outcome = discover_custom_roles_local(&roots, &mut catalog);
        assert!(catalog.get("too_big").is_none());
        assert!(catalog.get("escaped").is_none());
        assert!(
            outcome
                .diagnostics
                .iter()
                .any(|d| d.contains("too_big.md") || d.contains("exceeds")),
            "{:?}",
            outcome.diagnostics
        );
        let role = catalog.get("multiline").unwrap();
        assert!(!role.description.contains('\n'));
        assert_eq!(role.description, "line one line two");
        assert!(!role.can_background_bash);

        // 4. Cap at MAX_ROLES_PER_DIR = 64 per directory.
        let cap_tmp = tempfile::tempdir().unwrap();
        let cap_dir = cap_tmp.path().join(".tandrio/agents");
        fs::create_dir_all(&cap_dir).unwrap();
        for i in 0..70 {
            fs::write(
                cap_dir.join(format!("role_{i:02}.md")),
                format!("---\nname: role_{i:02}\ndescription: r{i}\n---\nprompt {i}"),
            )
            .unwrap();
        }
        let cap_roots = DiscoveryRoots {
            cwd: cap_tmp.path().to_path_buf(),
            ..Default::default()
        };
        let mut cap_catalog = RoleCatalog::builtin();
        let cap_outcome = discover_custom_roles_local(&cap_roots, &mut cap_catalog);
        for i in 0..70 {
            assert_eq!(
                cap_catalog.get(&format!("role_{i:02}")).is_some(),
                i < 64,
                "role_{i:02}"
            );
        }
        assert!(
            cap_outcome.diagnostics.iter().any(|d| d.contains("64")),
            "{:?}",
            cap_outcome.diagnostics
        );
    }

    #[test]
    fn discover_custom_roles_local_rejects_reserved_root_bad_model_and_non_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".tandrio/agents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("root.md"),
            "---\nname: root\ndescription: reserved\n---\nbody",
        )
        .unwrap();
        fs::write(
            dir.join("bad_model.md"),
            "---\nname: bad_model\ndescription: ok\nmodel: \"gpt`evil`\"\n---\nbody",
        )
        .unwrap();
        fs::write(
            dir.join("long_model.md"),
            format!(
                "---\nname: long_model\ndescription: ok\nmodel: {}\n---\nbody",
                "a".repeat(300)
            ),
        )
        .unwrap();

        #[cfg(unix)]
        {
            let fifo = dir.join("pipe.md");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed: {status}");
        }

        let roots = DiscoveryRoots {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let mut catalog = RoleCatalog::builtin();
        let outcome = discover_custom_roles_local(&roots, &mut catalog);
        assert!(catalog.get("root").is_none());
        assert!(catalog.get("bad_model").is_none());
        assert!(catalog.get("long_model").is_none());
        assert!(catalog.get("pipe").is_none());
        assert!(!outcome.diagnostics.is_empty());
    }

    #[test]
    fn oversized_local_role_override_reports_effective_fallback_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".tandrio/agents");
        fs::create_dir_all(&dir).unwrap();
        let fallback_dir = tmp.path().join(".agents/agents");
        fs::create_dir_all(&fallback_dir).unwrap();
        let fallback_path = fallback_dir.join("default.md");
        fs::write(
            &fallback_path,
            "---\nname: default\ndescription: Lower-priority role\n---\nFallback",
        )
        .unwrap();

        let header = "---\nname: default\ndescription: oversized override\n---\n";
        let body = "a".repeat(64 * 1024 + 1 - header.len());
        fs::write(dir.join("default.md"), format!("{header}{body}")).unwrap();

        let roots = DiscoveryRoots {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (catalog, outcome) = discover_roles_with_precedence(&[], &roots).unwrap();
        let fallback_notice = "falling back to .agents/agents/default.md";
        assert!(!outcome.had_io_error);
        assert!(
            outcome.user_notices.iter().any(|n| {
                n.contains("default.md")
                    && n.contains("role file exceeds 65536 bytes")
                    && n.contains(fallback_notice)
            }),
            "expected oversized default.md notice to name fallback layer: {:?}",
            outcome.user_notices
        );
        assert_eq!(catalog.get("default").unwrap().instructions, "Fallback");
    }

    #[test]
    fn oversized_local_role_override_reports_builtin_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".tandrio/agents");
        fs::create_dir_all(&dir).unwrap();

        let body = "a".repeat(MAX_ROLE_FILE_BYTES + 128);
        let default_path = dir.join("default.md");
        fs::write(
            &default_path,
            format!("---\nname: default\ndescription: oversized override\n---\n{body}"),
        )
        .unwrap();

        let roots = DiscoveryRoots {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (catalog, outcome) = discover_roles_with_precedence(&[], &roots).unwrap();
        assert!(
            outcome.user_notices.iter().any(|n| {
                n.contains("default.md")
                    && n.contains("default")
                    && n.contains(&MAX_ROLE_FILE_BYTES.to_string())
                    && n.contains("falling back to built-in")
            }),
            "expected oversized default.md notice to name fallback layer: {:?}",
            outcome.user_notices
        );
        assert_eq!(
            catalog.get("default"),
            RoleCatalog::builtin().get("default")
        );
    }

    #[test]
    fn tagged_dirs_keep_highest_precedence_kind_when_home_equals_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let home_ws = tmp.path().join("same");
        fs::create_dir_all(home_ws.join(".agents").join("agents")).unwrap();
        fs::create_dir_all(home_ws.join(".tandrio").join("agents")).unwrap();

        let roots = DiscoveryRoots {
            cwd: home_ws.clone(),
            git_root: None,
            user_dir: Some(home_ws.join(".tandrio")),
            home: Some(home_ws.clone()),
            config_dir: None,
        };

        let tagged = discover_agent_role_dirs_tagged(&roots, false);
        assert_eq!(
            tagged.len(),
            2,
            "expected deduplicated project dirs: {tagged:?}"
        );
        assert!(
            tagged
                .iter()
                .all(|(kind, _)| *kind == RoleSourceKind::Project),
            "expected all deduplicated dirs to keep Project precedence: {tagged:?}"
        );

        let canon_agents = fs::canonicalize(home_ws.join(".agents").join("agents")).unwrap();
        let canon_tandrio = fs::canonicalize(home_ws.join(".tandrio").join("agents")).unwrap();
        let dir_keys: Vec<PathBuf> = tagged
            .iter()
            .map(|(_, d)| fs::canonicalize(d).unwrap())
            .collect();
        assert_eq!(dir_keys, vec![canon_agents, canon_tandrio]);

        // Even when directories do not exist yet and paths go through a symlink (e.g. uncanonicalized tempdir on macOS),
        // home == cwd must still deduplicate to Project.
        let uncanon_only = tmp.path().join("uncanon_same");
        fs::create_dir_all(&uncanon_only).unwrap();
        let uncanon_roots = DiscoveryRoots {
            cwd: uncanon_only.clone(),
            git_root: None,
            user_dir: Some(uncanon_only.join(".tandrio")),
            home: Some(uncanon_only.clone()),
            config_dir: None,
        };
        let uncanon_tagged = discover_agent_role_dirs_tagged(&uncanon_roots, false);
        assert_eq!(
            uncanon_tagged.len(),
            2,
            "expected deduplicated dirs even before creation: {uncanon_tagged:?}"
        );
        assert!(
            uncanon_tagged
                .iter()
                .all(|(kind, _)| *kind == RoleSourceKind::Project),
            "expected Project kind when home == cwd: {uncanon_tagged:?}"
        );

        // Role discovered in home_ws/.agents/agents must be tagged Project with relative location.
        fs::write(
            home_ws.join(".agents").join("agents").join("shared.md"),
            "---\nname: shared\ndescription: shared role\n---\nprompt",
        )
        .unwrap();
        let mut catalog = RoleCatalog::builtin();
        let outcome = discover_custom_roles_local(&roots, &mut catalog);
        assert!(!outcome.had_io_error);
        assert_eq!(
            catalog.source("shared"),
            Some(&RoleSource {
                kind: RoleSourceKind::Project,
                location: ".agents/agents/shared.md".to_string(),
            })
        );
    }
}
