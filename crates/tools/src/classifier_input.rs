use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};

use crate::deferred::{resolve_registered_tool_name, ToolNameResolution};
use crate::registry::ToolSnapshot;
use crate::tool::ClassifierProjection;

pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_STRING_CHARS: usize = 2_000;
pub const MAX_TOTAL_CHARS: usize = 16_000;
pub const MAX_DEPTH: usize = 8;
pub const MAX_ENTRIES: usize = 64;

const ENTRY_OVERHEAD: usize = 2 * MAX_DEPTH + 8;
const CONTAINER_OVERHEAD: usize = 2 * MAX_DEPTH + 4;
const REDACTED: &str = "[REDACTED]";

/// Untrusted server-declared tool behaviour hints forwarded to the approval classifier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct McpToolHints {
    pub read_only_hint: Option<bool>,
    pub destructive_hint: Option<bool>,
    pub idempotent_hint: Option<bool>,
    pub open_world_hint: Option<bool>,
}

impl McpToolHints {
    pub fn is_empty(&self) -> bool {
        self.read_only_hint.is_none()
            && self.destructive_hint.is_none()
            && self.idempotent_hint.is_none()
            && self.open_world_hint.is_none()
    }
}

static PEM_PRIVATE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:\s*(?:Proc-Type:\s*[0-9]+,[A-Z0-9_-]+|DEK-Info:\s*[A-Za-z0-9_-]+,[0-9A-Fa-f]+))*[A-Za-z0-9+/=\s]*-----END [A-Z0-9 ]*PRIVATE KEY-----",
    )
    .expect("valid PEM regex")
});

static URL_USERINFO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([a-zA-Z][a-zA-Z0-9+.-]*://)([^\s/@"'<>`$(){};|&\\]*:[^\s/@"'<>`$(){};|&\\]*)@"#)
        .expect("valid URL userinfo regex")
});

static AUTH_SCHEME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(bearer|basic)[ \t]+([^\s"';,()\[\]{}<>`\\|&]+)"#)
        .expect("valid auth scheme regex")
});

static ENV_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:^|(?P<prefix>[^A-Za-z0-9_]))(?P<key>[A-Za-z_][A-Za-z0-9_-]*)=(?P<val>"[^"]*"|'[^']*'|[^\s"'`;&|()<>]+)"#,
    )
    .expect("valid assignment regex")
});

static TOKEN_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:^|(?P<prefix>[^A-Za-z0-9_-]))(?P<tok>sk-ant-[A-Za-z0-9_-]{4,}|sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{6,}|gh[pousr]_[A-Za-z0-9_]{6,}|github_pat_[A-Za-z0-9_]{6,}|glpat-[A-Za-z0-9_-]{6,}|xox[baprs]-[A-Za-z0-9-]{6,}|(?:AKIA|ASIA)[0-9A-Z]{8,}|AIza[0-9A-Za-z_-]{20,}|eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})"#,
    )
    .expect("valid token prefix regex")
});

static HEADER_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|(?P<prefix>[^A-Za-z0-9_"-]))(?P<key>x-api-key|x-auth-token|api-key|authorization|proxy-authorization)[ \t]*:[ \t]*(?P<val>[^\s"'`;&|()<>\\]+)"#,
    )
    .expect("valid header regex")
});

static INLINE_JSON_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""(?P<key>[A-Za-z0-9_-]+)"\s*:\s*"(?P<val>[^"\\]*(?:\\.[^"\\]*)*)""#)
        .expect("valid inline JSON secret regex")
});

