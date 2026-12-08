use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use protocol::ThinkingLevel;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use tools::AGENT_COORDINATION_TOOLS;
use tools::{ForkTurns, ToolScope, WaitBounds};

use crate::config::{PromptMode, SystemPromptBase};

const BUILTIN_DEFAULT_MD: &str = include_str!("builtin-agents/default.md");
const BUILTIN_EXPLORER_MD: &str = include_str!("builtin-agents/explorer.md");
const BUILTIN_REVIEWER_MD: &str = include_str!("builtin-agents/reviewer.md");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleOutputFieldType {
    String,
    Number,
    Boolean,
    Enum(Vec<String>),
}

impl RoleOutputFieldType {
    pub fn describe(&self) -> String {
        match self {
            Self::String => "string".to_string(),
            Self::Number => "number".to_string(),
            Self::Boolean => "boolean".to_string(),
            Self::Enum(variants) => variants.join(" | "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoleOutputSchema {
    #[serde(default)]
    pub fields: BTreeMap<String, RoleOutputFieldType>,
}

impl RoleOutputSchema {
    pub fn render_summary(&self) -> String {
        let entries: Vec<String> = self
            .fields
            .iter()
            .map(|(k, v)| format!("\"{k}\": {}", v.describe()))
            .collect();
        format!("{{ {} }}", entries.join(", "))
    }
}

const MAX_DIAGNOSTIC_FRAGMENT_BYTES: usize = 128;
const MAX_DIAGNOSTIC_DETAIL_BYTES: usize = 256;

fn truncate_diagnostic_fragment(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let limit = max_bytes.saturating_sub(3);
    let end = tools::floor_char_boundary(text, limit);
    format!("{}...", &text[..end])
}

/// Validate a child agent's final response against a flat key-value [`RoleOutputSchema`].
pub fn validate_role_output_json(schema: &RoleOutputSchema, raw_text: &str) -> Result<(), String> {
    if schema.fields.is_empty() {
        return Err("role output schema declares no fields".to_string());
    }
    let trimmed = raw_text.trim();
    let parsed: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
        format!(
            "final output is not valid JSON: {}",
            truncate_diagnostic_fragment(&err.to_string(), MAX_DIAGNOSTIC_DETAIL_BYTES)
        )
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err("final output must be a JSON object".to_string());
    };
    for key in obj.keys() {
        if !schema.fields.contains_key(key) {
            return Err(format!(
                "unexpected output field '{}'",
                truncate_diagnostic_fragment(key, MAX_DIAGNOSTIC_FRAGMENT_BYTES)
            ));
        }
    }
    for (key, expected) in &schema.fields {
        let Some(value) = obj.get(key) else {
            return Err(format!(
                "missing required output field '{}'",
                truncate_diagnostic_fragment(key, MAX_DIAGNOSTIC_FRAGMENT_BYTES)
            ));
        };
        let bounded_key = truncate_diagnostic_fragment(key, MAX_DIAGNOSTIC_FRAGMENT_BYTES);
        match expected {
            RoleOutputFieldType::String => {
                if !value.is_string() {
                    return Err(format!("output field '{bounded_key}' must be a string"));
                }
            }
            RoleOutputFieldType::Number => {
                if !value.as_f64().is_some_and(f64::is_finite) {
                    return Err(format!(
                        "output field '{bounded_key}' must be a finite number"
                    ));
                }
            }
            RoleOutputFieldType::Boolean => {
                if !value.is_boolean() {
                    return Err(format!("output field '{bounded_key}' must be a boolean"));
                }
            }
            RoleOutputFieldType::Enum(variants) => {
                let bounded_variants =
                    truncate_diagnostic_fragment(&variants.join(", "), MAX_DIAGNOSTIC_DETAIL_BYTES);
                let Some(s) = value.as_str() else {
                    return Err(format!(
                        "output field '{bounded_key}' must be one of [{bounded_variants}]"
                    ));
                };
                if !variants.iter().any(|v| v == s) {
                    let bounded_val =
                        truncate_diagnostic_fragment(s, MAX_DIAGNOSTIC_FRAGMENT_BYTES);
                    return Err(format!(
                        "output field '{bounded_key}' has value '{bounded_val}', expected one of [{bounded_variants}]"
                    ));
                }
            }
        }
    }
    Ok(())
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_turns: Option<ForkTurns>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<RoleOutputSchema>,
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

    /// Derive the system prompt base for a child agent from its effective `fork_turns`.
    pub fn prompt_base(&self, effective_fork_turns: ForkTurns) -> SystemPromptBase {
        match (effective_fork_turns, self.prompt_mode) {
            (ForkTurns::None, Some(PromptMode::Full)) => {
                SystemPromptBase::Custom(self.instructions.clone())
            }
            _ => SystemPromptBase::Builtin,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleSourceKind {
    Project,
    User,
    Config,
    BuiltIn,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RoleSource {
    pub kind: RoleSourceKind,
    pub location: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleCatalog {
    roles: BTreeMap<String, AgentRole>,
    sources: BTreeMap<String, RoleSource>,
}

impl RoleCatalog {
    pub const BUILTIN_ROLE_NAMES: &[&str] = &["default", "explorer", "reviewer"];

    pub fn is_builtin_role(name: &str) -> bool {
        Self::BUILTIN_ROLE_NAMES.contains(&name)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn builtin() -> Self {
        let mut catalog = Self::new();
        for (path, content) in [
            ("builtin-agents/default.md", BUILTIN_DEFAULT_MD),
            ("builtin-agents/explorer.md", BUILTIN_EXPLORER_MD),
            ("builtin-agents/reviewer.md", BUILTIN_REVIEWER_MD),
        ] {
            let role = crate::roles_md::parse_agent_role_markdown(Path::new(path), content)
                .unwrap_or_else(|err| panic!("invalid embedded built-in role {path}: {err}"));
            let name = role.name.clone();
            catalog
                .register(role)
                .expect("builtin roles have unique non-empty names");
            catalog.sources.insert(
                name,
                RoleSource {
                    kind: RoleSourceKind::BuiltIn,
                    location: "built-in".to_string(),
                },
            );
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
    fn validate_and_normalize_role(&self, mut role: AgentRole) -> Result<AgentRole, String> {
        validate_role_name(&role.name)?;
        if let Some(model) = role.default_model.as_deref() {
            role.default_model = validate_role_model(model)?;
        }
        role.description = sanitize_role_description(&role.description);
        Ok(role)
    }

    pub fn register(&mut self, role: AgentRole) -> Result<(), String> {
        let role = self.validate_and_normalize_role(role)?;
        if self.roles.contains_key(&role.name) {
            return Err(format!("role '{}' is already registered", role.name));
        }
        let name = role.name.clone();
        self.roles.insert(name.clone(), role);
        self.sources.entry(name).or_insert_with(|| RoleSource {
            kind: RoleSourceKind::Other,
            location: "registered".to_string(),
        });
        Ok(())
    }

    /// Insert or replace a custom TOML role while rejecting overrides of built-in roles.
    pub fn upsert_custom(&mut self, role: AgentRole) -> Result<(), String> {
        let role = self.validate_and_normalize_role(role)?;
        if Self::is_builtin_role(&role.name) {
            return Err(format!("cannot override built-in role '{}'", role.name));
        }
        let name = role.name.clone();
        self.roles.insert(name.clone(), role);
        self.sources.insert(
            name,
            RoleSource {
                kind: RoleSourceKind::Config,
                location: "config.toml".to_string(),
            },
        );
        Ok(())
    }

    /// Insert or replace a `.md` role (including overriding built-in or lower-precedence roles).
    pub fn upsert_md_override(
        &mut self,
        role: AgentRole,
        source: impl Into<String>,
    ) -> Result<(), String> {
        self.upsert_md_override_with_source(
            role,
            RoleSource {
                kind: RoleSourceKind::Other,
                location: source.into(),
            },
        )
    }

    /// Insert or replace a `.md` role with structured source metadata.
    pub fn upsert_md_override_with_source(
        &mut self,
        role: AgentRole,
        source: RoleSource,
    ) -> Result<(), String> {
        let role = self.validate_and_normalize_role(role)?;
        let name = role.name.clone();
        self.roles.insert(name.clone(), role);
        self.sources.insert(name, source);
        Ok(())
    }

    pub fn source(&self, name: &str) -> Option<&RoleSource> {
        self.sources.get(name)
    }

    pub fn source_label(&self, name: &str) -> Option<&str> {
        self.sources
            .get(name)
            .map(|source| source.location.as_str())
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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentCapabilities {
    pub self_path: String,
    pub role_name: String,
    pub role_instructions: String,
    pub role_output: Option<RoleOutputSchema>,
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
    fn builtin_catalog_defines_default_explorer_and_reviewer() {
        let catalog = RoleCatalog::builtin();
        assert_eq!(catalog.roles().len(), 3);

        let default = catalog.get("default").unwrap();
        assert!(default.allowed_tools.is_none());
        assert!(default.can_delegate);
        assert!(default.can_background_bash);
        assert_eq!(default.fork_turns, None);
        assert!(default.output.is_none());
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
        assert_eq!(explorer.default_reasoning_effort, Some(ThinkingLevel::Low));
        assert_eq!(explorer.fork_turns, Some(ForkTurns::None));
        assert!(!explorer.can_delegate);
        assert!(!explorer.can_background_bash);
        assert!(explorer.output.is_none());
        assert_eq!(
            explorer.tool_scope(),
            ToolScope::AllowSet(BTreeSet::from([
                "read_file".to_string(),
                "list_dir".to_string(),
                "grep".to_string(),
            ]))
        );

        let reviewer = catalog.get("reviewer").unwrap();
        assert_eq!(
            reviewer.allowed_tools.as_deref(),
            Some(
                ["read_file", "list_dir", "grep", "bash"]
                    .map(str::to_string)
                    .as_slice()
            )
        );
        assert_eq!(
            reviewer.default_reasoning_effort,
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(reviewer.fork_turns, Some(ForkTurns::None));
        assert!(!reviewer.can_delegate);
        assert!(reviewer.can_background_bash);
        let schema = reviewer.output.as_ref().expect("reviewer output schema");
        assert_eq!(
            schema.fields.get("overall_correctness"),
            Some(&RoleOutputFieldType::Enum(vec![
                "correct".to_string(),
                "incorrect".to_string()
            ]))
        );
        assert_eq!(
            schema.fields.get("explanation"),
            Some(&RoleOutputFieldType::String)
        );
        assert_eq!(
            schema.fields.get("confidence"),
            Some(&RoleOutputFieldType::Number)
        );
        let reviewer_scope = reviewer.tool_scope();
        assert!(reviewer_scope.allows("read_file"));
        assert!(reviewer_scope.allows("bash"));
        assert!(!reviewer_scope.allows("write_file"));
        assert!(!reviewer_scope.allows("spawn_agent"));
        assert!(catalog.get("worker").is_none());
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
                name: "security_audit".to_string(),
                description: "Custom auditor".to_string(),
                instructions: "Check invariants.".to_string(),
                allowed_tools: Some(vec!["read_file".to_string(), "grep".to_string()]),
                default_model: Some("model-a".to_string()),
                default_reasoning_effort: Some(ThinkingLevel::High),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(catalog.roles().len(), 4);
        assert_eq!(
            catalog.get("security_audit").unwrap().name,
            "security_audit"
        );
    }

    #[test]
    fn tool_scope_preserves_explicit_allowlist_and_default_coordination_tools() {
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
        let default = catalog.get("default").unwrap();
        let default_scope = default.tool_scope();
        for tool in AGENT_COORDINATION_TOOLS {
            assert!(
                default_scope.allows(tool),
                "builtin default must retain {tool}"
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
                ..Default::default()
            })
            .is_err());
        assert!(catalog
            .upsert_custom(AgentRole {
                name: "valid_custom".into(),
                description: "a\nb".into(),
                default_model: Some("bad\nmodel".into()),
                ..Default::default()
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
                can_background_bash: true,
                ..Default::default()
            })
            .unwrap();
        let ordered: Vec<&str> = catalog
            .roles()
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            ordered,
            vec!["default", "explorer", "reviewer", "a0_custom"]
        );
    }

    #[test]
    fn validate_role_output_json_enforces_exact_flat_schema() {
        let catalog = RoleCatalog::builtin();
        let schema = catalog.get("reviewer").unwrap().output.as_ref().unwrap();
        assert!(validate_role_output_json(
            schema,
            r#"{"overall_correctness":"correct","explanation":"Clean.","confidence":0.95}"#
        )
        .is_ok());
        assert!(validate_role_output_json(
            schema,
            r#"{"overall_correctness":"maybe","explanation":"x","confidence":0.5}"#
        )
        .is_err());
        assert!(validate_role_output_json(
            schema,
            r#"{"overall_correctness":"correct","explanation":"x"}"#
        )
        .is_err());
        assert!(validate_role_output_json(
            schema,
            r#"{"overall_correctness":"correct","explanation":"x","confidence":0.5,"extra":1}"#
        )
        .is_err());

        let huge_enum = format!(
            r#"{{"overall_correctness":"{}","explanation":"x","confidence":0.5}}"#,
            "E".repeat(9_000)
        );
        let err = validate_role_output_json(schema, &huge_enum).unwrap_err();
        assert!(
            err.len() <= 512,
            "diagnostic must stay bounded: {}",
            err.len()
        );
    }

    #[test]
    fn role_catalog_equality_and_source_metadata_track_override_source() {
        let mut a = RoleCatalog::builtin();
        assert_eq!(
            a.source("default"),
            Some(&RoleSource {
                kind: RoleSourceKind::BuiltIn,
                location: "built-in".to_string(),
            })
        );
        assert_eq!(a.source_label("default"), Some("built-in"));

        a.upsert_custom(AgentRole {
            name: "cfg_role".to_string(),
            description: "from config".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            a.source("cfg_role"),
            Some(&RoleSource {
                kind: RoleSourceKind::Config,
                location: "config.toml".to_string(),
            })
        );

        let helper_role = AgentRole {
            name: "helper".to_string(),
            description: "Shared description".to_string(),
            instructions: "Do work.".to_string(),
            ..Default::default()
        };

        let mut b = a.clone();
        a.upsert_md_override_with_source(
            helper_role.clone(),
            RoleSource {
                kind: RoleSourceKind::User,
                location: "~/.tandrio/agents/helper.md".to_string(),
            },
        )
        .unwrap();
        b.upsert_md_override_with_source(
            helper_role,
            RoleSource {
                kind: RoleSourceKind::Project,
                location: ".tandrio/agents/helper.md".to_string(),
            },
        )
        .unwrap();

        assert_eq!(
            a.source("helper"),
            Some(&RoleSource {
                kind: RoleSourceKind::User,
                location: "~/.tandrio/agents/helper.md".to_string(),
            })
        );
        assert_eq!(
            b.source("helper"),
            Some(&RoleSource {
                kind: RoleSourceKind::Project,
                location: ".tandrio/agents/helper.md".to_string(),
            })
        );
        assert_eq!(a.roles(), b.roles());
        assert_ne!(a, b);
    }
}
