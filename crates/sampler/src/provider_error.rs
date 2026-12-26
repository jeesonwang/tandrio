use serde_json::Value;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NormalizedProviderError {
    pub code: Option<String>,
    pub message: Option<String>,
    /// Classification uses only provider fields, never echoed request data.
    hint: Option<String>,
    structured: bool,
}

impl NormalizedProviderError {
    /// An unknown JSON shape may consist entirely of a request echo. It can
    /// supply a diagnostic, but only plain text can double as a raw hint.
    pub fn classification<'a>(&'a self, body: &'a str) -> &'a str {
        self.hint
            .as_deref()
            .unwrap_or(if self.structured { "" } else { body })
    }
}

const MAX_DEPTH: u32 = 4;
pub(crate) const MAX_PROVIDER_ERROR_BODY_CHARS: usize = 4_000;

/// Cap a non-2xx body before it is stored or shown. The suffix matches the
/// provider-error truncation used by Pi.
pub(crate) fn truncate_provider_error_body(text: &str) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(MAX_PROVIDER_ERROR_BODY_CHARS).collect();
    let omitted = chars.count();
    if omitted == 0 {
        truncated
    } else {
        format!("{truncated}... [truncated {omitted} chars]")
    }
}

/// Extract a canonical code/message from provider error bodies, handling
/// nested `error` objects and gateways that wrap the upstream JSON error
/// as a string.
pub(crate) fn normalize_provider_error(body: &str) -> NormalizedProviderError {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return NormalizedProviderError::default();
    };
    let mut normalized = normalize_value(&value, 0);
    let mut hint = String::new();
    collect_error_fields(&value, 0, &mut hint);
    normalized.structured = true;
    normalized.hint = (!hint.trim().is_empty()).then_some(hint);
    normalized
}

fn collect_error_fields(value: &Value, depth: u32, hint: &mut String) {
    if depth > MAX_DEPTH {
        return;
    }
    match value {
        Value::Object(fields) => {
            for key in [
                "error",
                "errors",
                "code",
                "type",
                "message",
                "msg",
                "status",
                "fault",
                "faultstring",
                "error_message",
                "detail",
                "details",
                "reason",
                "description",
            ] {
                if let Some(field) = fields.get(key) {
                    collect_error_fields(field, depth + 1, hint);
                }
            }
        }
        Value::Array(fields) => {
            for field in fields {
                collect_error_fields(field, depth + 1, hint);
            }
        }
        Value::String(text) => {
            if let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(text) {
                collect_error_fields(&inner, depth + 1, hint);
            } else {
                if !hint.is_empty() {
                    hint.push('\n');
                }
                hint.push_str(text);
            }
        }
        _ => {}
    }
}