fn strip_control_chars(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn strip_control_chars_multiline(raw: &str) -> (String, bool) {
    let normalized = raw.replace("\r\n", "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut had_disallowed = false;
    for ch in normalized.chars() {
        if matches!(ch, '\n' | '\t') {
            out.push(ch);
        } else if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            had_disallowed = true;
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    (out, had_disallowed)
}

fn prefix_char_bytes(s: &str, max_chars: usize) -> usize {
    s.char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(idx, _)| idx)
}

fn bound_clean_text(
    cleaned: String,
    max_chars: usize,
    force_truncated: bool,
) -> ClassifierProjection {
    let total_chars = cleaned.chars().count();
    if total_chars <= max_chars {
        return ClassifierProjection {
            text: cleaned,
            truncated: force_truncated,
        };
    }
    let cut_bytes = prefix_char_bytes(&cleaned, max_chars);
    let omitted = total_chars - max_chars;
    ClassifierProjection {
        text: format!("{}…[truncated {} chars]", &cleaned[..cut_bytes], omitted),
        truncated: true,
    }
}

/// Strip control characters and bound `raw` to `max_chars` Unicode scalar values.
pub fn bounded_text(raw: &str, max_chars: usize) -> ClassifierProjection {
    bound_clean_text(strip_control_chars(raw), max_chars, false)
}

/// Redact sensitive content, strip control characters, and bound to `max_chars` scalar values.
pub fn redact_and_bound(raw: &str, max_chars: usize) -> ClassifierProjection {
    let redacted = redact_sensitive_text(raw);
    bound_clean_text(redacted, max_chars, false)
}

/// Redact sensitive content while preserving newlines/tabs for line-sensitive inputs like shell
/// commands. Any other control character (bare `\r`, `\0`, ANSI escapes) replaces with `' '`
/// and marks `truncated = true` so manual review is required.
/// If a shell secret pattern contains substitution/newline syntax that would distort command
/// semantics if redacted, the raw command text is kept and `truncated = true` is set.
pub fn redact_and_bound_multiline(raw: &str, max_chars: usize) -> ClassifierProjection {
    let (cleaned, had_control) = strip_control_chars_multiline(raw);
    let (redacted, unsafe_shell_redaction) = redact_sensitive_patterns_checked(&cleaned, true);
    bound_clean_text(redacted, max_chars, had_control || unsafe_shell_redaction)
}

fn split_key_tokens(key: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = key.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '_' || ch == '-' {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).copied();
        let next = chars.get(idx + 1).copied();
        let camel_boundary = ch.is_ascii_uppercase()
            && prev.is_some_and(|p| {
                p.is_ascii_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()))
            });
        if camel_boundary && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        for lower in ch.to_lowercase() {
            current.push(lower);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn is_sensitive_key_with_exact(key: &str, allow_bare_key: bool) -> bool {
    let tokens = split_key_tokens(key);
    if tokens.is_empty() {
        return false;
    }
    let normalized = tokens.concat();
    if matches!(
        normalized.as_str(),
        "maxtoken" | "maxtokens" | "tokencount" | "inputtokens" | "outputtokens" | "totaltokens"
    ) {
        return false;
    }
    if allow_bare_key && normalized == "key" {
        return true;
    }
    if matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "passphrase"
            | "secret"
            | "secrets"
            | "token"
            | "apikey"
            | "accesskey"
            | "privatekey"
            | "secretkey"
            | "clientsecret"
            | "authorization"
            | "proxyauthorization"
            | "cookie"
            | "cookies"
            | "setcookie"
            | "credential"
            | "credentials"
            | "sessionkey"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "authtoken"
            | "bearertoken"
            | "csrftoken"
            | "xsrftoken"
            | "signingkey"
            | "encryptionkey"
            | "masterkey"
            | "sshkey"
            | "gpgkey"
            | "authheader"
            | "xapikey"
            | "xauthtoken"
    ) {
        return true;
    }
    if tokens.len() >= 2 {
        let last = tokens[tokens.len() - 1].as_str();
        return matches!(
            last,
            "secret"
                | "secrets"
                | "token"
                | "password"
                | "passwd"
                | "passphrase"
                | "credential"
                | "credentials"
                | "key"
                | "cookie"
                | "authorization"
        );
    }
    false
}

fn is_sensitive_json_key(key: &str) -> bool {
    is_sensitive_key_with_exact(key, false)
}

fn is_sensitive_assignment_key(key: &str) -> bool {
    is_sensitive_key_with_exact(key.trim_start_matches('-'), true)
}

fn looks_like_basic_credential(token: &str) -> bool {
    token.contains(':')
        || token.contains('=')
        || token.contains('+')
        || token.contains('/')
        || token.bytes().any(|b| b.is_ascii_digit())
        || (token.len() >= 8
            && token.bytes().any(|b| b.is_ascii_uppercase())
            && token.bytes().any(|b| b.is_ascii_lowercase()))
}

fn preceded_by_authorization(text: &str, match_start: usize) -> bool {
    let prefix = text[..match_start].trim_end_matches([' ', '\t', '"', '\'', ':', '=']);
    let lower = prefix.to_ascii_lowercase();
    lower.ends_with("authorization")
}

/// Strip control characters and redact common credential patterns while preserving context.
pub fn redact_sensitive_text(raw: &str) -> String {
    let text = strip_control_chars(raw);
    redact_sensitive_patterns(&text)
}

/// Normalize `\r\n` to `\n`, preserve `\n`/`\t`, replace other control chars with `' '`, and
/// redact credentials. Returns `(redacted, had_disallowed_control)`.
pub fn redact_sensitive_text_multiline(raw: &str) -> (String, bool) {
    let (cleaned, had_disallowed) = strip_control_chars_multiline(raw);
    let (redacted, _) = redact_sensitive_patterns_checked(&cleaned, false);
    (redacted, had_disallowed)
}

fn is_inside_shell_quotes(text: &str, byte_offset: usize) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in text[..byte_offset].chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' => in_single = true,
            '"' => in_double = true,
            _ => {}
        }
    }
    in_single || in_double
}

