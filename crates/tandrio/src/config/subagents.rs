use std::collections::{BTreeMap, BTreeSet};

use agent::{AgentRole, RoleCatalog, RoleOutputSchema};
use mcp::McpServerConfig;
use protocol::ThinkingLevel;
use serde::Deserialize;
use shell::{
    definition_fingerprint, ConfigRef, ConfigSourceRef, CredentialRef, ProviderOrigin,
    SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
use tools::WaitBounds;

use super::{ConfigDocument, ConfigError, ConfigValueOrigin, ProviderCatalog};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentsFileConfig {
    max_resident: Option<usize>,
    wait_min_ms: Option<u64>,
    wait_default_ms: Option<u64>,
    wait_max_ms: Option<u64>,
    #[serde(default)]
    roles: BTreeMap<String, SubagentRoleFileConfig>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentRoleFileConfig {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    instructions: String,
    #[serde(alias = "tools")]
    allowed_tools: Option<Vec<String>>,
    disallowed_tools: Option<Vec<String>>,
    #[serde(alias = "model")]
    default_model: Option<String>,
    #[serde(
        alias = "reasoning_effort",
        alias = "thinking-level",
        alias = "thinking_level"
    )]
    default_reasoning_effort: Option<String>,
    #[serde(default)]
    can_delegate: bool,
    can_background_bash: Option<bool>,
    max_turns: Option<u32>,
    prompt_mode: Option<String>,
    fork_turns: Option<String>,
    output: Option<toml::Value>,
}

pub(super) fn parse_subagents_config(
    doc: &ConfigDocument,
    raw: Option<toml::Value>,
    role_source: Option<&dyn toml_edit::TableLike>,
) -> Result<(usize, WaitBounds, RoleCatalog), ConfigError> {
    let source_text = doc.source().raw();
    let raw = match raw {
        None => SubagentsFileConfig::default(),
        Some(value) => SubagentsFileConfig::deserialize(value).map_err(|err| {
            ConfigError::BadSubagentConfig(err.to_string())
                .with_optional_origin(locate_subagents_deserialize_origin(doc))
        })?,
    };
    let max_resident_subagents = raw.max_resident.unwrap_or(DEFAULT_MAX_RESIDENT_SUBAGENTS);
    let defaults = WaitBounds::default();
    let wait_bounds = WaitBounds {
        min_ms: raw.wait_min_ms.unwrap_or(defaults.min_ms),
        default_ms: raw.wait_default_ms.unwrap_or(defaults.default_ms),
        max_ms: raw.wait_max_ms.unwrap_or(defaults.max_ms),
    };
    wait_bounds.validate().map_err(|msg| {
        ConfigError::BadSubagentConfig(msg)
            .with_optional_origin(locate_wait_bounds_origin(doc, &wait_bounds))
    })?;

    let mut role_catalog = RoleCatalog::builtin();
    for (key, role_cfg) in raw.roles {
        if let Some(explicit_name) = role_cfg.name.as_deref() {
            if explicit_name != key {
                return Err(ConfigError::BadSubagentConfig(format!(
                    "role '{key}' has mismatched name '{explicit_name}'"
                ))
                .with_optional_origin(role_field_origin(doc, &key, &["name"])));
            }
        }
        let allowed_tools = match role_cfg.allowed_tools {
            Some(tools) => {
                let mut normalized = Vec::with_capacity(tools.len());
                for tool in tools {
                    normalized.push(agent::normalize_role_tool_name(&tool).map_err(|_| {
                        ConfigError::BadSubagentConfig(format!(
                            "role '{key}' contains an empty tool name in allowed_tools"
                        ))
                        .with_optional_origin(role_field_origin(
                            doc,
                            &key,
                            &["allowed_tools", "tools"],
                        ))
                    })?);
                }
                Some(normalized)
            }
            None => None,
        };
        let disallowed_tools = match role_cfg.disallowed_tools {
            Some(tools) => {
                let mut normalized = BTreeSet::new();
                for tool in tools {
                    normalized.insert(agent::normalize_role_tool_name(&tool).map_err(|_| {
                        ConfigError::BadSubagentConfig(format!(
                            "role '{key}' contains an empty tool name in disallowed_tools"
                        ))
                        .with_optional_origin(role_field_origin(
                            doc,
                            &key,
                            &["disallowed_tools"],
                        ))
                    })?);
                }
                normalized
            }
            None => BTreeSet::new(),
        };
        let default_reasoning_effort = match role_cfg.default_reasoning_effort {
            Some(raw_level) => {
                let trimmed = raw_level.trim();
                let parsed = ThinkingLevel::parse(trimmed).ok_or_else(|| {
                    ConfigError::BadSubagentConfig(format!(
                        "role '{key}' has invalid default_reasoning_effort '{raw_level}'"
                    ))
                    .with_optional_origin(role_field_origin(
                        doc,
                        &key,
                        &[
                            "default_reasoning_effort",
                            "reasoning_effort",
                            "thinking-level",
                            "thinking_level",
                        ],
                    ))
                })?;
                Some(parsed)
            }
            None => None,
        };
        let prompt_mode = match role_cfg.prompt_mode {
            Some(raw_mode) => {
                let trimmed = raw_mode.trim().to_ascii_lowercase();
                match trimmed.as_str() {
                    "extend" => Some(agent::PromptMode::Extend),
                    "full" => Some(agent::PromptMode::Full),
                    _ => {
                        return Err(ConfigError::BadSubagentConfig(format!(
                            "role '{key}' has invalid prompt_mode '{raw_mode}'"
                        ))
                        .with_optional_origin(role_field_origin(doc, &key, &["prompt_mode"])));
                    }
                }
            }
            None => None,
        };
        let can_background_bash = role_cfg.can_background_bash.unwrap_or_else(|| {
            !disallowed_tools.contains("bash")
                && allowed_tools
                    .as_ref()
                    .is_none_or(|tools| tools.iter().any(|tool| tool == "bash"))
        });
        let default_model = match role_cfg.default_model.as_deref() {
            Some(raw) => agent::validate_role_model(raw).map_err(|err| {
                ConfigError::BadSubagentConfig(format!("role '{key}': {err}"))
                    .with_optional_origin(role_field_origin(doc, &key, &["default_model", "model"]))
            })?,
            None => None,
        };
        let fork_turns = match role_cfg.fork_turns {
            Some(raw_ft) => {
                let trimmed = raw_ft.trim().to_ascii_lowercase();
                match trimmed.as_str() {
                    "all" => Some(tools::ForkTurns::All),
                    "none" => Some(tools::ForkTurns::None),
                    _ => {
                        return Err(ConfigError::BadSubagentConfig(format!(
                            "role '{key}' has invalid fork_turns '{raw_ft}'"
                        ))
                        .with_optional_origin(role_field_origin(doc, &key, &["fork_turns"])));
                    }
                }
            }
            None => None,
        };
        let output = role_cfg
            .output
            .map(|schema| {
                let source = role_source
                    .and_then(|table| table.get(&key))
                    .and_then(toml_edit::Item::as_table_like)
                    .and_then(|table| table.get("output"));
                parse_toml_output_schema(schema, source, source_text).map_err(|err| {
                    ConfigError::BadSubagentConfig(format!("role '{key}' output: {err}"))
                        .with_optional_origin(role_field_origin(doc, &key, &["output"]))
                })
            })
            .transpose()?;
        let role_name = key.clone();
        let role = AgentRole {
            name: key,
            description: agent::sanitize_role_description(&role_cfg.description),
            instructions: role_cfg.instructions,
            allowed_tools,
            disallowed_tools,
            default_model,
            default_reasoning_effort,
            can_delegate: role_cfg.can_delegate,
            can_background_bash,
            max_turns: role_cfg.max_turns,
            prompt_mode,
            fork_turns,
            output,
        };
        role_catalog.upsert_custom(role).map_err(|msg| {
            ConfigError::BadSubagentConfig(msg).with_optional_origin(doc.first_file_origin(&[
                &["subagents", "roles", &role_name],
                &["subagents", "roles"],
                &["subagents"],
            ]))
        })?;
    }
    Ok((max_resident_subagents, wait_bounds, role_catalog))
}

