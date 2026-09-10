use std::path::Path;

use crate::types::{SkillError, MAX_SKILL_ARGS_BYTES, MAX_SKILL_FILE_BYTES};

const ARGUMENTS_TOKEN: &str = "$ARGUMENTS";
const SKILL_DIR_TOKEN: &str = "${SKILL_DIR}";

pub fn expand_template(body: &str, args: &str, skill_dir: &Path) -> Result<String, SkillError> {
    if args.len() > MAX_SKILL_ARGS_BYTES {
        return Err(SkillError::Limit(format!(
            "skill args exceed {MAX_SKILL_ARGS_BYTES} bytes"
        )));
    }

    let skill_dir = skill_dir.to_string_lossy();
    let mut out = String::with_capacity(body.len() + args.len());
    let mut rest = body;
    let mut saw_arguments = false;
    while let Some((idx, token, replacement)) = next_token(rest, args, skill_dir.as_ref()) {
        out.push_str(&rest[..idx]);
        out.push_str(replacement);
        rest = &rest[idx + token.len()..];
        if token == ARGUMENTS_TOKEN {
            saw_arguments = true;
        }
    }
    out.push_str(rest);

    if !saw_arguments && !args.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("ARGUMENTS: ");
        out.push_str(args);
    }

    if out.len() > MAX_SKILL_FILE_BYTES {
        return Err(SkillError::Limit(format!(
            "expanded skill content exceeds {MAX_SKILL_FILE_BYTES} bytes"
        )));
    }
    Ok(out)
}

fn next_token<'a>(
    rest: &'a str,
    args: &'a str,
    skill_dir: &'a str,
) -> Option<(usize, &'static str, &'a str)> {
    let arguments_at = find_arguments(rest);
    let skill_dir_at = rest.find(SKILL_DIR_TOKEN);
    match (arguments_at, skill_dir_at) {
        (Some(left), Some(right)) if left <= right => Some((left, ARGUMENTS_TOKEN, args)),
        (Some(left), None) => Some((left, ARGUMENTS_TOKEN, args)),
        (_, Some(right)) => Some((right, SKILL_DIR_TOKEN, skill_dir)),
        (None, None) => None,
    }
}

fn find_arguments(text: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(rel) = text[start..].find(ARGUMENTS_TOKEN) {
        let abs = start + rel;
        let end = abs + ARGUMENTS_TOKEN.len();
        let follows_ident = text
            .as_bytes()
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'[');
        if !follows_ident {
            return Some(abs);
        }
        start = end;
    }
    None
}