fn contains_shell_metachars_for_redaction(value: &str) -> bool {
    value.contains([
        '\n', '\r', ';', '|', '&', '<', '>', '(', ')', '$', '`', '\\', '\'', '"', ' ', '\t',
    ])
}

fn looks_like_multiline_prose_or_sql(value: &str) -> bool {
    if value.contains(['\n', '\r', ';']) {
        return true;
    }
    if value.contains([' ', '\t']) {
        let mut parts = value.split_whitespace();
        let Some(first) = parts.next() else {
            return false;
        };
        let Some(_second) = parts.next() else {
            return true;
        };
        return !(parts.next().is_none()
            && (first.eq_ignore_ascii_case("bearer") || first.eq_ignore_ascii_case("basic")));
    }
    false
}

fn pem_inner_body(matched: &str) -> &str {
    let after_begin = matched
        .split_once("PRIVATE KEY-----")
        .map(|(_, rest)| rest)
        .unwrap_or(matched);
    after_begin
        .rsplit_once("-----END ")
        .map(|(body, _)| body)
        .unwrap_or(after_begin)
}

fn redact_sensitive_patterns(text: &str) -> String {
    redact_sensitive_patterns_checked(text, false).0
}

fn redact_sensitive_patterns_checked(text: &str, shell_mode: bool) -> (String, bool) {
    let mut unsafe_shell_redaction = false;
    let text = PEM_PRIVATE_KEY_RE.replace_all(text, |caps: &Captures| {
        let full = caps.get(0).expect("full match").as_str();
        if shell_mode {
            let body = pem_inner_body(full);
            if body.contains([
                '\n', '\r', ' ', '\t', ';', '|', '&', '$', '`', '\\', '\'', '"', '(', ')', '<', '>',
            ]) {
                unsafe_shell_redaction = true;
                return full.to_string();
            }
        }
        REDACTED.to_string()
    });
    if shell_mode && text.contains("PRIVATE KEY-----") {
        let mut rest = text.as_ref();
        while let Some(begin_rel) = rest.find("-----BEGIN ") {
            let after_begin = &rest[begin_rel..];
            if let Some(hdr_end) = after_begin.find("PRIVATE KEY-----") {
                let after_hdr = &after_begin[hdr_end + "PRIVATE KEY-----".len()..];
                if let Some(end_rel) = after_hdr.find("-----END ") {
                    let body = &after_hdr[..end_rel];
                    if body.contains([
                        '\n', '\r', ' ', '\t', ';', '|', '&', '$', '`', '\\', '\'', '"', '(', ')',
                        '<', '>',
                    ]) {
                        unsafe_shell_redaction = true;
                        break;
                    }
                    rest = &after_hdr[end_rel + "-----END ".len()..];
                    continue;
                }
            }
            break;
        }
    }
    let text = URL_USERINFO_RE.replace_all(&text, format!("$1{REDACTED}@"));
    let text_snapshot = text.into_owned();
    let text = AUTH_SCHEME_RE.replace_all(&text_snapshot, |caps: &Captures| {
        let full = caps.get(0).expect("full match");
        let scheme = &caps[1];
        let token = &caps[2];
        if token == REDACTED {
            return full.as_str().to_string();
        }
        if shell_mode
            && (token.contains(['$', ';', '|', '&', '`', '\\', '<', '>', '(', ')'])
                || text_snapshot[full.end()..].starts_with(['|', '&', '\\']))
        {
            unsafe_shell_redaction = true;
            return full.as_str().to_string();
        }
        if token.contains('$') && token.starts_with('$') {
            return full.as_str().to_string();
        }
        if scheme.eq_ignore_ascii_case("bearer") {
            let lowercase_stop = scheme == "bearer"
                && matches!(
                    token.to_ascii_lowercase().as_str(),
                    "of" | "the"
                        | "a"
                        | "an"
                        | "to"
                        | "for"
                        | "in"
                        | "on"
                        | "is"
                        | "with"
                        | "at"
                        | "by"
                );
            if !lowercase_stop {
                return format!("{scheme} {REDACTED}");
            }
        } else if looks_like_basic_credential(token)
            || preceded_by_authorization(&text_snapshot, full.start())
        {
            return format!("{scheme} {REDACTED}");
        }
        full.as_str().to_string()
    });
    let env_snapshot = text.into_owned();
    let text = ENV_ASSIGNMENT_RE.replace_all(&env_snapshot, |caps: &Captures| {
        let full = caps.get(0).expect("full match");
        let prefix = caps.name("prefix").map_or("", |m| m.as_str());
        let key = &caps["key"];
        let val = &caps["val"];
        let is_quoted = (val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\''));
        let inner = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(val);
        if inner != REDACTED && is_sensitive_assignment_key(key) {
            if shell_mode {
                let key_start = caps.name("key").map_or(full.start(), |m| m.start());
                if contains_shell_metachars_for_redaction(inner)
                    || (is_quoted && is_inside_shell_quotes(&env_snapshot, key_start))
                {
                    unsafe_shell_redaction = true;
                    return full.as_str().to_string();
                }
            } else if looks_like_multiline_prose_or_sql(inner) {
                return full.as_str().to_string();
            }
            format!("{prefix}{key}={REDACTED}")
        } else {
            full.as_str().to_string()
        }
    });
    let text = TOKEN_PREFIX_RE.replace_all(&text, |caps: &Captures| {
        let prefix = caps.name("prefix").map_or("", |m| m.as_str());
        format!("{prefix}{REDACTED}")
    });
    let header_snapshot = text.into_owned();
    let text = HEADER_SECRET_RE.replace_all(&header_snapshot, |caps: &Captures| {
        let full = caps.get(0).expect("full match");
        let prefix = caps.name("prefix").map_or("", |m| m.as_str());
        let key = &caps["key"];
        let val = &caps["val"];
        if val == REDACTED
            || val.eq_ignore_ascii_case("bearer")
            || val.eq_ignore_ascii_case("basic")
        {
            full.as_str().to_string()
        } else if shell_mode
            && (contains_shell_metachars_for_redaction(val)
                || header_snapshot[full.end()..].starts_with(['|', '&', '\\']))
        {
            unsafe_shell_redaction = true;
            full.as_str().to_string()
        } else if !shell_mode && val.contains('$') && val.starts_with('$') {
            full.as_str().to_string()
        } else {
            format!("{prefix}{key}: {REDACTED}")
        }
    });
    let json_snapshot = text.into_owned();
    let out = INLINE_JSON_SECRET_RE
        .replace_all(&json_snapshot, |caps: &Captures| {
            let full = caps.get(0).expect("full match");
            let key = &caps["key"];
            let val = &caps["val"];
            if !val.is_empty() && val != REDACTED && is_sensitive_json_key(key) {
                if shell_mode {
                    if contains_shell_metachars_for_redaction(val)
                        || is_inside_shell_quotes(&json_snapshot, full.start())
                    {
                        unsafe_shell_redaction = true;
                        return full.as_str().to_string();
                    }
                } else if looks_like_multiline_prose_or_sql(val) {
                    return full.as_str().to_string();
                }
                format!("\"{key}\":\"{REDACTED}\"")
            } else {
                full.as_str().to_string()
            }
        })
        .into_owned();
    (out, unsafe_shell_redaction)
}

