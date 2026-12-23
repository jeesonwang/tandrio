use std::path::Path;

use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};

use crate::types::{
    SkillDiagnostic, SkillDiagnosticKind, SkillError, SkillInfo, MAX_SKILL_DESCRIPTION_CHARS,
    MAX_SKILL_NAME_LEN,
};

const KNOWN_FIELDS: &[&str] = &[
    "name",
    "description",
    "user-invocable",
    "disable-model-invocation",
    "argument-hint",
];

const EXECUTION_FIELDS: &[&str] = &[
    "allowed-tools",
    "model",
    "effort",
    "context",
    "agent",
    "hooks",
    "paths",
];

pub fn parse_skill(path: &Path, text: &str) -> Result<SkillInfo, SkillError> {
    Ok(parse_skill_with_diagnostics(path, text, hash_bytes(text.as_bytes()))?.0)
}

pub(crate) fn skill_markdown_body(text: &str) -> Result<String, SkillError> {
    let normalized = normalize_text(text);
    Ok(split_frontmatter(&normalized)?.1)
}

pub(crate) fn hash_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn parse_skill_with_diagnostics(
    path: &Path,
    text: &str,
    hash: String,
) -> Result<(SkillInfo, Vec<SkillDiagnostic>), SkillError> {
    parse_skill_with_name(path, text, hash, |_| {})
}

/// Report a resolved name even if a later field is invalid. When the YAML
/// itself cannot be parsed we have no reliable name to match against disabled.
pub(crate) fn parse_skill_with_name(
    path: &Path,
    text: &str,
    hash: String,
    on_name: impl FnOnce(&str),
) -> Result<(SkillInfo, Vec<SkillDiagnostic>), SkillError> {
    let normalized = normalize_text(text);
    let (frontmatter, body) = split_frontmatter(&normalized)?;
    let mut diagnostics = Vec::new();
    let mut raw_name = None;
    let mut description = None;
    let mut user_invocable = true;
    let mut disable_model_invocation = false;
    let mut argument_hint = None;

    let metadata = frontmatter
        .as_deref()
        .map(|yaml| parse_mapping(path, yaml))
        .transpose()?;
    if let Some(mapping) = metadata.as_ref() {
        diagnostics.extend(field_diagnostics(path, mapping));
        if mapping_get(mapping, "name").is_some() {
            let value = optional_string(mapping, "name")?.unwrap_or_default();
            if !value.is_empty() {
                raw_name = Some(value);
            }
        }
    }
    let name = select_skill_name(raw_name.as_deref(), path);
    if let Ok(name) = &name {
        on_name(name);
    }
    if let Some(mapping) = metadata.as_ref() {
        match optional_string(mapping, "description")? {
            None => {}
            Some(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(SkillError::InvalidMetadata("empty description".into()));
                }
                description = Some(truncate_description(trimmed));
            }
        }
        if let Some(value) = optional_bool(mapping, "user-invocable")? {
            user_invocable = value;
        }
        if let Some(value) = optional_bool(mapping, "disable-model-invocation")? {
            disable_model_invocation = value;
        }
        argument_hint = optional_string(mapping, "argument-hint")?
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
    }

    let name = name?;
    let description = match description {
        Some(description) => description,
        None => {
            let paragraph = first_paragraph(&body);
            if paragraph.is_empty() {
                return Err(SkillError::InvalidMetadata("empty description".into()));
            }
            truncate_description(&paragraph)
        }
    };

    let base_directory = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.to_path_buf());
    Ok((
        SkillInfo {
            name,
            description,
            path: path.to_path_buf(),
            base_directory,
            model_base_directory: String::new(),
            source: String::new(),
            model_source: String::new(),
            hash,
            enabled: true,
            user_invocable,
            disable_model_invocation,
            argument_hint,
        },
        diagnostics,
    ))
}

