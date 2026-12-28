use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{ApiBackend, ProviderStateError};

/// How an OpenAI endpoint identifies cacheable prompt prefixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheMode {
    Implicit,
    Explicit,
}

/// Retention durations accepted by OpenAI prompt cache options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptCacheTtl {
    #[serde(rename = "30m")]
    Minutes30,
    #[serde(rename = "12h")]
    Hours12,
}

/// Whether explicit mode adds automatically selected breakpoint markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheBreakpoint {
    Auto,
    None,
}

/// OpenAI prompt cache options resolved for a specific endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiPromptCacheOptions {
    pub mode: PromptCacheMode,
    pub ttl: PromptCacheTtl,
    /// Applies when the mode is explicit.
    pub breakpoint: PromptCacheBreakpoint,
}

/// Provider and model preferences before applying the global switch and endpoint defaults.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCacheOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_prompt_cache_key: Option<bool>,
    /// Opt in to changing the tool prefix on Responses summary retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_compaction_tool_omission: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_prompt_cache: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_prompt_cache_breakpoints: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_session_header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_mode: Option<PromptCacheMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
}

impl std::fmt::Debug for PromptCacheOverrides {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PromptCacheOverrides(<redacted>)")
    }
}

/// The effective prompt cache policy for a model route.
#[derive(Clone, PartialEq, Eq)]
pub struct PromptCachePolicy {
    pub enabled: bool,
    pub supports_prompt_cache_key: bool,
    /// Endpoint compatibility, independent of the global cache switch.
    pub allow_compaction_tool_omission: bool,
    pub shared_prompt_cache: bool,
    pub pinned_key: Option<String>,
    pub session_header: Option<String>,
    pub openai_breakpoints: Option<OpenAiPromptCacheOptions>,
}

impl std::fmt::Debug for PromptCachePolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PromptCachePolicy(<redacted>)")
    }
}

impl Default for PromptCachePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            supports_prompt_cache_key: false,
            allow_compaction_tool_omission: false,
            shared_prompt_cache: false,
            pinned_key: None,
            session_header: None,
            openai_breakpoints: None,
        }
    }
}

/// The cache controls carried by an individual provider request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptCacheWireOptions {
    pub enabled: bool,
    pub send_prompt_cache_key: bool,
    pub apply_messages_cache_control: bool,
    pub openai_breakpoints: Option<OpenAiPromptCacheOptions>,
}

/// Trim a cache key and hash it when it exceeds 64 bytes or contains a byte
/// outside printable, non-whitespace ASCII.
pub fn normalize_prompt_cache_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= 64 && trimmed.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Some(trimmed.to_owned());
    }

    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut key = String::with_capacity(35);
    key.push_str("pc_");
    for &byte in &digest[..16] {
        key.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        key.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    Some(key)
}