fn mask_sensitive_field_value(val: &Value) -> Value {
    match val {
        Value::Null => Value::Null,
        Value::String(s) if s.is_empty() => Value::String(String::new()),
        Value::Array(items) if items.is_empty() => Value::Array(Vec::new()),
        Value::Object(map) if map.is_empty() => Value::Object(Map::new()),
        _ => Value::String(REDACTED.to_string()),
    }
}

/// Recursively mask sensitive JSON fields and redact retained strings while preserving `\n`/`\t`.
/// Returns `(masked_value, had_issue)` where `had_issue` is true if any string held disallowed
/// control chars or object key cleaning caused a key collision / stripped control chars.
pub fn mask_sensitive_json_preserving_newlines(value: &Value) -> (Value, bool) {
    match value {
        Value::Null => (Value::Null, false),
        Value::Bool(b) => (Value::Bool(*b), false),
        Value::Number(n) => (Value::Number(n.clone()), false),
        Value::String(s) => {
            let (redacted, had_disallowed) = redact_sensitive_text_multiline(s);
            (Value::String(redacted), had_disallowed)
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            let mut had_issue = false;
            for item in items {
                let (masked, item_issue) = mask_sensitive_json_preserving_newlines(item);
                had_issue |= item_issue;
                out.push(masked);
            }
            (Value::Array(out), had_issue)
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            let mut had_issue = false;
            for (key, val) in map {
                let clean_key = redact_sensitive_text(key);
                if key
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
                {
                    had_issue = true;
                }
                let final_key = if out.contains_key(&clean_key) {
                    had_issue = true;
                    unique_key(&out, &clean_key)
                } else {
                    clean_key
                };
                let masked_val = if is_sensitive_json_key(key) {
                    mask_sensitive_field_value(val)
                } else {
                    let (masked, val_issue) = mask_sensitive_json_preserving_newlines(val);
                    had_issue |= val_issue;
                    masked
                };
                out.insert(final_key, masked_val);
            }
            (Value::Object(out), had_issue)
        }
    }
}

