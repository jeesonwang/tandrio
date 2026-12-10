use std::collections::BTreeSet;
use std::path::Path;

use protocol::ThinkingLevel;
use serde::de::{
    self, DeserializeSeed, EnumAccess, IgnoredAny, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};
use tools::{strip_matching_quotes, strip_mcp_prefix, ForkTurns};

use crate::config::PromptMode;
use crate::roles::{AgentRole, RoleCatalog, RoleOutputSchema, RoleSource};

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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleDiscoveryOutcome {
    pub diagnostics: Vec<String>,
    pub user_notices: Vec<String>,
    pub had_io_error: bool,
}

impl RoleDiscoveryOutcome {
    /// Record a discovery diagnostic that should also be shown to the user.
    pub fn push_notice(&mut self, message: String) {
        self.diagnostics.push(message.clone());
        self.user_notices.push(message);
    }

    /// Diagnose a skipped role file and identify the effective fallback.
    pub fn warn_role_skip(&mut self, catalog: &RoleCatalog, path: &Path, reason: &str) {
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .filter(|stem| !stem.is_empty())
            .unwrap_or("<unknown>");
        self.warn_role_skip_for_name(catalog, path, name, reason);
    }

    fn warn_role_skip_for_name(
        &mut self,
        catalog: &RoleCatalog,
        path: &Path,
        name: &str,
        reason: &str,
    ) {
        let fallback = catalog
            .source_label(name)
            .unwrap_or("none (no fallback role loaded)");
        self.push_notice(format!(
            "{}: skipping role '{}' ({reason}); falling back to {}",
            path.display(),
            name,
            fallback
        ));
    }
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

/// Validate and register a role from bytes already read by the caller.
pub fn ingest_role_bytes(
    path: &Path,
    bytes: &[u8],
    source: RoleSource,
    catalog: &mut RoleCatalog,
    outcome: &mut RoleDiscoveryOutcome,
) {
    if bytes.len() > MAX_ROLE_FILE_BYTES {
        outcome.warn_role_skip(
            catalog,
            path,
            &format!("role file exceeds {MAX_ROLE_FILE_BYTES} bytes"),
        );
        return;
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            outcome.warn_role_skip(catalog, path, "not valid UTF-8");
            return;
        }
    };
    match parse_agent_role_markdown(path, text) {
        Ok(role) => {
            let role_name = role.name.clone();
            if let Err(err) = catalog.upsert_md_override_with_source(role, source) {
                outcome.warn_role_skip_for_name(catalog, path, &role_name, &err);
            }
        }
        Err(err) => {
            outcome.warn_role_skip(catalog, path, &err);
        }
    }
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
    fn mcp_tool_validation_rejects_malformed_names_and_warns_fallback() {
        let dir = Path::new(".tandrio/agents");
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
        let mut catalog = RoleCatalog::builtin();
        let mut outcome = RoleDiscoveryOutcome::default();
        ingest_role_bytes(
            &dir.join("explorer.md"),
            b"---\nname: explorer\ndescription: broken override\ntools: [srv__]\n---\nbad\n",
            RoleSource {
                kind: crate::RoleSourceKind::Project,
                location: "explorer.md".into(),
            },
            &mut catalog,
            &mut outcome,
        );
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
}