/// Validate inherited cache options for the selected backend and fill in any
/// required defaults. Validation is independent of the request's cache switch.
pub fn resolve_openai_options(
    backend: ApiBackend,
    supported: bool,
    mode: Option<PromptCacheMode>,
    ttl: Option<PromptCacheTtl>,
    breakpoint: Option<PromptCacheBreakpoint>,
) -> Result<Option<OpenAiPromptCacheOptions>, ProviderStateError> {
    if backend == ApiBackend::Messages {
        return Ok(None);
    }
    if !supported {
        return match mode {
            Some(PromptCacheMode::Explicit) => Err(ProviderStateError::InvalidPromptCacheOptions {
                reason: "explicit mode requires prompt cache breakpoint support",
            }),
            _ => Ok(None),
        };
    }
    if backend == ApiBackend::ChatCompletions && ttl == Some(PromptCacheTtl::Hours12) {
        return Err(ProviderStateError::InvalidPromptCacheOptions {
            reason: "a 12h TTL is unsupported for Chat Completions",
        });
    }
    if mode.is_none() && ttl.is_none() {
        return Ok(None);
    }

    Ok(Some(OpenAiPromptCacheOptions {
        mode: mode.unwrap_or(PromptCacheMode::Implicit),
        ttl: ttl.unwrap_or(PromptCacheTtl::Minutes30),
        breakpoint: breakpoint.unwrap_or(PromptCacheBreakpoint::Auto),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApiBackend::{ChatCompletions, Messages, Responses};
    use PromptCacheBreakpoint::{Auto, None as NoBreakpoint};
    use PromptCacheMode::{Explicit, Implicit};
    use PromptCacheTtl::{Hours12, Minutes30};

    #[test]
    fn pc_policy_normalize() {
        assert_eq!(normalize_prompt_cache_key(" a ").as_deref(), Some("a"));
        assert_eq!(normalize_prompt_cache_key(" \t\u{2003}\r\n "), None);

        let maximum_length = format!("!{}~", "a".repeat(62));
        assert_eq!(
            normalize_prompt_cache_key(&maximum_length).as_deref(),
            Some(maximum_length.as_str())
        );
        assert_eq!(
            normalize_prompt_cache_key(&"a".repeat(65)).as_deref(),
            Some("pc_635361c48bb9eab14198e76ea8ab7f1a")
        );
        for (raw, wire) in [
            (" a b ", "pc_c8687a08aa5d6ed2044328fa6a697ab8"),
            ("中文", "pc_72726d8818f693066ceb69afa364218b"),
            ("a\u{007f}b", "pc_4ef992561c6efb5dd9dc8e156a4bf8d7"),
        ] {
            assert_eq!(normalize_prompt_cache_key(raw).as_deref(), Some(wire));
        }
    }

    #[test]
    fn pc_policy_options_matrix() {
        let omitted = Ok(None);
        let invalid = Err(());
        let implicit = Ok(Some((Implicit, Minutes30, Auto)));
        let explicit = Ok(Some((Explicit, Minutes30, Auto)));
        let implicit_long = Ok(Some((Implicit, Hours12, Auto)));
        let explicit_without_markers = Ok(Some((Explicit, Hours12, NoBreakpoint)));

        for (backend, supported, mode, ttl, breakpoint, expected) in [
            // Messages ignores OpenAI options even when they would be invalid elsewhere.
            (
                Messages,
                false,
                Some(Explicit),
                Some(Hours12),
                Some(Auto),
                omitted,
            ),
            (
                Messages,
                true,
                Some(Explicit),
                Some(Hours12),
                Some(Auto),
                omitted,
            ),
            (Messages, true, None, None, Some(NoBreakpoint), omitted),
            // Without support, only an explicit mode is invalid.
            (Responses, false, Some(Explicit), None, None, invalid),
            (
                ChatCompletions,
                false,
                Some(Explicit),
                Some(Hours12),
                None,
                invalid,
            ),
            (
                Responses,
                false,
                Some(Implicit),
                Some(Hours12),
                None,
                omitted,
            ),
            (Responses, false, None, Some(Hours12), None, omitted),
            (
                ChatCompletions,
                false,
                Some(Implicit),
                Some(Hours12),
                None,
                omitted,
            ),
            (ChatCompletions, false, None, Some(Hours12), None, omitted),
            // A supported Chat endpoint rejects 12h even when mode is absent.
            (ChatCompletions, true, None, Some(Hours12), None, invalid),
            (
                ChatCompletions,
                true,
                Some(Implicit),
                Some(Hours12),
                None,
                invalid,
            ),
            (
                ChatCompletions,
                true,
                Some(Explicit),
                Some(Hours12),
                None,
                invalid,
            ),
            // A breakpoint preference cannot enable options on its own.
            (Responses, true, None, None, None, omitted),
            (Responses, true, None, None, Some(Auto), omitted),
            (
                ChatCompletions,
                true,
                None,
                None,
                Some(NoBreakpoint),
                omitted,
            ),
            // TTL on its own implies implicit mode. Mode on its own implies 30m.
            (Responses, true, None, Some(Hours12), None, implicit_long),
            (ChatCompletions, true, None, Some(Minutes30), None, implicit),
            (Responses, true, Some(Implicit), None, None, implicit),
            (ChatCompletions, true, Some(Explicit), None, None, explicit),
            (
                Responses,
                true,
                Some(Explicit),
                Some(Hours12),
                Some(NoBreakpoint),
                explicit_without_markers,
            ),
        ] {
            let actual = resolve_openai_options(backend, supported, mode, ttl, breakpoint);
            let actual = actual
                .map(|options| {
                    options.map(|options| (options.mode, options.ttl, options.breakpoint))
                })
                .map_err(|error| {
                    assert!(
                        matches!(error, ProviderStateError::InvalidPromptCacheOptions { .. }),
                        "{error}"
                    );
                });
            assert_eq!(
                actual, expected,
                "{backend:?} {supported} {mode:?} {ttl:?} {breakpoint:?}"
            );
        }
    }

    #[test]
    fn pc_policy_option_spellings() {
        fn assert_spelling<T>(value: T, spelling: &str)
        where
            T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
        {
            let string = serde_json::Value::String(spelling.to_owned());
            assert_eq!(serde_json::to_value(&value).unwrap(), string);
            assert_eq!(serde_json::from_value::<T>(string).unwrap(), value);
        }

        assert_spelling(Implicit, "implicit");
        assert_spelling(Explicit, "explicit");
        assert_spelling(Minutes30, "30m");
        assert_spelling(Hours12, "12h");
        assert_spelling(Auto, "auto");
        assert_spelling(NoBreakpoint, "none");
    }
}