/// Recursively mask sensitive JSON fields regardless of value prefix and redact retained strings.
pub fn mask_sensitive_json(value: &Value) -> Value {
    mask_sensitive_json_preserving_newlines(value).0
}

struct ProjectionBudget {
    remaining: isize,
    truncated: bool,
}

fn charge(budget: &mut ProjectionBudget, chars: usize) {
    budget.remaining -= chars as isize;
}

fn marker(budget: &mut ProjectionBudget, text: &str) -> String {
    budget.truncated = true;
    charge(budget, text.chars().count());
    text.to_string()
}

fn json_encoded_char_len(s: &str) -> usize {
    serde_json::to_string(s).map_or_else(|_| s.chars().count() + 2, |enc| enc.chars().count())
}

fn fit_string(raw: &str, limit: usize, budget: &mut ProjectionBudget) -> String {
    let (cleaned, had_disallowed) = strip_control_chars_multiline(raw);
    if had_disallowed {
        budget.truncated = true;
    }
    fit_clean_string(cleaned, limit, budget)
}

fn fit_clean_string(cleaned: String, limit: usize, budget: &mut ProjectionBudget) -> String {
    let encoded_len = json_encoded_char_len(&cleaned);
    if encoded_len.saturating_sub(2) <= limit {
        charge(budget, encoded_len);
        return cleaned;
    }
    budget.truncated = true;
    let total_chars = cleaned.chars().count();
    let mut keep = total_chars.min(limit);
    let mut cut = &cleaned[..prefix_char_bytes(&cleaned, keep)];
    let mut cut_encoded_len = json_encoded_char_len(cut);
    while keep > 0 && cut_encoded_len.saturating_sub(2) > limit {
        let inner_len = cut_encoded_len.saturating_sub(2).max(1);
        let proportional = (keep * limit) / inner_len;
        keep = (keep - 1).min(proportional);
        cut = &cleaned[..prefix_char_bytes(&cleaned, keep)];
        cut_encoded_len = json_encoded_char_len(cut);
    }
    let omitted = total_chars.saturating_sub(cut.chars().count());
    let note = format!("…[truncated {omitted} chars]");
    charge(budget, cut_encoded_len + note.chars().count());
    format!("{cut}{note}")
}

