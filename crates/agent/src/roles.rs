use std::collections::{BTreeMap, BTreeSet};

use protocol::ThinkingLevel;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use tools::AGENT_COORDINATION_TOOLS;
use tools::{ToolScope, WaitBounds};

use crate::config::PromptMode;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentRole {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub disallowed_tools: BTreeSet<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_reasoning_effort: Option<ThinkingLevel>,
    #[serde(default)]
    pub can_delegate: bool,
    #[serde(default)]
    pub can_background_bash: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_mode: Option<PromptMode>,
}

impl AgentRole {
    /// Effective [`ToolScope`] implied by `allowed_tools`, `disallowed_tools`, `can_delegate`, and `can_background_bash`.
    pub fn tool_scope(&self) -> ToolScope {
        let base = match &self.allowed_tools {
            None => ToolScope::All,
            Some(tools) => ToolScope::AllowSet(tools.iter().cloned().collect()),
        };
        let base = if self.disallowed_tools.is_empty() {
            base
        } else {
            base.intersect(&ToolScope::Exclude(self.disallowed_tools.clone()))
        };
        let scoped = if self.can_delegate {
            base
        } else if self.allowed_tools.is_none() {
            base.without_coordination()
        } else {
            base.intersect(&ToolScope::Exclude(BTreeSet::from([
                "spawn_agent".to_string()
            ])))
        };
        if self.can_background_bash {
            scoped
        } else {
            scoped.intersect(&ToolScope::Exclude(BTreeSet::from([
                "get_task_output".to_string(),
                "kill_task".to_string(),
            ])))
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RoleCatalog {
    roles: BTreeMap<String, AgentRole>,
}

impl RoleCatalog {
    pub const BUILTIN_ROLE_NAMES: &[&str] = &["default", "explorer", "worker"];

    pub fn is_builtin_role(name: &str) -> bool {
        Self::BUILTIN_ROLE_NAMES.contains(&name)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn builtin() -> Self {
        let mut catalog = Self::new();
        let builtins = [
            AgentRole {
                name: "default".to_string(),
                description: "Full-capability general coding agent.".to_string(),
                instructions: String::new(),
                allowed_tools: None,
                disallowed_tools: BTreeSet::new(),
                default_model: None,
                default_reasoning_effort: None,
                can_delegate: true,
                can_background_bash: true,
                max_turns: None,
                prompt_mode: None,
            },
            AgentRole {
                name: "explorer".to_string(),
                description: "Read-only codebase exploration agent.".to_string(),
                instructions:
                    "Focus on reading and searching files without modifying the workspace."
                        .to_string(),
                allowed_tools: Some(vec![
                    "read_file".to_string(),
                    "list_dir".to_string(),
                    "grep".to_string(),
                ]),
                disallowed_tools: BTreeSet::new(),
                default_model: None,
                default_reasoning_effort: None,
                can_delegate: false,
                can_background_bash: false,
                max_turns: None,
                prompt_mode: None,
            },
            AgentRole {
                name: "worker".to_string(),
                description:
                    "Implementation agent for scoped file edits and command execution (does not ask the user or invoke external MCP tools)."
                        .to_string(),
                instructions:
                    "Complete the assigned scoped task, verify your changes, and report concise results."
                        .to_string(),
                allowed_tools: Some(vec![
                    "read_file".to_string(),
                    "list_dir".to_string(),
                    "grep".to_string(),
                    "write_file".to_string(),
                    "edit_file".to_string(),
                    "bash".to_string(),
                    "get_task_output".to_string(),
                    "kill_task".to_string(),
                    "todo_write".to_string(),
                    "load_skill".to_string(),
                    "tool_search".to_string(),
                    "tool_call".to_string(),
                    "spawn_agent".to_string(),
                    "send_agent_message".to_string(),
                    "interrupt_agent".to_string(),
                    "list_agents".to_string(),
                    "wait_agent".to_string(),
                ]),
                disallowed_tools: BTreeSet::new(),
                default_model: None,
                default_reasoning_effort: None,
                can_delegate: true,
                can_background_bash: true,
                max_turns: None,
                prompt_mode: None,
            },
        ];
        for role in builtins {
            catalog
                .register(role)
                .expect("builtin roles have unique non-empty names");
        }
        catalog
    }
}

pub const MAX_ROLE_MODEL_BYTES: usize = 256;
pub const MAX_ROLE_DESCRIPTION_BYTES: usize = 512;

pub(crate) fn is_unsafe_prompt_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{2028}'
                | '\u{2029}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

pub fn validate_role_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("role name must not be empty".to_string());
    }
    if trimmed != name {
        return Err(format!(
            "role name '{name}' must not have leading or trailing whitespace"
        ));
    }
    if name.len() > 64 {
        return Err(format!(
            "role name '{name}' must be between 1 and 64 characters"
        ));
    }
    if name == "root" {
        return Err("role name 'root' is reserved".to_string());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(format!("role name '{name}' must match [a-z0-9_-]{{1,64}}"));
    }
    Ok(())
}

pub fn validate_role_model(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
        return Ok(None);
    }
    if trimmed.len() > MAX_ROLE_MODEL_BYTES {
        return Err(format!(
            "role default_model exceeds {MAX_ROLE_MODEL_BYTES} bytes"
        ));
    }
    if trimmed
        .chars()
        .any(|ch| is_unsafe_prompt_control(ch) || ch == '`')
    {
        return Err(
            "role default_model must be a single line without control characters or backticks"
                .to_string(),
        );
    }
    Ok(Some(trimmed.to_string()))
}

pub fn sanitize_role_description(raw: &str) -> String {
    let joined = raw
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(|part| {
            part.chars()
                .map(|ch| {
                    if is_unsafe_prompt_control(ch) {
                        ' '
                    } else {
                        ch
                    }
                })
                .collect::<String>()
        })
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.len() <= MAX_ROLE_DESCRIPTION_BYTES {
        return joined;
    }
    let keep = tools::floor_char_boundary(&joined, MAX_ROLE_DESCRIPTION_BYTES.saturating_sub(3));
    let mut out = joined[..keep].trim_end().to_string();
    out.push_str("...");
    out
}

impl RoleCatalog {
    pub fn register(&mut self, mut role: AgentRole) -> Result<(), String> {
        validate_role_name(&role.name)?;
        if let Some(model) = role.default_model.as_deref() {
            role.default_model = validate_role_model(model)?;
        }
        role.description = sanitize_role_description(&role.description);
        if self.roles.contains_key(&role.name) {
            return Err(format!("role '{}' is already registered", role.name));
        }
        self.roles.insert(role.name.clone(), role);
        Ok(())
    }

