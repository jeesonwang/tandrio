//! Secrets belong to the immutable request snapshot, never a global current
//! provider. Raw diagnostics are request-local temporary data (retry reasons
//! may live across backoff); only safe projections enter published events.
use base64::Engine;
use protocol::ProviderStateError;

use crate::config::SamplerConfig;
use crate::events::{is_context_overflow_hint, SamplingError};
use crate::provider_error::{normalize_provider_error, truncate_provider_error_body};

pub struct ErrorRedactor {
    needles: Vec<String>,
}

impl std::fmt::Debug for ErrorRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErrorRedactor(<redacted>)")
    }
}

impl ErrorRedactor {
    pub fn from_config(config: &SamplerConfig) -> Self {
        Self::from_endpoint_parts(
            config.api_key.as_deref(),
            &config.headers,
            &config.query_params,
            &config.base_url,
            config.api_backend,
            config.models_url.as_deref(),
        )
    }

    /// Build a redactor for an outbound HTTP request. Static non-sensitive
    /// headers are omitted so benign values (e.g., `X-Tenant = "acme"`) do not
    /// redact normal error messages; call [`Self::add_resolved_headers`] after
    /// resolving request headers.
    pub(crate) fn from_config_for_request(config: &SamplerConfig) -> Self {
        Self::from_endpoint_parts(
            config.api_key.as_deref(),
            &[],
            &config.query_params,
            &config.base_url,
            config.api_backend,
            config.models_url.as_deref(),
        )
    }

    pub fn from_endpoint_parts(
        api_key: Option<&str>,
        headers: &[(String, String)],
        query_params: &[(String, String)],
        base_url: &str,
        api_backend: protocol::ApiBackend,
        models_url: Option<&str>,
    ) -> Self {
        let mut redactor = Self {
            needles: Vec::new(),
        };
        if let Some(key) = api_key {
            redactor.add(key);
            redactor.add(key.trim());
        }
        redactor.collect_header_values(headers);
        for (_, value) in query_params {
            redactor.add(value);
        }
        redactor.add_url(base_url);
        if let Ok(url) = crate::client::endpoint_url(base_url, api_backend.path(), query_params) {
            redactor.add_url(&url);
        }
        // The same snapshot can be inspected while discovery is running.
        if let Some(url) = models_url {
            redactor.add_url(url);
        }
        redactor.sort_and_dedup();
        redactor
    }

    /// Add resolved header values (including trimmed, bearer/basic credential,
    /// and URL-encoded forms) to the redaction needle set, keeping longest-first
    /// order and deduplicating.
    pub fn add_header_values(&mut self, headers: &[(String, String)]) {
        if headers.is_empty() {
            return;
        }
        self.collect_header_values(headers);
        self.sort_and_dedup();
    }

    /// Add dynamic header values and sensitive literal header values from a
    /// resolved request header set, keeping non-sensitive literals out of error
    /// redaction.
    pub fn add_resolved_headers(&mut self, resolved: &crate::headers::ResolvedRequestHeaders) {
        if resolved.dynamic_pairs.is_empty() && resolved.pairs.is_empty() {
            return;
        }
        if !resolved.dynamic_pairs.is_empty() {
            self.collect_header_values(&resolved.dynamic_pairs);
        }
        let sensitive_literals: Vec<(String, String)> = resolved
            .pairs
            .iter()
            .filter(|(name, _)| crate::headers::is_sensitive_header_name(name))
            .cloned()
            .collect();
        if !sensitive_literals.is_empty() {
            self.collect_header_values(&sensitive_literals);
        }
        self.sort_and_dedup();
    }

    fn collect_header_values(&mut self, headers: &[(String, String)]) {
        for (name, raw) in headers {
            self.add(raw);
            let value = raw.trim_matches([' ', '\t']);
            if value.len() != raw.len() {
                self.add(value);
            }
            // Auth echoes often omit the scheme. Even a one-character credential is confidential.
            if let Some((scheme, credential)) = value.split_once(' ') {
                if name.eq_ignore_ascii_case("authorization")
                    || name.eq_ignore_ascii_case("proxy-authorization")
                    || scheme.eq_ignore_ascii_case("Bearer")
                    || scheme.eq_ignore_ascii_case("Basic")
                {
                    self.add(credential.trim());
                }
            }
        }
    }