fn string_limit(budget: &ProjectionBudget) -> usize {
    budget.remaining.max(0).min(MAX_STRING_CHARS as isize) as usize
}

fn fit_name(name: &str, budget: &mut ProjectionBudget) -> String {
    let limit = budget.remaining.max(0).min(MAX_NAME_CHARS as isize) as usize;
    fit_clean_string(strip_control_chars(name), limit, budget)
}

fn unique_key(out: &Map<String, Value>, wanted: &str) -> String {
    let mut key = wanted.to_string();
    while out.contains_key(&key) {
        key.push('…');
    }
    key
}

fn project_value(value: &Value, depth: usize, budget: &mut ProjectionBudget) -> Value {
    if budget.remaining <= 0 {
        return Value::String(marker(budget, "[omitted: argument budget exhausted]"));
    }
    match value {
        Value::String(s) => Value::String(fit_string(s, string_limit(budget), budget)),
        Value::Null => {
            charge(budget, 4);
            Value::Null
        }
        Value::Bool(b) => {
            charge(budget, if *b { 4 } else { 5 });
            Value::Bool(*b)
        }
        Value::Number(n) => {
            charge(budget, n.to_string().chars().count());
            Value::Number(n.clone())
        }
        Value::Array(items) => {
            if depth >= MAX_DEPTH {
                return Value::String(marker(budget, "[omitted: nesting too deep]"));
            }
            charge(budget, CONTAINER_OVERHEAD);
            let mut out = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let left = items.len() - i;
                if i >= MAX_ENTRIES {
                    out.push(Value::String(marker(
                        budget,
                        &format!("[omitted: {left} more entries]"),
                    )));
                    break;
                }
                if budget.remaining <= 0 {
                    out.push(Value::String(marker(
                        budget,
                        &format!("[omitted: {left} more entries, argument budget exhausted]"),
                    )));
                    break;
                }
                charge(budget, ENTRY_OVERHEAD);
                out.push(project_value(item, depth + 1, budget));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            if depth >= MAX_DEPTH {
                return Value::String(marker(budget, "[omitted: nesting too deep]"));
            }
            charge(budget, CONTAINER_OVERHEAD);
            let mut out = Map::new();
            for (i, (key, item)) in map.iter().enumerate() {
                let left = map.len() - i;
                if i >= MAX_ENTRIES {
                    let omitted_key = unique_key(&out, "…");
                    out.insert(
                        omitted_key,
                        Value::String(marker(budget, &format!("[omitted: {left} more keys]"))),
                    );
                    break;
                }
                if budget.remaining <= 0 {
                    let omitted_key = unique_key(&out, "…");
                    out.insert(
                        omitted_key,
                        Value::String(marker(
                            budget,
                            &format!("[omitted: {left} more keys, argument budget exhausted]"),
                        )),
                    );
                    break;
                }
                charge(budget, ENTRY_OVERHEAD);
                let fitted_key = fit_string(key, string_limit(budget), budget);
                let projected_key = unique_key(&out, &fitted_key);
                out.insert(projected_key, project_value(item, depth + 1, budget));
            }
            Value::Object(out)
        }
    }
}

