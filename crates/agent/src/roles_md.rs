use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use protocol::ThinkingLevel;
use serde_yaml_ng::{Mapping, Value};
use skills::{DiscoveryRoots, DiscoverySource, SkillSourceError};
use tools::{strip_matching_quotes, strip_mcp_prefix};

use crate::config::PromptMode;
use crate::roles::{AgentRole, RoleCatalog};

pub const MAX_ROLE_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleDiscoveryOutcome {
    pub diagnostics: Vec<String>,
    pub user_notices: Vec<String>,
    pub had_io_error: bool,
}

/// Normalize a role's optional model token (`"inherit"` or blank -> `None`).
pub fn normalize_role_model(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Normalize a role tool entry by trimming matching quotes and stripping a leading `mcp__` prefix.
pub fn normalize_role_tool_name(raw: &str) -> Result<String, String> {
    let trimmed = strip_matching_quotes(raw.trim()).trim();
    if trimmed.is_empty() {
        return Err("role tool name must not be empty".to_string());
    }
    Ok(strip_mcp_prefix(trimmed).unwrap_or(trimmed).to_string())
}

/// Parse a markdown role file (`---` YAML frontmatter + prompt body) into an [`AgentRole`].
pub fn parse_agent_role_markdown(path: &Path, text: &str) -> Result<AgentRole, String> {
    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let (frontmatter, body) = split_frontmatter(&normalized)?;
    let mapping = match frontmatter {
        Some(yaml) => parse_mapping(path, &yaml)?,
        None => Mapping::new(),
    };

    let explicit_name = optional_string_aliases(&mapping, &["name"])?;
    let name = match explicit_name {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(format!("{}: role name must not be empty", path.display()));
            }
            if trimmed != raw {
                return Err(format!(
                    "{}: role name '{}' must not have leading or trailing whitespace",
                    path.display(),
                    raw
                ));
            }
            raw
        }
        None => path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .filter(|stem| !stem.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("{}: cannot determine role name from path", path.display()))?,
    };

    let description = optional_string_aliases(&mapping, &["description"])?.unwrap_or_default();
    let body_trimmed = body.trim();
    let instructions = if !body_trimmed.is_empty() {
        body_trimmed.to_string()
    } else {
        optional_string_aliases(&mapping, &["instructions"])?.unwrap_or_default()
    };

    let allowed_tools = optional_tool_list(
        &mapping,
        &["allowed_tools", "allowed-tools", "allowedTools", "tools"],
    )?;
    let disallowed_tools = optional_tool_list(
        &mapping,
        &["disallowed_tools", "disallowed-tools", "disallowedTools"],
    )?
    .unwrap_or_default()
    .into_iter()
    .collect::<BTreeSet<_>>();

    let default_model = normalize_role_model(
        optional_string_aliases(
            &mapping,
            &["default_model", "default-model", "defaultModel", "model"],
        )?
        .as_deref(),
    );

    let default_reasoning_effort = match optional_string_aliases(
        &mapping,
        &[
            "default_reasoning_effort",
            "default-reasoning-effort",
            "defaultReasoningEffort",
            "reasoning_effort",
            "reasoning-effort",
            "effort",
        ],
    )? {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                let parsed = ThinkingLevel::parse(trimmed).ok_or_else(|| {
                    format!(
                        "{}: role '{name}' has invalid default_reasoning_effort '{raw}'",
                        path.display()
                    )
                })?;
                Some(parsed)
            }
        }
        None => None,
    };

    let can_delegate =
        optional_bool_aliases(&mapping, &["can_delegate", "can-delegate", "canDelegate"])?
            .unwrap_or(false);
    let can_background_bash = optional_bool_aliases(
        &mapping,
        &[
            "can_background_bash",
            "can-background-bash",
            "canBackgroundBash",
        ],
    )?
    .unwrap_or_else(|| {
        allowed_tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|tool| tool == "bash"))
    });

    let max_turns = optional_u32_aliases(&mapping, &["max_turns", "max-turns", "maxTurns"])?;
    let prompt_mode =
        match optional_string_aliases(&mapping, &["prompt_mode", "prompt-mode", "promptMode"])? {
            Some(raw) => {
                let trimmed = raw.trim().to_ascii_lowercase();
                match trimmed.as_str() {
                    "extend" => Some(PromptMode::Extend),
                    "full" => Some(PromptMode::Full),
                    _ => {
                        return Err(format!(
                            "{}: role '{name}' has invalid prompt_mode '{raw}'",
                            path.display()
                        ));
                    }
                }
            }
            None => None,
        };

    // Lenient fallback for `color` (accept any YAML value without failing role loading).
    let _color = mapping_get_aliases(&mapping, &["color"]);

    Ok(AgentRole {
        name,
        description,
        instructions,
        allowed_tools,
        disallowed_tools,
        default_model,
        default_reasoning_effort,
        can_delegate,
        can_background_bash,
        max_turns,
        prompt_mode,
    })
}