fn normalize_text(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn split_frontmatter(text: &str) -> Result<(Option<String>, String), SkillError> {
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
        return Err(SkillError::InvalidMetadata(
            "unclosed YAML frontmatter".into(),
        ));
    }
    let body: Vec<&str> = lines.collect();
    Ok((Some(yaml), body.join("\n")))
}

fn find_closing_quote_on_line(bytes: &[u8], open_idx: usize, quote: u8) -> Option<usize> {
    let mut j = open_idx + 1;
    let mut escaped = false;
    while j < bytes.len() && !matches!(bytes[j], b'\n' | b'\r') {
        let b = bytes[j];
        if quote == b'\'' {
            if b == b'\'' {
                if bytes.get(j + 1) == Some(&b'\'') {
                    j += 2;
                    continue;
                }
                return Some(j);
            }
        } else if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn reject_yaml_aliases(yaml: &str) -> Result<(), String> {
    let bytes = yaml.as_bytes();
    let mut anchors = std::collections::HashSet::new();
    let mut aliases = Vec::new();
    let mut i = 0usize;
    let mut in_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        let token_boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b':' | b'[' | b'{' | b',' | b'-' | b'?'
            );
        match b {
            b'\'' | b'"' if token_boundary => {
                if let Some(close) = find_closing_quote_on_line(bytes, i, b) {
                    i = close + 1;
                    continue;
                }
            }
            b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r') => {
                in_comment = true;
            }
            b'&' | b'*' if token_boundary => {
                let mut end = i + 1;
                while end < bytes.len()
                    && !matches!(
                        bytes[end],
                        b' ' | b'\t'
                            | b'\n'
                            | b'\r'
                            | b','
                            | b']'
                            | b'}'
                            | b'['
                            | b'{'
                            | b':'
                            | b'#'
                    )
                {
                    end += 1;
                }
                if end > i + 1 {
                    let name = &yaml[i + 1..end];
                    if b == b'&' {
                        anchors.insert(name);
                        if anchors.len() > 16 {
                            return Err(
                                "YAML anchors and aliases are not supported in skill frontmatter"
                                    .into(),
                            );
                        }
                    } else {
                        aliases.push(name);
                    }
                    i = end;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }

    if aliases.iter().any(|name| anchors.contains(name)) {
        return Err("YAML anchors and aliases are not supported in skill frontmatter".into());
    }
    Ok(())
}

fn parse_mapping(path: &Path, yaml: &str) -> Result<Mapping, SkillError> {
    if yaml.trim().is_empty() {
        return Ok(Mapping::new());
    }
    reject_yaml_aliases(yaml).map_err(|msg| {
        SkillError::InvalidMetadata(format!(
            "{}: invalid YAML frontmatter: {msg}",
            path.display()
        ))
    })?;
    let value: Value = serde_yaml_ng::from_str(yaml).map_err(|err| {
        SkillError::InvalidMetadata(format!(
            "{}: invalid YAML frontmatter: {err}",
            path.display()
        ))
    })?;
    match value {
        Value::Mapping(mapping) => Ok(mapping),
        Value::Null => Ok(Mapping::new()),
        _ => Err(SkillError::InvalidMetadata(format!(
            "{}: frontmatter must be a YAML mapping",
            path.display()
        ))),
    }
}

fn field_diagnostics(path: &Path, mapping: &Mapping) -> Vec<SkillDiagnostic> {
    let mut diagnostics = Vec::new();
    for key in mapping.keys() {
        let Some(name) = key.as_str() else {
            continue;
        };
        if KNOWN_FIELDS.contains(&name) {
            continue;
        }
        if EXECUTION_FIELDS.contains(&name) {
            diagnostics.push(SkillDiagnostic {
                path: path.to_path_buf(),
                kind: SkillDiagnosticKind::UnsupportedExecution,
                message: format!("execution field '{name}' is not applied in this release"),
            });
        } else {
            diagnostics.push(SkillDiagnostic {
                path: path.to_path_buf(),
                kind: SkillDiagnosticKind::UnknownField,
                message: format!("unknown field '{name}'"),
            });
        }
    }
    diagnostics
}

fn mapping_get<'a>(mapping: &'a Mapping, key: &str) -> Option<&'a Value> {
    mapping.get(Value::String(key.to_string()))
}