fn project_mcp_arguments_with_budget(args: &Value, budget: &mut ProjectionBudget) -> (Value, bool) {
    if !args.is_object() {
        return (Value::Object(Map::new()), !args.is_null());
    }
    let (masked, masked_issue) = mask_sensitive_json_preserving_newlines(args);
    if masked_issue {
        budget.truncated = true;
    }
    let projected = project_value(&masked, 0, budget);
    (projected, budget.truncated)
}

fn project_annotations(hints: &McpToolHints) -> Option<Value> {
    if hints.is_empty() {
        return None;
    }
    let mut map = Map::new();
    if let Some(v) = hints.read_only_hint {
        map.insert("readOnlyHint".into(), Value::Bool(v));
    }
    if let Some(v) = hints.destructive_hint {
        map.insert("destructiveHint".into(), Value::Bool(v));
    }
    if let Some(v) = hints.idempotent_hint {
        map.insert("idempotentHint".into(), Value::Bool(v));
    }
    if let Some(v) = hints.open_world_hint {
        map.insert("openWorldHint".into(), Value::Bool(v));
    }
    Some(Value::Object(map))
}

/// Build a masked and strictly bounded JSON classifier projection for an MCP tool call.
pub fn build_mcp_classifier_input(
    server: &str,
    tool: &str,
    annotations: Option<&McpToolHints>,
    args: &Value,
) -> ClassifierProjection {
    let mut budget = ProjectionBudget {
        remaining: MAX_TOTAL_CHARS as isize,
        truncated: false,
    };
    let clean_server = redact_sensitive_text(server);
    let clean_tool = redact_sensitive_text(tool);
    let projected_server = fit_name(&clean_server, &mut budget);
    let projected_tool = fit_name(&clean_tool, &mut budget);
    let name_truncated = budget.truncated;
    budget.truncated = false;

    let (projected_args, args_truncated) = project_mcp_arguments_with_budget(args, &mut budget);

    let mut root = Map::new();
    root.insert("server".into(), Value::String(projected_server));
    root.insert("tool".into(), Value::String(projected_tool));
    if let Some(hints) = annotations.and_then(project_annotations) {
        root.insert("annotations".into(), hints);
    }
    root.insert("arguments".into(), projected_args);
    if args_truncated {
        root.insert("arguments_truncated".into(), Value::Bool(true));
    }
    if name_truncated {
        root.insert("name_truncated".into(), Value::Bool(true));
    }

    ClassifierProjection {
        text: Value::Object(root).to_string(),
        truncated: name_truncated || args_truncated,
    }
}

pub(crate) fn fail_closed_tool_call_target(name: &str) -> ClassifierProjection {
    let target = redact_and_bound(name.trim(), MAX_NAME_CHARS);
    ClassifierProjection {
        text: serde_json::json!({ "target": target.text }).to_string(),
        truncated: target.truncated,
    }
}