fn normalize_value(value: &Value, depth: u32) -> NormalizedProviderError {
    if depth > MAX_DEPTH {
        return NormalizedProviderError::default();
    }
    match value {
        Value::String(text) => {
            if let Ok(inner) = serde_json::from_str::<Value>(text) {
                if inner.is_object() {
                    return normalize_value(&inner, depth + 1);
                }
            }
            NormalizedProviderError {
                code: None,
                message: Some(text.clone()),
                ..Default::default()
            }
        }
        Value::Object(object) => {
            let mut normalized = match object.get("error") {
                Some(inner) => normalize_value(inner, depth + 1),
                None => NormalizedProviderError::default(),
            };
            if normalized.code.is_none() {
                normalized.code = object
                    .get("code")
                    .and_then(Value::as_str)
                    .or_else(|| object.get("type").and_then(Value::as_str))
                    // The Anthropic envelope's "type":"error" is not a code.
                    .filter(|code| *code != "error")
                    .map(str::to_string);
            }
            if normalized.message.is_none() {
                normalized.message = object
                    .get("message")
                    .or_else(|| object.get("error_message"))
                    .or_else(|| object.get("msg"))
                    .or_else(|| object.get("faultstring"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            normalized
        }
        _ => NormalizedProviderError::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_shape() {
        let body = r#"{"error":{"message":"context_length_exceeded: too many tokens","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
        let norm = normalize_provider_error(body);
        assert_eq!(norm.code.as_deref(), Some("context_length_exceeded"));
        assert!(norm.message.unwrap().contains("too many tokens"));
    }

    #[test]
    fn parses_anthropic_shape() {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#;
        let norm = normalize_provider_error(body);
        assert_eq!(norm.code.as_deref(), Some("invalid_request_error"));
        assert_eq!(norm.message.as_deref(), Some("prompt is too long"));
    }

    #[test]
    fn null_provider_code_falls_back_to_authentication_type() {
        let missing = normalize_provider_error(
            r#"{"error":{"type":"authentication_error","message":"rejected"}}"#,
        );
        let null = normalize_provider_error(
            r#"{"error":{"code":null,"type":"authentication_error","message":"rejected"}}"#,
        );
        assert_eq!(missing.code.as_deref(), Some("authentication_error"));
        assert_eq!(null, missing);
    }

    #[test]
    fn non_string_code_uses_type_without_promoting_error_envelope() {
        for code in ["42", "true", "{}", "[]"] {
            let body = format!(
                r#"{{"error":{{"code":{code},"type":"authentication_error","message":"rejected"}}}}"#
            );
            let normalized = normalize_provider_error(&body);
            assert_eq!(normalized.code.as_deref(), Some("authentication_error"));
        }
        let envelope = normalize_provider_error(r#"{"code":null,"type":"error"}"#);
        assert_eq!(envelope.code, None);
    }

    #[test]
    fn envelope_type_error_does_not_leak_as_code() {
        let body = r#"{"type":"error","error":{"message":"boom"}}"#;
        let norm = normalize_provider_error(body);
        assert_eq!(norm.code, None);
        assert_eq!(norm.message.as_deref(), Some("boom"));
    }

    #[test]
    fn unwraps_gateway_string_wrapped_error() {
        let body = r#"{"error":"{\"code\":\"prompt_too_long\",\"message\":\"maximum context length exceeded\"}"}"#;
        let norm = normalize_provider_error(body);
        assert_eq!(norm.code.as_deref(), Some("prompt_too_long"));
        assert!(norm.message.unwrap().contains("maximum context length"));
    }

    #[test]
    fn unwraps_nested_object_error() {
        let body = r#"{"error":{"error":{"code":"context_window_exceeded"}}}"#;
        let norm = normalize_provider_error(body);
        assert_eq!(norm.code.as_deref(), Some("context_window_exceeded"));
    }

    #[test]
    fn top_level_code_is_used() {
        let body = r#"{"code":"rate_limited","message":"slow down"}"#;
        let norm = normalize_provider_error(body);
        assert_eq!(norm.code.as_deref(), Some("rate_limited"));
        assert_eq!(norm.message.as_deref(), Some("slow down"));
    }

    #[test]
    fn non_json_body_returns_default() {
        let norm = normalize_provider_error("<html>Bad Gateway</html>");
        assert_eq!(norm, NormalizedProviderError::default());
    }

    #[test]
    fn plain_string_error_is_message_only() {
        let norm = normalize_provider_error(r#""something broke""#);
        assert_eq!(norm.code, None);
        assert_eq!(norm.message.as_deref(), Some("something broke"));
    }

    #[test]
    fn error_body_truncation_keeps_four_thousand_chars_and_char_boundaries() {
        assert_eq!(truncate_provider_error_body("short"), "short");
        let body = "a".repeat(MAX_PROVIDER_ERROR_BODY_CHARS + 25);
        let truncated = truncate_provider_error_body(&body);
        assert!(truncated.starts_with(&"a".repeat(MAX_PROVIDER_ERROR_BODY_CHARS)));
        assert!(truncated.ends_with("... [truncated 25 chars]"));
        assert!(!truncated.contains(&"a".repeat(MAX_PROVIDER_ERROR_BODY_CHARS + 1)));

        let mut wide = "b".repeat(MAX_PROVIDER_ERROR_BODY_CHARS - 1);
        wide.push('你');
        wide.push_str("TAIL");
        let truncated = truncate_provider_error_body(&wide);
        assert!(truncated.starts_with(&"b".repeat(MAX_PROVIDER_ERROR_BODY_CHARS - 1)));
        assert!(truncated.contains('你'));
        assert!(truncated.contains("[truncated 4 chars]"));
        assert!(!truncated.contains("TAIL"));
    }
}
