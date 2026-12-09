use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
#[cfg(not(unix))]
use std::io::Read;
use std::path::{Path, PathBuf};

use protocol::ThinkingLevel;
use serde::de::{
    self, DeserializeSeed, EnumAccess, IgnoredAny, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};
use skills::{DiscoveryRoots, DiscoverySource, SkillSourceError};
use tools::{strip_matching_quotes, strip_mcp_prefix, ForkTurns};

use crate::config::PromptMode;
use crate::roles::{AgentRole, RoleCatalog, RoleOutputSchema, RoleSource, RoleSourceKind};

pub const KNOWN_BUILTIN_TOOL_NAMES: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "write_file",
    "edit_file",
    "bash",
    "get_task_output",
    "kill_task",
    "todo_write",
    "load_skill",
    "ask_user",
    "tool_search",
    "tool_call",
    "spawn_agent",
    "send_agent_message",
    "interrupt_agent",
    "list_agents",
    "wait_agent",
    "read_mcp_resource",
];

pub const MAX_ROLE_FILE_BYTES: usize = 64 * 1024;
pub const MAX_ROLES_PER_DIR: usize = 64;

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
    let frontmatter = frontmatter.ok_or_else(|| {
        format!(
            "{}: role file must include YAML frontmatter with required 'name' and 'description'",
            path.display()
        )
    })?;
    let mapping = parse_mapping(path, &frontmatter)?;

    let raw_name = optional_string_aliases(&mapping, &["name"])?.ok_or_else(|| {
        format!(
            "{}: missing required frontmatter field 'name'",
            path.display()
        )
    })?;
    let trimmed_name = raw_name.trim();
    if trimmed_name.is_empty() {
        return Err(format!("{}: role name must not be empty", path.display()));
    }
    if trimmed_name != raw_name {
        return Err(format!(
            "{}: role name '{}' must not have leading or trailing whitespace",
            path.display(),
            raw_name
        ));
    }
    let name = raw_name;
    crate::roles::validate_role_name(&name).map_err(|err| format!("{}: {err}", path.display()))?;
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if stem != name {
            return Err(format!(
                "{}: role name '{name}' must match filename stem '{stem}'",
                path.display()
            ));
        }
    }

    let raw_description =
        optional_string_aliases(&mapping, &["description"])?.ok_or_else(|| {
            format!(
                "{}: role '{name}' is missing required frontmatter field 'description'",
                path.display()
            )
        })?;
    let description = crate::roles::sanitize_role_description(&raw_description);
    if description.is_empty() {
        return Err(format!(
            "{}: role '{name}' description must not be empty",
            path.display()
        ));
    }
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

    let default_model = match optional_string_aliases(
        &mapping,
        &["default_model", "default-model", "defaultModel", "model"],
    )? {
        Some(raw) => crate::roles::validate_role_model(&raw)
            .map_err(|err| format!("{}: role '{name}': {err}", path.display()))?,
        None => None,
    };

    let default_reasoning_effort = match optional_string_aliases(
        &mapping,
        &[
            "thinking-level",
            "thinking_level",
            "thinkingLevel",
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
                        "{}: role '{name}' has invalid thinking-level / default_reasoning_effort '{raw}'",
                        path.display()
                    )
                })?;
                Some(parsed)
            }
        }
        None => None,
    };

    let fork_turns = match optional_string_aliases(
        &mapping,
        &["fork_turns", "fork-turns", "forkTurns"],
    )? {
        Some(raw) => {
            let trimmed = raw.trim().to_ascii_lowercase();
            match trimmed.as_str() {
                "all" => Some(ForkTurns::All),
                "none" => Some(ForkTurns::None),
                _ => {
                    return Err(format!(
                        "{}: role '{name}' has invalid fork_turns '{raw}'; expected 'all' or 'none'",
                        path.display()
                    ));
                }
            }
        }
        None => None,
    };

    let output = parse_output_schema(path, &name, &mapping, &frontmatter)?;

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
        !disallowed_tools.contains("bash")
            && allowed_tools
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

    Ok(AgentRole {
        name,
        description,
        instructions,
        allowed_tools,
        disallowed_tools,
        default_model,
        default_reasoning_effort,
        fork_turns,
        output,
        can_delegate,
        can_background_bash,
        max_turns,
        prompt_mode,
    })
}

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