    fn sort_and_dedup(&mut self) {
        self.needles.sort_unstable_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });
        self.needles.dedup();
    }

    fn add(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        // Preserve the actual credential, including literal backslashes. Each
        // decoded JSON string is matched before another layer is considered.
        self.needles.push(value.to_string());
        let mut form = reqwest::Url::parse("https://redaction.invalid/").expect("constant URL");
        form.query_pairs_mut().append_pair("", value);
        let encoded = form
            .query()
            .expect("one query pair")
            .strip_prefix('=')
            .expect("empty key");
        self.needles.push(encoded.to_string());
        // Also accept the RFC3986 component representation used in paths and
        // by gateways. Form encoding above always uses Url's real serializer.
        let mut component = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                component.push(char::from(byte));
            } else {
                component.push_str(&format!("%{byte:02X}"));
            }
        }
        self.needles.push(component);
    }

    fn add_url(&mut self, value: &str) {
        self.add(value);
        let Ok(mut url) = reqwest::Url::parse(value) else {
            return;
        };
        self.add(url.as_str());
        self.add(url.username());
        if let Some(password) = url.password() {
            self.add(password);
        }
        if !url.username().is_empty() || url.password().is_some() {
            let credentials = format!(
                "{}:{}",
                decode(url.username()),
                decode(url.password().unwrap_or_default())
            );
            self.add(&base64::engine::general_purpose::STANDARD.encode(credentials));
        }
        self.add(&decode(url.username()));
        self.add(&decode(url.password().unwrap_or_default()));
        for (_, value) in url.query_pairs() {
            self.add(&value);
        }
        if let Some(fragment) = url.fragment() {
            self.add(fragment);
            self.add(&decode(fragment));
        }
        // Reqwest removes userinfo before rendering its transport error URL.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        self.add(url.as_str());
    }

    pub(crate) fn can_persist_cache_overrides(
        local: &protocol::PromptCacheOverrides,
        header_values: crate::headers::HeaderValues,
        headers: &[(String, String)],
        redactor: impl FnOnce() -> Self,
    ) -> bool {
        if local.prompt_cache_key.is_none() && local.prompt_cache_session_header.is_none() {
            return true;
        }
        if header_values.may_resolve_credentials(headers) {
            return false;
        }
        let redactor = redactor();
        [
            local.prompt_cache_key.as_deref(),
            local.prompt_cache_session_header.as_deref(),
        ]
        .into_iter()
        .flatten()
        .all(|value| !redactor.contains_endpoint_value(value) && redactor.text(value) == value)
    }

    /// A pinned key may name a shared child lineage only after removing any
    /// endpoint credential material. Hash conservatively when headers can resolve
    /// to credentials after the child seed is selected.
    pub(crate) fn child_cache_seed(&self, raw: &str, dynamic_credentials: bool) -> Option<String> {
        use sha2::{Digest, Sha256};
        let key = raw.trim();
        if key.is_empty() {
            return None;
        }
        if !dynamic_credentials && !self.contains_endpoint_value(key) {
            return Some(key.into());
        }
        let digest = Sha256::digest(key.as_bytes());
        Some(format!(
            "pc_{:032x}",
            u128::from_be_bytes(digest[..16].try_into().expect("SHA-256 prefix"))
        ))
    }

    /// Cache keys are arbitrary strings, not structured provider diagnostics.
    /// Match the endpoint's literal and encoded values even inside malformed JSON.
    pub(crate) fn contains_endpoint_value(&self, value: &str) -> bool {
        let mut text = std::borrow::Cow::Borrowed(value);
        for _ in 0..=16 {
            if text.char_indices().any(|(offset, _)| {
                self.needles
                    .iter()
                    .any(|needle| encoded_starts_with(&text[offset..], needle))
            }) {
                return true;
            }
            if !text.contains('\\') {
                return false;
            }
            let Some(decoded) = decode_json_escape_layer(&text) else {
                return false;
            };
            text = std::borrow::Cow::Owned(decoded);
        }
        true
    }

    // A generated UUIDv7 always contains "7". Incidental matches with short
    // header values must not collapse all request IDs to the same label.
    // Retain full credential checks for arbitrary caller-provided IDs.
    pub(crate) fn trace_id(&self, value: &str) -> String {
        let generated = value.len() == 36
            && uuid::Uuid::try_parse(value).is_ok_and(|id| id.get_version_num() == 7);
        let sensitive = if generated {
            self.needles
                .iter()
                .any(|n| n.len() >= 6 && value.contains(n))
        } else {
            value.len() > 256
                || value.chars().any(char::is_control)
                || self.contains_endpoint_value(value)
        };
        if sensitive {
            "<redacted>".to_owned()
        } else {
            value.to_owned()
        }
    }

    /// Replace the complete identifier when it contains endpoint credentials.
    pub fn safe_identifier<'a>(&self, value: &'a str) -> &'a str {
        if self.text(value) == value {
            value
        } else {
            "[redacted]"
        }
    }

    pub(crate) fn text(&self, value: &str) -> String {
        self.project_text(value, 0).unwrap_or_else(|()| {
            "[provider diagnostic omitted: ambiguous or excessive escape nesting]".into()
        })
    }

    fn project_text(&self, value: &str, depth: usize) -> Result<String, ()> {
        if depth > 16 {
            return Err(());
        }
        let mut safe = String::with_capacity(value.len());
        let mut offset = 0;
        let mut run_start = 0;
        while offset < value.len() {
            let rest = &value[offset..];
            if let Some(secret) = self
                .needles
                .iter()
                .find(|secret| encoded_starts_with(rest, secret))
            {
                safe.push_str(&self.project_run(&value[run_start..offset], depth)?);
                // This output is opaque: neither JSON decoding nor secret
                // matching ever runs over the replacement marker again.
                safe.push_str("[REDACTED]");
                offset += secret.len();
                run_start = offset;
            } else if rest.starts_with(['{', '[', '"']) {
                safe.push_str(&self.project_run(&value[run_start..offset], depth)?);
                // A real JSON parser consumes the string's delimiters. Only
                // its decoded contents are passed to the next matching layer;
                // a trailing credential backslash cannot consume that quote.
                let mut input =
                    serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
                let parsed = input.next().ok_or(())?.map_err(|_| ())?;
                let consumed = input.byte_offset();
                let projected = self.project_json(parsed, depth + 1)?;
                safe.push_str(&serde_json::to_string(&projected).map_err(|_| ())?);
                offset += consumed;
                run_start = offset;
            } else {
                offset += rest.chars().next().ok_or(())?.len_utf8();
            }
        }
        safe.push_str(&self.project_run(&value[run_start..], depth)?);
        Ok(safe)
    }

    fn project_run(&self, value: &str, depth: usize) -> Result<String, ()> {
        // These runs contain no unconsumed JSON delimiter. Direct credential
        // matches have already been removed, so decode one bounded layer and
        // match again before trying any further layer.
        match decode_json_escape_layer(value) {
            Some(decoded) => self.project_text(&decoded, depth + 1),
            None => Ok(value.to_string()),
        }
    }

    fn project_json(
        &self,
        value: serde_json::Value,
        depth: usize,
    ) -> Result<serde_json::Value, ()> {
        use serde_json::Value;
        if depth > 16 {
            return Err(());
        }
        match value {
            Value::String(text) => self.project_text(&text, depth + 1).map(Value::String),
            // Value has already discarded the numeric token's exact spelling
            // and possibly precision. Never publish a lossy credential prefix
            // or guess equivalents; typed HTTP/retry fields live elsewhere.
            Value::Number(_) => Ok(Value::String(
                "[provider numeric diagnostic omitted]".into(),
            )),
            Value::Array(values) => values
                .into_iter()
                .map(|value| self.project_json(value, depth + 1))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array),
            Value::Object(values) => values
                .into_iter()
                .map(|(key, value)| {
                    Ok((
                        self.project_text(&key, depth + 1)?,
                        self.project_json(value, depth + 1)?,
                    ))
                })
                .collect::<Result<serde_json::Map<_, _>, ()>>()
                .map(Value::Object),
            scalar => {
                let text = scalar.to_string();
                let projected = self.project_text(&text, depth + 1)?;
                if projected == text {
                    Ok(scalar)
                } else {
                    Ok(Value::String(projected))
                }
            }
        }
    }

    pub(crate) fn error(&self, mut error: SamplingError) -> SamplingError {
        let overflow = error.is_context_overflow_hint();
        let safe_message = |message: &mut String| {
            // Redact the complete text first: a display cap must never expose
            // the prefix of a credential crossing the truncation boundary.
            *message = truncate_provider_error_body(&self.text(message));
        };
        match &mut error {
            SamplingError::Auth { message, .. }
            | SamplingError::Config { message }
            | SamplingError::Transport { message }
            | SamplingError::Image { message }
            | SamplingError::ProviderRefusal { message } => safe_message(message),
            SamplingError::Api {
                message,
                error_code,
                ..
            }
            | SamplingError::Stream {
                message,
                error_code,
                ..
            } => {
                let mut projected = truncate_provider_error_body(&self.text(message));
                // Decoding JSON escapes can expose an overflow phrase from
                // echoed input. Never let display projection promote an error.
                if !overflow && is_context_overflow_hint(&projected, None) {
                    let normalized = normalize_provider_error(message);
                    let hint = normalized.classification(message);
                    projected = truncate_provider_error_body(&self.text(hint));
                    if projected.trim().is_empty() || is_context_overflow_hint(&projected, None) {
                        projected = "Provider returned an unrecognized error".into();
                    }
                }
                *message = projected;
                if let Some(code) = error_code {
                    safe_message(code);
                    if !overflow && is_context_overflow_hint("", Some(code)) {
                        *error_code = None;
                    }
                }
            }
            SamplingError::ContextOverflow(inner) => {
                **inner = self.error((**inner).clone());
            }
            SamplingError::ProviderState(state) => match state {
                ProviderStateError::InvalidRawItem { id, .. }
                | ProviderStateError::ItemTooLarge { id, .. } => {
                    if let Some(id) = id {
                        safe_message(id);
                    }
                }
                ProviderStateError::UnfinishedToolGroup { missing_call_ids } => {
                    for id in missing_call_ids {
                        safe_message(id);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        if overflow && !error.is_context_overflow_hint() {
            SamplingError::ContextOverflow(Box::new(error))
        } else {
            error
        }
    }
}

fn decode(value: &str) -> String {
    let url = format!(
        "https://redaction.invalid/?value={}",
        value.replace('+', "%2B")
    );
    reqwest::Url::parse(&url)
        .ok()
        .and_then(|url| {
            url.query_pairs()
                .next()
                .map(|(_, value)| value.into_owned())
        })
        .unwrap_or_else(|| value.to_string())
}

// Decode only escape sequences accepted by serde_json, including UTF16
// surrogate pairs. Invalid escapes are diagnostic text and stay literal.
fn decode_json_escape_layer(value: &str) -> Option<String> {
    let mut decoded = String::with_capacity(value.len());
    let mut changed = false;
    let mut offset = 0;
    while offset < value.len() {
        let rest = &value[offset..];
        let lengths: &[usize] = if rest.starts_with("\\u") {
            &[6, 12]
        } else if rest.starts_with('\\') {
            &[2]
        } else {
            &[]
        };
        let escape = lengths.iter().find_map(|length| {
            let token = rest.get(..*length)?;
            serde_json::from_str::<String>(&format!("\"{token}\""))
                .ok()
                .map(|text| (*length, text))
        });
        if let Some((length, text)) = escape {
            decoded.push_str(&text);
            offset += length;
            changed = true;
        } else {
            let ch = rest.chars().next().expect("nonempty suffix");
            decoded.push(ch);
            offset += ch.len_utf8();
        }
    }
    changed.then_some(decoded)
}

// Percent hex digits are case insensitive; credential bytes remain sensitive.
fn encoded_starts_with(value: &str, secret: &str) -> bool {
    let value = value.as_bytes();
    let secret = secret.as_bytes();
    if value.len() < secret.len() {
        return false;
    }
    let mut index = 0;
    while index < secret.len() {
        if secret[index] == b'%'
            && index + 3 <= secret.len()
            && secret[index + 1..index + 3]
                .iter()
                .all(u8::is_ascii_hexdigit)
        {
            if value[index] != b'%'
                || !value[index + 1..index + 3].eq_ignore_ascii_case(&secret[index + 1..index + 3])
            {
                return false;
            }
            index += 3;
        } else {
            if value[index] != secret[index] {
                return false;
            }
            index += 1;
        }
    }
    true
}

#[cfg(test)]
mod child_cache_tests {
    #[test]
    fn trace_ids_preserve_uuid_correlation_without_exposing_credentials() {
        let id = uuid::Uuid::now_v7().to_string();
        let redactor = |key| {
            super::ErrorRedactor::from_endpoint_parts(
                key,
                &[("X-Version".into(), "7".into())],
                &[],
                "https://test.invalid",
                protocol::ApiBackend::Responses,
                None,
            )
        };
        assert_eq!(redactor(None).trace_id(&id), id);
        assert_eq!(redactor(Some(&id)).trace_id(&id), "<redacted>");
        assert_eq!(
            redactor(Some("private")).trace_id("prefix-private"),
            "<redacted>"
        );
        assert_eq!(redactor(None).trace_id("custom-7"), "<redacted>");
    }

    #[test]
    fn pc_request_padded_auth_scheme_credentials_are_redacted() {
        for value in [" \tBearer only-token\t ", "\tbAsIc only-token "] {
            let r = super::ErrorRedactor::from_endpoint_parts(
                None,
                &[("x-auth".into(), value.into())],
                &[],
                "https://test.invalid",
                protocol::ApiBackend::Messages,
                None,
            );
            assert!(r.contains_endpoint_value("only-token"));
            assert!(r
                .child_cache_seed("only-token", false)
                .unwrap()
                .starts_with("pc_"));
        }
    }
    #[test]
    fn pc_request_literal_redaction_marker_is_also_an_endpoint_credential() {
        let r = super::ErrorRedactor::from_endpoint_parts(
            Some("[redacted]"),
            &[],
            &[],
            "https://test.invalid",
            protocol::ApiBackend::Responses,
            None,
        );
        assert!(r
            .child_cache_seed("[redacted]", false)
            .unwrap()
            .starts_with("pc_"));
        assert!(r
            .child_cache_seed(r"prefix\u005bredacted]", false)
            .unwrap()
            .starts_with("pc_"));
        assert_eq!(
            r.child_cache_seed("{project:stable}", false).as_deref(),
            Some("{project:stable}")
        );
    }

    #[test]
    fn headers_add_header_values_maintains_longest_first_and_auth_credentials() {
        let mut r = super::ErrorRedactor::from_endpoint_parts(
            None,
            &[("x-old".into(), "tok".into())],
            &[],
            "https://test.invalid",
            protocol::ApiBackend::ChatCompletions,
            None,
        );
        r.add_header_values(&[
            ("Authorization".into(), "Bearer tok-extended/plus".into()),
            ("x-dup".into(), "tok".into()),
        ]);
        // Longest needle matches first (`tok-extended/plus` before `tok`),
        // and extracted credential + percent-encoded form are both redacted.
        assert_eq!(
            r.text("Bearer tok-extended/plus tok-extended%2Fplus"),
            "[REDACTED] [REDACTED]"
        );
        assert_eq!(r.text("raw tok-extended/plus"), "raw [REDACTED]");
    }
}