fn optional_string(mapping: &Mapping, key: &str) -> Result<Option<String>, SkillError> {
    match mapping_get(mapping, key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(SkillError::InvalidMetadata(format!(
            "field '{key}' must be a string"
        ))),
    }
}

fn optional_bool(mapping: &Mapping, key: &str) -> Result<Option<bool>, SkillError> {
    match mapping_get(mapping, key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(SkillError::InvalidMetadata(format!(
            "field '{key}' must be a boolean"
        ))),
    }
}

pub fn normalize_skill_name(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() {
            c
        } else {
            '-'
        };
        if c == '-' && result.ends_with('-') {
            continue;
        }
        result.push(c);
    }
    result.trim_matches('-').to_string()
}

fn select_skill_name(frontmatter: Option<&str>, path: &Path) -> Result<String, SkillError> {
    let dir_raw = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    for raw in [frontmatter, dir_raw].into_iter().flatten() {
        let normalized = normalize_skill_name(raw);
        if is_valid_skill_name(&normalized) {
            return Ok(normalized);
        }
    }
    if frontmatter.is_none() && dir_raw.is_none() {
        return Err(SkillError::InvalidName(
            "skill name is missing and path has no directory".into(),
        ));
    }
    let raw = frontmatter.or(dir_raw).unwrap_or("");
    Err(SkillError::InvalidName(format!(
        "invalid skill name '{raw}'"
    )))
}

fn is_valid_skill_name(name: &str) -> bool {
    let len = name.len();
    (1..=MAX_SKILL_NAME_LEN).contains(&len)
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn first_paragraph(body: &str) -> String {
    let mut lines = Vec::new();
    let mut started = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if !started {
            if trimmed.is_empty() || is_atx_heading(trimmed) {
                continue;
            }
            started = true;
            lines.push(trimmed);
            continue;
        }
        if trimmed.is_empty() || is_atx_heading(trimmed) {
            break;
        }
        lines.push(trimmed);
    }
    lines.join("\n")
}

fn is_atx_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && line.as_bytes().get(hashes) == Some(&b' ')
}

fn truncate_description(text: &str) -> String {
    text.chars().take(MAX_SKILL_DESCRIPTION_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_alias_bomb_is_rejected_while_prose_ampersand_and_star_parse() {
        let bomb = "---\ndescription: test\na: &a [\"lol\",\"lol\"]\nb: &b [*a,*a]\n---\nbody\n";
        assert!(matches!(
            parse_skill_with_diagnostics(Path::new("/tmp/SKILL.md"), bomb, "h".into()),
            Err(SkillError::InvalidMetadata(_))
        ));

        let bomb_after_apostrophe =
            "---\ndescription: don't\na: &a [\"lol\",\"lol\"]\nb: &b [*a,*a]\n---\nbody\n";
        assert!(matches!(
            parse_skill_with_diagnostics(
                Path::new("/tmp/SKILL.md"),
                bomb_after_apostrophe,
                "h".into()
            ),
            Err(SkillError::InvalidMetadata(_))
        ));

        let flow_bomb = "---\na: {&a k: \"lol\"}\nb: [*a,*a]\n---\nbody\n";
        assert!(matches!(
            parse_skill_with_diagnostics(Path::new("/tmp/SKILL.md"), flow_bomb, "h".into()),
            Err(SkillError::InvalidMetadata(_))
        ));

        let prose = "---\ndescription: \"don't *panic* & keep safe\"\n---\nbody\n";
        let (info, _) =
            parse_skill_with_diagnostics(Path::new("/tmp/SKILL.md"), prose, "h".into()).unwrap();
        assert_eq!(info.description, "don't *panic* & keep safe");
    }
}