/// Unwrap at most one layer of `tool_call` to its registered target's `classifier_projection`.
/// Fails closed on nested `tool_call`, unknown/ambiguous target, or non-object arguments.
pub fn project_tool_call_classifier_input(
    tools: &ToolSnapshot,
    args: &Value,
) -> ClassifierProjection {
    let Some(raw_name) = args.get("name").and_then(Value::as_str) else {
        return ClassifierProjection::default();
    };
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return ClassifierProjection::default();
    }

    let target_name = match resolve_registered_tool_name(trimmed, tools) {
        ToolNameResolution::Exact(resolved) => resolved,
        ToolNameResolution::Ambiguous(_) | ToolNameResolution::NotFound => {
            return fail_closed_tool_call_target(trimmed);
        }
    };

    if matches!(target_name.as_str(), "tool_call" | "tool_search") {
        return fail_closed_tool_call_target(&target_name);
    }

    let Some(registered) = tools.get(&target_name) else {
        return fail_closed_tool_call_target(&target_name);
    };

    let target_args = match args.get("arguments") {
        None => Value::Object(Map::new()),
        Some(obj @ Value::Object(_)) => obj.clone(),
        Some(_) => return fail_closed_tool_call_target(&target_name),
    };

    registered.tool.classifier_projection(&target_args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redact_sensitive_text_handles_multiple_patterns_and_preserves_ordinary_text() {
        assert_eq!(
            redact_sensitive_text("echo basic setup && test \"$KEY\" = \"ok\""),
            "echo basic setup && test \"$KEY\" = \"ok\""
        );
        assert_eq!(
            redact_sensitive_text("curl -H 'Authorization: Basic dXNlcjpwYXNz' https://alice:hunter2@db.local:5432/v1?api_key=abc&page=2"),
            "curl -H 'Authorization: Basic [REDACTED]' https://[REDACTED]@db.local:5432/v1?api_key=[REDACTED]&page=2"
        );
        assert_eq!(
            redact_sensitive_text(
                "sk-ant-api03-123456 ghp_abcdef123456 glpat-abcdef123456 AKIAIOSFODNN7EXAMPLE"
            ),
            "[REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
        assert_eq!(
            redact_sensitive_text("Bearer sk-abc123"),
            "Bearer [REDACTED]"
        );
        // Idempotent when re-run
        let once = redact_sensitive_text("OPENAI_API_KEY=sk-1234567890 Bearer tok123");
        assert_eq!(redact_sensitive_text(&once), once);
    }

    #[test]
    fn mask_sensitive_json_masks_non_empty_primitives_and_preserves_empty() {
        let input = json!({
            "auth": {
                "password": "plain",
                "pin_secret": 1234,
                "auth_secret": true,
                "empty_token": "",
                "null_token": null,
                "max_tokens": 2048,
                "secret_name": "prod/db",
                "key": "s3/object/path"
            },
            "bearer_note": "Bearer sk-abc123"
        });
        let masked = mask_sensitive_json(&input);
        assert_eq!(masked["auth"]["password"], "[REDACTED]");
        assert_eq!(masked["auth"]["pin_secret"], "[REDACTED]");
        assert_eq!(masked["auth"]["auth_secret"], "[REDACTED]");
        assert_eq!(masked["auth"]["empty_token"], "");
        assert_eq!(masked["auth"]["null_token"], Value::Null);
        assert_eq!(masked["auth"]["max_tokens"], 2048);
        assert_eq!(masked["auth"]["secret_name"], "prod/db");
        assert_eq!(masked["auth"]["key"], "s3/object/path");
        assert_eq!(masked["bearer_note"], "Bearer [REDACTED]");
    }

    #[test]
    fn non_object_mcp_args_fail_closed_unless_null() {
        let null_proj = build_mcp_classifier_input("srv", "tool", None, &Value::Null);
        assert!(!null_proj.truncated);
        let arr_proj = build_mcp_classifier_input("srv", "tool", None, &json!(["secret"]));
        assert!(arr_proj.truncated);
        let parsed: Value = serde_json::from_str(&arr_proj.text).unwrap();
        assert_eq!(parsed["arguments"], json!({}));
        assert_eq!(parsed["arguments_truncated"], true);
    }
}