fn role_field_origin(
    doc: &ConfigDocument,
    role_key: &str,
    fields: &[&str],
) -> Option<ConfigValueOrigin> {
    for field in fields {
        if let Some(origin) = doc.file_origin(&["subagents", "roles", role_key, field]) {
            return Some(origin);
        }
    }
    doc.first_file_origin(&[
        &["subagents", "roles", role_key],
        &["subagents", "roles"],
        &["subagents"],
    ])
}

fn locate_wait_bounds_origin(
    doc: &ConfigDocument,
    bounds: &WaitBounds,
) -> Option<ConfigValueOrigin> {
    if bounds.min_ms == 0 {
        return doc.first_file_origin(&[&["subagents", "wait_min_ms"], &["subagents"]]);
    }
    if bounds.min_ms > bounds.default_ms {
        return doc.first_file_origin(&[
            &["subagents", "wait_default_ms"],
            &["subagents", "wait_min_ms"],
            &["subagents"],
        ]);
    }
    if bounds.default_ms > bounds.max_ms {
        return doc.first_file_origin(&[
            &["subagents", "wait_max_ms"],
            &["subagents", "wait_default_ms"],
            &["subagents"],
        ]);
    }
    doc.first_file_origin(&[
        &["subagents", "wait_max_ms"],
        &["subagents", "wait_default_ms"],
        &["subagents", "wait_min_ms"],
        &["subagents"],
    ])
}

