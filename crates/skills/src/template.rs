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
    let mut out = String::with_capacity(body.len().min(MAX_SKILL_FILE_BYTES));
    let mut rest = body;
    let mut saw_arguments = false;
    while let Some((idx, token, replacement)) = next_token(rest, args, skill_dir.as_ref()) {
        if out
            .len()
            .saturating_add(idx)
            .saturating_add(replacement.len())
            > MAX_SKILL_FILE_BYTES
        {
            return Err(SkillError::Limit(format!(
                "expanded skill content exceeds {MAX_SKILL_FILE_BYTES} bytes"
            )));
        }
        out.push_str(&rest[..idx]);
        out.push_str(replacement);
        rest = &rest[idx + token.len()..];
        if token == ARGUMENTS_TOKEN {
            saw_arguments = true;
        }
    }
    if out.len().saturating_add(rest.len()) > MAX_SKILL_FILE_BYTES {
        return Err(SkillError::Limit(format!(
            "expanded skill content exceeds {MAX_SKILL_FILE_BYTES} bytes"
        )));
    }
    out.push_str(rest);

    if !saw_arguments && !args.is_empty() {
        let extra =
            usize::from(!out.is_empty() && !out.ends_with('\n')) + "ARGUMENTS: ".len() + args.len();
        if out.len().saturating_add(extra) > MAX_SKILL_FILE_BYTES {
            return Err(SkillError::Limit(format!(
                "expanded skill content exceeds {MAX_SKILL_FILE_BYTES} bytes"
            )));
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("ARGUMENTS: ");
        out.push_str(args);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_expansion_aborts_immediately_at_max_bytes() {
        let body = "$ARGUMENTS ".repeat(1_000);
        let args = "x".repeat(MAX_SKILL_ARGS_BYTES);
        let err = expand_template(&body, &args, Path::new("/tmp/skill")).unwrap_err();
        assert!(matches!(err, SkillError::Limit(_)));
    }
}