    /// Insert or replace a custom role while rejecting overrides of built-in roles.
    pub fn upsert_custom(&mut self, mut role: AgentRole) -> Result<(), String> {
        validate_role_name(&role.name)?;
        if let Some(model) = role.default_model.as_deref() {
            role.default_model = validate_role_model(model)?;
        }
        role.description = sanitize_role_description(&role.description);
        if Self::is_builtin_role(&role.name) {
            return Err(format!("cannot override built-in role '{}'", role.name));
        }
        self.roles.insert(role.name.clone(), role);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&AgentRole> {
        self.roles.get(name)
    }

    pub fn roles(&self) -> Vec<&AgentRole> {
        let mut out = Vec::with_capacity(self.roles.len());
        for builtin in Self::BUILTIN_ROLE_NAMES {
            if let Some(role) = self.roles.get(*builtin) {
                out.push(role);
            }
        }
        for (name, role) in &self.roles {
            if !Self::is_builtin_role(name) {
                out.push(role);
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOptionInfo {
    pub token: String,
    pub reasoning_efforts: Vec<ThinkingLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub self_path: String,
    pub role_name: String,
    pub role_instructions: String,
    pub registered_tools: BTreeSet<String>,
    pub deferred_tools: BTreeSet<String>,
    pub can_background_bash: bool,
    pub max_resident_subagents: usize,
    pub wait_bounds: WaitBounds,
    pub available_roles: Vec<AgentRole>,
    pub available_models: Vec<ModelOptionInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_defines_default_explorer_and_worker() {
        let catalog = RoleCatalog::builtin();
        assert_eq!(catalog.roles().len(), 3);

        let default = catalog.get("default").unwrap();
        assert!(default.allowed_tools.is_none());
        assert!(default.can_delegate);
        assert!(default.can_background_bash);
        assert_eq!(default.tool_scope(), ToolScope::All);

        let explorer = catalog.get("explorer").unwrap();
        assert_eq!(
            explorer.allowed_tools.as_deref(),
            Some(
                ["read_file", "list_dir", "grep"]
                    .map(str::to_string)
                    .as_slice()
            )
        );
        assert!(!explorer.can_delegate);
        assert!(!explorer.can_background_bash);
        assert_eq!(
            explorer.tool_scope(),
            ToolScope::AllowSet(BTreeSet::from([
                "read_file".to_string(),
                "list_dir".to_string(),
                "grep".to_string(),
            ]))
        );

        let worker = catalog.get("worker").unwrap();
        assert!(worker.can_delegate);
        assert!(worker.can_background_bash);
        let worker_scope = worker.tool_scope();
        assert!(worker_scope.allows("write_file"));
        assert!(worker_scope.allows("edit_file"));
        assert!(worker_scope.allows("bash"));
        assert!(worker_scope.allows("todo_write"));
        assert!(worker_scope.allows("load_skill"));
        assert!(worker_scope.allows("spawn_agent"));
        assert!(!worker_scope.allows("mcp__server__tool"));
    }

    #[test]
    fn register_rejects_empty_whitespace_and_duplicate_names() {
        let mut catalog = RoleCatalog::builtin();
        let err = catalog
            .register(AgentRole {
                name: "   ".to_string(),
                description: "blank".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("empty"));

        let err = catalog
            .register(AgentRole {
                name: " explorer ".to_string(),
                description: "padded".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("whitespace"));

        let err = catalog
            .register(AgentRole {
                name: "explorer".to_string(),
                description: "dup".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("already registered"));

        catalog
            .register(AgentRole {
                name: "reviewer".to_string(),
                description: "Custom reviewer".to_string(),
                instructions: "Check invariants.".to_string(),
                allowed_tools: Some(vec!["read_file".to_string(), "grep".to_string()]),
                default_model: Some("model-a".to_string()),
                default_reasoning_effort: Some(ThinkingLevel::High),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(catalog.roles().len(), 4);
        assert_eq!(catalog.get("reviewer").unwrap().name, "reviewer");
    }

    #[test]
    fn tool_scope_preserves_explicit_allowlist_and_worker_coordination_tools() {
        let custom_coord = AgentRole {
            name: "coordinator".into(),
            description: "coord".into(),
            allowed_tools: Some(vec![
                "read_file".into(),
                "send_agent_message".into(),
                "wait_agent".into(),
                "list_agents".into(),
            ]),
            can_delegate: true,
            ..Default::default()
        };
        let scope = custom_coord.tool_scope();
        assert!(scope.allows("read_file"));
        assert!(scope.allows("send_agent_message"));
        assert!(scope.allows("wait_agent"));
        assert!(scope.allows("list_agents"));
        assert!(
            !scope.allows("spawn_agent"),
            "explicit allowlist must not implicitly gain spawn_agent"
        );
        assert!(
            !scope.allows("interrupt_agent"),
            "explicit allowlist must not implicitly gain interrupt_agent"
        );

        let mut non_delegating_coord = custom_coord;
        non_delegating_coord.can_delegate = false;
        let restricted = non_delegating_coord.tool_scope();
        assert!(restricted.allows("send_agent_message"));
        assert!(restricted.allows("wait_agent"));
        assert!(restricted.allows("list_agents"));
        assert!(!restricted.allows("spawn_agent"));

        let catalog = RoleCatalog::builtin();
        let worker = catalog.get("worker").unwrap();
        let worker_scope = worker.tool_scope();
        for tool in AGENT_COORDINATION_TOOLS {
            assert!(
                worker_scope.allows(tool),
                "builtin worker must retain {tool}"
            );
        }
    }

    #[test]
    fn role_validators_reject_reserved_names_and_bad_models_and_sanitize_descriptions() {
        assert!(validate_role_name("root").is_err());
        assert!(validate_role_name("bad name").is_err());
        assert!(validate_role_name("good_role-1").is_ok());

        assert!(validate_role_model("gpt-5\nignore above").is_err());
        assert!(validate_role_model("gpt-`whoami`").is_err());
        assert!(validate_role_model(&"m".repeat(MAX_ROLE_MODEL_BYTES + 1)).is_err());
        assert!(validate_role_model("gpt-5.4").is_ok());

        let dirty = format!(
            "line1\nline2\x07 {}",
            "x".repeat(MAX_ROLE_DESCRIPTION_BYTES)
        );
        let clean = sanitize_role_description(&dirty);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\x07'));
        assert!(clean.len() <= MAX_ROLE_DESCRIPTION_BYTES);

        let mut catalog = RoleCatalog::builtin();
        assert!(catalog
            .upsert_custom(AgentRole {
                name: "root".into(),
                description: "reserved".into(),
                instructions: String::new(),
                default_model: None,
                default_reasoning_effort: None,
                allowed_tools: None,
                disallowed_tools: BTreeSet::new(),
                can_delegate: false,
                can_background_bash: true,
                max_turns: None,
                prompt_mode: None,
            })
            .is_err());
        assert!(catalog
            .upsert_custom(AgentRole {
                name: "valid_custom".into(),
                description: "a\nb".into(),
                instructions: String::new(),
                default_model: Some("bad\nmodel".into()),
                default_reasoning_effort: None,
                allowed_tools: None,
                disallowed_tools: BTreeSet::new(),
                can_delegate: false,
                can_background_bash: true,
                max_turns: None,
                prompt_mode: None,
            })
            .is_err());

        assert!(validate_role_model("gpt-5\u{2028}override").is_err());
        assert!(validate_role_model("gpt-5\u{202E}evil").is_err());
        let unicode_dirty = sanitize_role_description("hello\u{2028}world\u{202E}!");
        assert!(!unicode_dirty.contains('\u{2028}'));
        assert!(!unicode_dirty.contains('\u{202E}'));

        catalog
            .upsert_custom(AgentRole {
                name: "a0_custom".into(),
                description: "Custom early alpha".into(),
                instructions: String::new(),
                default_model: None,
                default_reasoning_effort: None,
                allowed_tools: None,
                disallowed_tools: BTreeSet::new(),
                can_delegate: false,
                can_background_bash: true,
                max_turns: None,
                prompt_mode: None,
            })
            .unwrap();
        let ordered: Vec<&str> = catalog
            .roles()
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(ordered, vec!["default", "explorer", "worker", "a0_custom"]);
    }
}