fn locate_subagents_deserialize_origin(doc: &ConfigDocument) -> Option<ConfigValueOrigin> {
    const SUBAGENT_KEYS: &[&str] = &[
        "max_resident",
        "wait_min_ms",
        "wait_default_ms",
        "wait_max_ms",
        "roles",
    ];
    const ROLE_KEYS: &[&str] = &[
        "name",
        "description",
        "instructions",
        "allowed_tools",
        "tools",
        "disallowed_tools",
        "default_model",
        "model",
        "default_reasoning_effort",
        "reasoning_effort",
        "thinking-level",
        "thinking_level",
        "can_delegate",
        "can_background_bash",
        "max_turns",
        "prompt_mode",
        "fork_turns",
        "output",
    ];
    let Some(subagents) = doc
        .source()
        .get("subagents")
        .and_then(toml_edit::Item::as_table_like)
    else {
        return doc.file_origin(&["subagents"]);
    };
    if let Some((unknown, _)) = subagents
        .iter()
        .find(|(key, _)| !SUBAGENT_KEYS.contains(key))
    {
        if let Some(origin) = doc.file_origin(&["subagents", unknown]) {
            return Some(origin);
        }
    }
    if let Some(roles) = subagents
        .get("roles")
        .and_then(toml_edit::Item::as_table_like)
    {
        for (role_key, role_item) in roles.iter() {
            let Some(role_table) = role_item.as_table_like() else {
                if let Some(origin) = doc.file_origin(&["subagents", "roles", role_key]) {
                    return Some(origin);
                }
                continue;
            };
            if let Some((unknown, _)) = role_table.iter().find(|(key, _)| !ROLE_KEYS.contains(key))
            {
                if let Some(origin) = doc.file_origin(&["subagents", "roles", role_key, unknown]) {
                    return Some(origin);
                }
            }
        }
    }
    doc.file_origin(&["subagents"])
}

fn parse_toml_output_schema(
    schema: toml::Value,
    source: Option<&toml_edit::Item>,
    raw: &str,
) -> Result<RoleOutputSchema, String> {
    let mut schema = serde_json::to_value(schema).map_err(|err| err.to_string())?;
    let source = source.ok_or("missing TOML source for output schema")?;
    restore_toml_schema_numbers(source, &mut schema, raw)?;
    RoleOutputSchema::from_json(schema)
}

fn restore_toml_schema_numbers(
    source: &toml_edit::Item,
    schema: &mut serde_json::Value,
    raw: &str,
) -> Result<(), String> {
    match source {
        toml_edit::Item::Table(table) => restore_toml_table_numbers(table, schema, raw),
        toml_edit::Item::Value(value) => restore_toml_value_numbers(value, schema, raw),
        toml_edit::Item::ArrayOfTables(tables) => {
            let values = schema.as_array_mut().ok_or("invalid output schema array")?;
            for (table, value) in tables.iter().zip(values) {
                restore_toml_table_numbers(table, value, raw)?;
            }
            Ok(())
        }
        toml_edit::Item::None => Ok(()),
    }
}

fn restore_toml_table_numbers(
    source: &dyn toml_edit::TableLike,
    schema: &mut serde_json::Value,
    raw: &str,
) -> Result<(), String> {
    for (key, item) in source.iter() {
        let value = schema.get_mut(key).ok_or("invalid output schema mapping")?;
        restore_toml_schema_numbers(item, value, raw)?;
    }
    Ok(())
}

fn restore_toml_value_numbers(
    source: &toml_edit::Value,
    schema: &mut serde_json::Value,
    raw: &str,
) -> Result<(), String> {
    match source {
        toml_edit::Value::Float(value) => {
            let literal = value
                .span()
                .and_then(|span| raw.get(span))
                .ok_or("invalid JSON Schema number")?;
            let number =
                agent::schema_decimal(literal).map_err(|_| "invalid JSON Schema number")?;
            *schema = serde_json::Value::Number(number);
        }
        toml_edit::Value::InlineTable(table) => restore_toml_table_numbers(table, schema, raw)?,
        toml_edit::Value::Array(array) => {
            let values = schema.as_array_mut().ok_or("invalid output schema array")?;
            for (item, value) in array.iter().zip(values) {
                restore_toml_value_numbers(item, value, raw)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn ephemeral_origins(
    catalog: &ProviderCatalog,
    mcp_servers: &BTreeMap<String, McpServerConfig>,
) -> SubagentOrigins {
    let revision = definition_fingerprint("");
    let mut providers = BTreeMap::new();
    for provider in &catalog.providers {
        providers.insert(
            provider.route_name.clone(),
            ProviderOrigin {
                config_ref: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: format!("provider:{}", provider.route_name),
                    revision: revision.clone(),
                },
                credential_refs: vec![CredentialRef::Unavailable],
            },
        );
    }
    let mut mcp = BTreeMap::new();
    for name in mcp_servers.keys() {
        mcp.insert(
            name.clone(),
            ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: format!("mcp:{name}"),
                revision: revision.clone(),
            },
        );
    }
    SubagentOrigins { providers, mcp }
}