fn strip_prefix_flexible(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }
    let path_norm = protocol::workspace::normalize_lexically(path);
    let base_norm = protocol::workspace::normalize_lexically(base);
    if let Ok(rel) = path_norm.strip_prefix(&base_norm) {
        return Some(rel.to_path_buf());
    }
    let path_canon = canonicalize_or_ancestor(path);
    let base_canon = canonicalize_or_ancestor(base);
    path_canon
        .strip_prefix(&base_canon)
        .ok()
        .map(Path::to_path_buf)
}

/// Format a role source path into a concise display location based on its [`RoleSourceKind`].
pub fn format_role_source_location(
    kind: RoleSourceKind,
    path: &Path,
    roots: &DiscoveryRoots,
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
                .and_then(|root| strip_prefix_flexible(path, root))
                .or_else(|| strip_prefix_flexible(path, &roots.cwd))
            {
                return rel.display().to_string();
            }
            path.display().to_string()
        }
        RoleSourceKind::User => {
            if let Some(home) = roots.home.as_deref() {
                if let Some(rel) = strip_prefix_flexible(path, home) {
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
pub fn discover_agent_role_dirs_tagged(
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

/// Candidate agent-role directories ordered from lowest to highest precedence.
pub fn discover_agent_role_dirs(roots: &DiscoveryRoots, remote: bool) -> Vec<PathBuf> {
    discover_agent_role_dirs_tagged(roots, remote)
        .into_iter()
        .map(|(_, dir)| dir)
        .collect()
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
            push_role_notice(
                &mut outcome,
                format!(
                    "{}: directory contains {} role files; capping at {MAX_ROLES_PER_DIR}",
                    dir.display(),
                    md_paths.len()
                ),
            );
            md_paths.truncate(MAX_ROLES_PER_DIR);
        }
        for path in md_paths {
            let stem_name = candidate_role_name_from_path(&path);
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
                warn_role_skip(
                    &mut outcome,
                    catalog,
                    &path,
                    &stem_name,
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
                    warn_role_skip(
                        &mut outcome,
                        catalog,
                        &path,
                        &stem_name,
                        &format!("role file exceeds {limit} bytes"),
                    );
                    continue;
                }
                Ok(tools::BoundedRegularRead::NotRegularFile) => {
                    warn_role_skip(
                        &mut outcome,
                        catalog,
                        &path,
                        &stem_name,
                        "role entry is not a regular file",
                    );
                    continue;
                }
                Ok(tools::BoundedRegularRead::NotUnderRoot) => {
                    warn_role_skip(
                        &mut outcome,
                        catalog,
                        &path,
                        &stem_name,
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
                    warn_role_skip(
                        &mut outcome,
                        catalog,
                        &path,
                        &stem_name,
                        "role entry is not a regular file",
                    );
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
            ingest_role_bytes(kind, &path, &bytes, roots, catalog, &mut outcome);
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
            push_role_notice(
                &mut outcome,
                format!(
                    "{}: directory contains {} role files; capping at {MAX_ROLES_PER_DIR}",
                    dir.display(),
                    md_paths.len()
                ),
            );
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
            ingest_role_bytes(kind, &path, &bytes, roots, catalog, &mut outcome);
        }
    }
    Ok(outcome)
}

fn push_role_notice(outcome: &mut RoleDiscoveryOutcome, message: String) {
    outcome.diagnostics.push(message.clone());
    outcome.user_notices.push(message);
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

fn candidate_role_name_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("<unknown>")
        .to_string()
}

fn warn_role_skip(
    outcome: &mut RoleDiscoveryOutcome,
    catalog: &RoleCatalog,
    path: &Path,
    role_name: &str,
    reason: &str,
) {
    let fallback = catalog
        .source_label(role_name)
        .unwrap_or("none (no fallback role loaded)");
    push_role_notice(
        outcome,
        format!(
            "{}: skipping role '{}' ({reason}); falling back to {}",
            path.display(),
            role_name,
            fallback
        ),
    );
}

fn ingest_role_bytes(
    kind: RoleSourceKind,
    path: &Path,
    bytes: &[u8],
    roots: &DiscoveryRoots,
    catalog: &mut RoleCatalog,
    outcome: &mut RoleDiscoveryOutcome,
) {
    let stem_name = candidate_role_name_from_path(path);
    if bytes.len() > MAX_ROLE_FILE_BYTES {
        warn_role_skip(
            outcome,
            catalog,
            path,
            &stem_name,
            &format!("role file exceeds {MAX_ROLE_FILE_BYTES} bytes"),
        );
        return;
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            warn_role_skip(outcome, catalog, path, &stem_name, "not valid UTF-8");
            return;
        }
    };
    match parse_agent_role_markdown(path, text) {
        Ok(role) => {
            let role_name = role.name.clone();
            let source = RoleSource {
                kind,
                location: format_role_source_location(kind, path, roots),
            };
            if let Err(err) = catalog.upsert_md_override_with_source(role, source) {
                warn_role_skip(outcome, catalog, path, &role_name, &err);
            }
        }
        Err(err) => {
            warn_role_skip(outcome, catalog, path, &stem_name, &err);
        }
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

fn validate_known_tool_entry(tool: String) -> Result<String, String> {
    if KNOWN_BUILTIN_TOOL_NAMES.contains(&tool.as_str())
        || tools::is_valid_mcp_qualified_tool_name(&tool)
    {
        Ok(tool)
    } else if tool.contains("__") {
        Err(format!("invalid MCP qualified tool name '{tool}'"))
    } else {
        Err(format!("unknown built-in tool '{tool}'"))
    }
}

fn parse_output_schema(
    path: &Path,
    role_name: &str,
    mapping: &Mapping,
    frontmatter: &str,
) -> Result<Option<RoleOutputSchema>, String> {
    let Some((key, raw_value)) = mapping_get_aliases(mapping, &["output"]) else {
        return Ok(None);
    };
    if matches!(raw_value, Value::Null) {
        return Ok(None);
    }
    serde::Deserializer::deserialize_map(
        serde_yaml_ng::Deserializer::from_str(frontmatter),
        OutputSchemaField {
            key,
            shape: raw_value,
        },
    )
    .map_err(|err| err.to_string())
    .and_then(RoleOutputSchema::from_json)
    .map(Some)
    .map_err(|err| {
        format!(
            "{}: role '{role_name}' field '{key}': {err}",
            path.display()
        )
    })
}

/// The regular YAML parse determines each value's type. Read numeric scalars
/// as text on this pass so Schema constraints keep their original precision.
struct OutputSchemaField<'a> {
    key: &'a str,
    shape: &'a Value,
}

impl<'de> Visitor<'de> for OutputSchemaField<'_> {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("role frontmatter containing an output schema")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut output = None;
        while let Some(key) = map.next_key::<Value>()? {
            if key.as_str() == Some(self.key) {
                output = Some(map.next_value_seed(YamlSchema(self.shape))?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        output.ok_or_else(|| de::Error::missing_field("output"))
    }
}

struct YamlSchema<'a>(&'a Value);

impl<'de> DeserializeSeed<'de> for YamlSchema<'_> {
    type Value = serde_json::Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
        match self.0 {
            Value::Number(n) if n.is_f64() => {
                let raw = String::deserialize(decoder)?;
                crate::roles::schema_decimal(&raw)
                    .map(serde_json::Value::Number)
                    .map_err(|_| de::Error::custom("invalid JSON Schema number"))
            }
            Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => {
                decoder.deserialize_any(self)
            }
            value => {
                IgnoredAny::deserialize(decoder)?;
                serde_json::to_value(value).map_err(de::Error::custom)
            }
        }
    }
}

impl<'de> Visitor<'de> for YamlSchema<'_> {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a YAML schema mapping, sequence, or tagged value")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let Value::Sequence(shape) = self.0 else {
            return Err(de::Error::custom("expected a schema sequence"));
        };
        let mut values = Vec::with_capacity(shape.len());
        for item in shape {
            let value = seq
                .next_element_seed(YamlSchema(item))?
                .ok_or_else(|| de::Error::custom("incomplete schema sequence"))?;
            values.push(value);
        }
        Ok(serde_json::Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Value::Mapping(shape) = self.0 else {
            return Err(de::Error::custom("expected a schema mapping"));
        };
        let mut values = serde_json::Map::new();
        // Mapping iteration preserves YAML source order, including keys reached by aliases.
        for (key_shape, value_shape) in shape {
            let key = map
                .next_key_seed(YamlSchema(key_shape))?
                .ok_or_else(|| de::Error::custom("incomplete schema mapping"))?;
            let name = match key {
                serde_json::Value::String(key) => key,
                serde_json::Value::Number(key) => key.to_string(),
                serde_json::Value::Bool(key) => key.to_string(),
                _ => return Err(de::Error::custom("invalid JSON Schema key")),
            };
            values.insert(name, map.next_value_seed(YamlSchema(value_shape))?);
        }
        Ok(serde_json::Value::Object(values))
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        let Value::Tagged(tagged) = self.0 else {
            return Err(de::Error::custom("expected a tagged schema value"));
        };
        let (_, variant) = data.variant::<String>()?;
        let value = variant.newtype_variant_seed(YamlSchema(&tagged.value))?;
        let mut object = serde_json::Map::new();
        object.insert(tagged.tag.to_string(), value);
        Ok(serde_json::Value::Object(object))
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
                out.push(validate_known_tool_entry(normalize_role_tool_name(raw)?)?);
            }
            Ok(Some(out))
        }
        Some((_, Value::String(raw))) => {
            let mut out = Vec::new();
            if raw.trim().is_empty() {
                return Ok(Some(out));
            }
            for part in raw.split(',') {
                out.push(validate_known_tool_entry(normalize_role_tool_name(part)?)?);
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

    #[test]
    fn regression_role_markdown_null_output_is_optional() {
        for output in ["output:", "output: null", "output: ~"] {
            let text = format!("---\nname: sample\ndescription: Sample\n{output}\n---\nRun.");
            let role = parse_agent_role_markdown(Path::new("sample.md"), &text).unwrap();
            assert!(role.output.is_none());
        }
    }

    #[test]
    fn regression_role_markdown_preserves_schema_numbers() {
        let text = "---\nname: sample\ndescription: Sample\noutput:\n  type: object\n  properties:\n    score: { minimum: &bound +01.0000000000000001 }\n    alias: { minimum: *bound }\n    unit: { const: '.5' }\n---\nRun.";
        let role = parse_agent_role_markdown(Path::new("sample.md"), text).unwrap();
        let schema = role.output.unwrap();
        for name in ["score", "alias"] {
            assert!(
                crate::validate_role_output_json(&schema, &format!(r#"{{"{name}":1}}"#)).is_err()
            );
            assert!(crate::validate_role_output_json(
                &schema,
                &format!(r#"{{"{name}":1.0000000000000001}}"#)
            )
            .is_ok());
        }
        assert!(crate::validate_role_output_json(&schema, r#"{"unit":".5"}"#).is_ok());
    }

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
    fn parse_markdown_supports_aliases_mcp_prefix_inherit_lenient_color_thinking_fork_output_and_body(
    ) {
        let md = "---\n\
            name: reviewer\n\
            description: Audits changes\n\
            tools:\n  - read_file\n  - mcp__github__get_issue\n\
            disallowed-tools: bash, mcp__fs__rm\n\
            model: inherit\n\
            thinking-level: xhigh\n\
            fork_turns: none\n\
            output:\n  type: object\n  properties:\n    verdict: {type: string, enum: [pass, fail]}\n\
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
        assert_eq!(role.default_reasoning_effort, Some(ThinkingLevel::Xhigh));
        assert_eq!(role.fork_turns, Some(ForkTurns::None));
        let schema = serde_json::to_value(role.output.as_ref().expect("output schema")).unwrap();
        assert_eq!(
            schema["properties"]["verdict"]["enum"],
            serde_json::json!(["pass", "fail"])
        );
        assert!(!role.can_delegate);
        assert!(!role.can_background_bash);
        assert_eq!(role.max_turns, Some(7));
        assert_eq!(role.prompt_mode, Some(PromptMode::Full));
    }

    #[test]
    fn role_output_applies_standard_schema_to_final_json() {
        let md = r#"---
name: custom
description: Reports findings
output:
  type: object
  required: [findings]
  additionalProperties: true
  properties:
    findings:
      type: array
      items:
        $ref: '#/$defs/finding'
  $defs:
    finding:
      type: object
      additionalProperties: false
      required: [priority]
      properties:
        priority: {type: integer, minimum: 0, maximum: 3}
---
Report findings.
"#;
        let role = parse_agent_role_markdown(Path::new("/tmp/custom.md"), md).unwrap();
        let schema = role.output.as_ref().unwrap();
        let validate = |text| crate::validate_role_output_json(schema, text);
        assert!(validate(r#"{"findings":[{"priority":1}],"extra":true}"#).is_ok());
        assert!(validate(r#"{"findings":[{"priority":4}]}"#).is_err());
        assert!(validate(r#"{"findings":[{"priority":1,"extra":true}]}"#).is_err());
        assert!(validate(r#"{"findings":[{}]}"#).is_err());
        assert!(validate("{}").is_err());
        assert!(validate("```json\n{}\n```")
            .unwrap_err()
            .contains("not valid JSON"));
    }

    #[test]
    fn parse_markdown_requires_name_matching_stem_description_and_valid_tools() {
        assert!(parse_agent_role_markdown(
            Path::new("/tmp/custom.md"),
            "---\ndescription: missing name\n---\nbody"
        )
        .is_err());
        assert!(parse_agent_role_markdown(
            Path::new("/tmp/custom.md"),
            "---\nname: other\ndescription: stem mismatch\n---\nbody"
        )
        .is_err());
        assert!(parse_agent_role_markdown(
            Path::new("/tmp/custom.md"),
            "---\nname: custom\ndescription: \"   \"\n---\nbody"
        )
        .is_err());
        assert!(parse_agent_role_markdown(
            Path::new("/tmp/custom.md"),
            "---\nname: custom\ndescription: bad tool\ntools: [nonexistent_builtin]\n---\nbody"
        )
        .is_err());
    }

    #[test]
    fn role_output_accepts_annotation_only_json_schemas() {
        let path = Path::new("/tmp/custom.md");
        for schema in [
            "{title: string}",
            "{description: Any JSON value is acceptable}",
            "{examples: [pass, fail]}",
            "{deprecated: true}",
            "{$comment: An annotation}",
        ] {
            let md = format!("---\nname: custom\ndescription: Report\noutput: {schema}\n---\n");
            let role = parse_agent_role_markdown(path, &md).unwrap();
            let schema = role.output.as_ref().unwrap();
            assert!(crate::validate_role_output_json(schema, "null").is_ok());
            assert!(crate::validate_role_output_json(schema, "plain text").is_err());
        }
    }

    #[test]
    fn parse_markdown_rejects_invalid_or_shorthand_output_schemas() {
        for output in ["{verdict: pass | fail}", "{type: unknown}", r#""null""#] {
            let md = format!("---\nname: custom\ndescription: Review\noutput: {output}\n---\nbody");
            let err = parse_agent_role_markdown(Path::new("/tmp/custom.md"), &md).unwrap_err();
            assert!(err.contains("field 'output'"), "{err}");
        }
    }

    #[test]
    fn upsert_custom_rejects_builtin_override() {
        let mut catalog = RoleCatalog::builtin();
        for builtin in ["default", "explorer", "reviewer"] {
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
            name: "toml_only".into(),
            description: "from toml".into(),
            ..Default::default()
        };
        let (catalog, outcome) = discover_roles_with_precedence(&[toml_custom], &roots).unwrap();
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
        assert!(catalog.get("toml_only").is_some());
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
    }

    #[test]
    fn roles_md_validation_caps_symlink_escape_multiline_desc_and_bash_disallowed() {
        for bad in ["../evil", "root", "Upper", "has space", &"a".repeat(65)] {
            assert!(
                crate::roles::validate_role_name(bad).is_err(),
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
        let outside = tmp.path().join("outside.md");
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
        let loaded = (0..70)
            .filter(|i| cap_catalog.get(&format!("role_{i:02}")).is_some())
            .count();
        assert_eq!(loaded, MAX_ROLES_PER_DIR);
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
    fn mcp_tool_validation_rejects_malformed_names_and_warns_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".tandrio/agents");
        fs::create_dir_all(&dir).unwrap();

        let long_mcp = format!("srv__{}", "x".repeat(65));
        for (idx, bad_tool) in [
            "srv__",
            "__tool",
            "a__b__c",
            "srv__bad space",
            long_mcp.as_str(),
        ]
        .iter()
        .enumerate()
        {
            let fname = format!("bad_mcp_{idx}");
            let content =
                format!("---\nname: {fname}\ndescription: bad\ntools: [\"{bad_tool}\"]\n---\n");
            let err =
                parse_agent_role_markdown(&dir.join(format!("{fname}.md")), &content).unwrap_err();
            assert!(
                err.contains("invalid MCP qualified tool name")
                    || err.contains("unknown built-in tool"),
                "expected rejection for {bad_tool:?}: {err}"
            );
        }

        // Valid unconnected MCP qualified name (both `mcp__` and direct `server__tool`) passes.
        let valid = "---\nname: good_mcp\ndescription: ok\ntools: [mcp__github__list_prs, docs__search]\n---\nbody";
        let role = parse_agent_role_markdown(&dir.join("good_mcp.md"), valid).unwrap();
        assert_eq!(
            role.allowed_tools,
            Some(vec![
                "github__list_prs".to_string(),
                "docs__search".to_string(),
            ])
        );

        // Higher-layer invalid `explorer.md` (`tools: [srv__]`) warn-skips with path, role name, and fallback layer.
        fs::write(
            dir.join("explorer.md"),
            "---\nname: explorer\ndescription: broken override\ntools: [srv__]\n---\nbad\n",
        )
        .unwrap();
        let roots = DiscoveryRoots {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (catalog, outcome) = discover_roles_with_precedence(&[], &roots).unwrap();
        assert!(
            outcome.diagnostics.iter().any(|d| {
                d.contains("explorer.md") && d.contains("explorer") && d.contains("built-in")
            }),
            "{:?}",
            outcome.diagnostics
        );
        assert_eq!(
            catalog.get("explorer"),
            RoleCatalog::builtin().get("explorer")
        );
    }

    #[test]
    fn oversized_local_role_override_reports_effective_fallback_layer() {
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