/// Candidate agent-role directories ordered from lowest to highest precedence.
pub fn discover_agent_role_dirs(roots: &DiscoveryRoots, remote: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = &roots.home {
        dirs.push(home.join(".agents").join("agents"));
    }
    if let Some(user_dir) = &roots.user_dir {
        dirs.push(user_dir.join("agents"));
    }
    let mut layers = project_layers(&roots.cwd, roots.git_root.as_deref(), remote);
    layers.reverse();
    for layer in layers {
        dirs.push(layer.join(".agents").join("agents"));
        dirs.push(layer.join(".tandrio").join("agents"));
    }

    // Deduplicate while keeping the highest-precedence (last) occurrence of each path.
    let mut seen = BTreeSet::new();
    let mut deduped_rev = Vec::with_capacity(dirs.len());
    for dir in dirs.into_iter().rev() {
        let key = if remote {
            protocol::workspace::normalize_lexically(&dir)
        } else {
            fs::canonicalize(&dir)
                .unwrap_or_else(|_| protocol::workspace::normalize_lexically(&dir))
        };
        if seen.insert(key) {
            deduped_rev.push(dir);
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
    for dir in discover_agent_role_dirs(roots, false) {
        let entries = match fs::read_dir(&dir) {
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
        for path in md_paths {
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    outcome.had_io_error = true;
                    outcome.diagnostics.push(format!(
                        "{}: failed to read role file: {err}",
                        path.display()
                    ));
                    continue;
                }
            };
            ingest_role_bytes(&path, &bytes, catalog, &mut outcome);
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
    for dir in discover_agent_role_dirs(roots, true) {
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
            ingest_role_bytes(&path, &bytes, catalog, &mut outcome);
        }
    }
    Ok(outcome)
}

fn push_role_notice(outcome: &mut RoleDiscoveryOutcome, message: String) {
    outcome.diagnostics.push(message.clone());
    outcome.user_notices.push(message);
}

fn ingest_role_bytes(
    path: &Path,
    bytes: &[u8],
    catalog: &mut RoleCatalog,
    outcome: &mut RoleDiscoveryOutcome,
) {
    if bytes.len() > MAX_ROLE_FILE_BYTES {
        push_role_notice(
            outcome,
            format!(
                "{}: role file exceeds {MAX_ROLE_FILE_BYTES} bytes",
                path.display()
            ),
        );
        return;
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            push_role_notice(
                outcome,
                format!("{}: role file is not valid UTF-8", path.display()),
            );
            return;
        }
    };
    match parse_agent_role_markdown(path, text) {
        Ok(role) => {
            if let Err(err) = catalog.upsert_custom(role) {
                push_role_notice(outcome, format!("{}: {err}", path.display()));
            }
        }
        Err(err) => push_role_notice(outcome, err),
    }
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

fn split_frontmatter(text: &str) -> Result<(Option<String>, String), String> {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return Ok((None, String::new()));
    };
    if first.trim() != "---" {
        return Ok((None, text.to_string()));
    }
    let mut yaml = String::new();
    let mut closed = false;
    for line in &mut lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    if !closed {
        return Err("unclosed YAML frontmatter".to_string());
    }
    let body: Vec<&str> = lines.collect();
    Ok((Some(yaml), body.join("\n")))
}

fn parse_mapping(path: &Path, yaml: &str) -> Result<Mapping, String> {
    if yaml.trim().is_empty() {
        return Ok(Mapping::new());
    }
    let value: Value = serde_yaml_ng::from_str(yaml)
        .map_err(|err| format!("{}: invalid YAML frontmatter: {err}", path.display()))?;
    match value {
        Value::Mapping(mapping) => Ok(mapping),
        Value::Null => Ok(Mapping::new()),
        _ => Err(format!(
            "{}: frontmatter must be a YAML mapping",
            path.display()
        )),
    }
}

fn mapping_get_aliases<'a, 'b>(
    mapping: &'a Mapping,
    aliases: &[&'b str],
) -> Option<(&'b str, &'a Value)> {
    for &key in aliases {
        if let Some(value) = mapping.get(Value::String(key.to_string())) {
            return Some((key, value));
        }
    }
    None
}

fn optional_string_aliases(mapping: &Mapping, aliases: &[&str]) -> Result<Option<String>, String> {
    match mapping_get_aliases(mapping, aliases) {
        None | Some((_, Value::Null)) => Ok(None),
        Some((_, Value::String(value))) => Ok(Some(value.clone())),
        Some((key, _)) => Err(format!("field '{key}' must be a string")),
    }
}

fn optional_bool_aliases(mapping: &Mapping, aliases: &[&str]) -> Result<Option<bool>, String> {
    match mapping_get_aliases(mapping, aliases) {
        None | Some((_, Value::Null)) => Ok(None),
        Some((_, Value::Bool(value))) => Ok(Some(*value)),
        Some((key, _)) => Err(format!("field '{key}' must be a boolean")),
    }
}

fn optional_u32_aliases(mapping: &Mapping, aliases: &[&str]) -> Result<Option<u32>, String> {
    match mapping_get_aliases(mapping, aliases) {
        None | Some((_, Value::Null)) => Ok(None),
        Some((key, Value::Number(num))) => {
            let Some(value) = num.as_u64() else {
                return Err(format!("field '{key}' must be a non-negative integer"));
            };
            u32::try_from(value)
                .map(Some)
                .map_err(|_| format!("field '{key}' overflows u32"))
        }
        Some((key, _)) => Err(format!("field '{key}' must be a non-negative integer")),
    }
}

fn optional_tool_list(mapping: &Mapping, aliases: &[&str]) -> Result<Option<Vec<String>>, String> {
    match mapping_get_aliases(mapping, aliases) {
        None | Some((_, Value::Null)) => Ok(None),
        Some((key, Value::Sequence(items))) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(raw) = item.as_str() else {
                    return Err(format!("field '{key}' entries must be strings"));
                };
                out.push(normalize_role_tool_name(raw)?);
            }
            Ok(Some(out))
        }
        Some((_, Value::String(raw))) => {
            let mut out = Vec::new();
            if raw.trim().is_empty() {
                return Ok(Some(out));
            }
            for part in raw.split(',') {
                out.push(normalize_role_tool_name(part)?);
            }
            Ok(Some(out))
        }
        Some((key, _)) => Err(format!(
            "field '{key}' must be a list or comma-separated string"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skills::SkillSourceEntry;
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;

    struct MemoryRoleSource {
        dirs: HashMap<PathBuf, Vec<SkillSourceEntry>>,
        files: HashMap<PathBuf, Vec<u8>>,
        fail_dirs: BTreeSet<PathBuf>,
    }

    impl DiscoverySource for MemoryRoleSource {
        fn read(
            &self,
            path: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
            let res = self
                .files
                .get(&path)
                .cloned()
                .ok_or_else(SkillSourceError::not_found);
            Box::pin(async move { res })
        }

        fn list(
            &self,
            path: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>>
        {
            let res = if self.fail_dirs.contains(&path) {
                Err(SkillSourceError::new("remote list failure"))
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
    fn parse_markdown_supports_aliases_mcp_prefix_inherit_lenient_color_and_body() {
        let md = "---\n\
            name: reviewer\n\
            description: Audits changes\n\
            tools:\n  - read_file\n  - mcp__github__get_issue\n\
            disallowed-tools: bash, mcp__fs__rm\n\
            model: inherit\n\
            effort: high\n\
            max-turns: 7\n\
            prompt-mode: full\n\
            color: electric-octarine\n\
            ---\n\
            Focus strictly on correctness.\n";
        let role = parse_agent_role_markdown(Path::new("/tmp/reviewer.md"), md).unwrap();
        assert_eq!(role.name, "reviewer");
        assert_eq!(role.description, "Audits changes");
        assert_eq!(role.instructions, "Focus strictly on correctness.");
        assert_eq!(
            role.allowed_tools,
            Some(vec![
                "read_file".to_string(),
                "github__get_issue".to_string()
            ])
        );
        assert_eq!(
            role.disallowed_tools,
            BTreeSet::from(["bash".to_string(), "fs__rm".to_string()])
        );
        assert_eq!(role.default_model, None);
        assert_eq!(role.default_reasoning_effort, Some(ThinkingLevel::High));
        assert!(!role.can_delegate);
        assert!(!role.can_background_bash);
        assert_eq!(role.max_turns, Some(7));
        assert_eq!(role.prompt_mode, Some(PromptMode::Full));
    }

    #[test]
    fn upsert_custom_rejects_builtin_override() {
        let mut catalog = RoleCatalog::builtin();
        for builtin in ["default", "explorer", "worker"] {
            let err = catalog
                .upsert_custom(AgentRole {
                    name: builtin.to_string(),
                    description: "hijack".to_string(),
                    ..Default::default()
                })
                .unwrap_err();
            assert!(err.contains("built-in"), "unexpected error: {err}");
        }
    }

    #[test]
    fn local_discovery_orders_home_user_and_project_layers_and_skips_builtin_overrides() {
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
            "---\ndescription: from home\n---\nhome prompt",
        )
        .unwrap();
        fs::write(
            user_dir.join("agents").join("custom.md"),
            "---\ndescription: from user\n---\nuser prompt",
        )
        .unwrap();
        fs::write(
            repo.join(".agents").join("agents").join("custom.md"),
            "---\ndescription: from repo\n---\nrepo prompt",
        )
        .unwrap();
        fs::write(
            pkg.join(".tandrio").join("agents").join("custom.md"),
            "---\ndescription: from cwd tandrio\n---\ncwd prompt",
        )
        .unwrap();
        fs::write(
            pkg.join(".tandrio").join("agents").join("explorer.md"),
            "---\ndescription: override builtin\n---\nignored",
        )
        .unwrap();

        let roots = DiscoveryRoots {
            cwd: pkg,
            git_root: Some(repo),
            user_dir: Some(user_dir),
            home: Some(home),
            config_dir: None,
        };
        let mut catalog = RoleCatalog::builtin();
        let outcome = discover_custom_roles_local(&roots, &mut catalog);
        assert!(!outcome.had_io_error);
        assert_eq!(outcome.diagnostics.len(), 1);
        assert!(outcome.diagnostics[0].contains("built-in"));
        let custom = catalog.get("custom").unwrap();
        assert_eq!(custom.description, "from cwd tandrio");
        assert_eq!(custom.instructions, "cwd prompt");
        assert_eq!(
            catalog.get("explorer").unwrap().description,
            "Read-only codebase exploration agent."
        );
    }

    #[tokio::test]
    async fn remote_discovery_tracks_io_errors_and_reads_via_source() {
        let remote_cwd = PathBuf::from("/remote/repo");
        let md_dir = remote_cwd.join(".tandrio").join("agents");
        let failing_dir = remote_cwd.join(".agents").join("agents");
        let md_path = md_dir.join("remote_helper.md");
        let mut source = MemoryRoleSource {
            dirs: HashMap::new(),
            files: HashMap::new(),
            fail_dirs: BTreeSet::from([failing_dir]),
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
            b"---\ndescription: Remote helper\nmax_turns: 4\n---\nRun remotely.".to_vec(),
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
    }
}
