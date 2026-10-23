//! Secrets belong to the immutable request snapshot, never a global current
//! provider. Raw errors exist only inside an attempt until classification is
//! complete; this boundary projects safe errors before any event is published.
use base64::Engine;
use protocol::ProviderStateError;

use crate::config::SamplerConfig;
use crate::events::SamplingError;
use crate::provider_error::truncate_provider_error_body;

pub(crate) struct ErrorRedactor {
    needles: Vec<String>,
}

impl std::fmt::Debug for ErrorRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErrorRedactor(<redacted>)")
    }
}

impl ErrorRedactor {
    pub(crate) fn from_config(config: &SamplerConfig) -> Self {
        let mut redactor = Self {
            needles: Vec::new(),
        };
        if let Some(key) = &config.api_key {
            redactor.add(key);
            redactor.add(key.trim());
        }
        for (name, value) in &config.headers {
            redactor.add(value);
            // Auth echoes often omit the scheme. Do not require a minimum
            // secret length: even a one-character credential is confidential.
            if name.eq_ignore_ascii_case("authorization")
                || name.eq_ignore_ascii_case("proxy-authorization")
                || value.starts_with("Bearer ")
                || value.starts_with("Basic ")
            {
                if let Some((_, credential)) = value.split_once(' ') {
                    redactor.add(credential.trim());
                }
            }
        }
        for (_, value) in &config.query_params {
            redactor.add(value);
        }
        redactor.add_url(&config.base_url);
        if let Ok(url) = crate::client::endpoint_url(
            &config.base_url,
            config.api_backend.path(),
            &config.query_params,
        ) {
            redactor.add_url(&url);
        }
        // The same snapshot can be inspected while discovery is running.
        if let Some(url) = &config.models_url {
            redactor.add_url(url);
        }
        redactor.needles.sort_unstable_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });
        redactor.needles.dedup();
        redactor
    }

    fn add(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        let unicode_json = |upper: bool| {
            let mut escaped = String::new();
            for ch in value.chars() {
                if ch.is_ascii() {
                    escaped.push(ch);
                } else {
                    for unit in ch.encode_utf16(&mut [0; 2]) {
                        if upper {
                            escaped.push_str(&format!("\\u{unit:04X}"));
                        } else {
                            escaped.push_str(&format!("\\u{unit:04x}"));
                        }
                    }
                }
            }
            escaped
        };
        for mut json in [
            value.to_string(),
            value.replace('/', "\\/"),
            unicode_json(false),
            unicode_json(true),
        ] {
            self.needles.push(json.clone());
            // Gateways can wrap a JSON provider error inside another JSON string.
            for _ in 0..5 {
                let encoded = serde_json::to_string(&json).expect("string JSON");
                let escaped = &encoded[1..encoded.len() - 1];
                if escaped == json {
                    break;
                }
                self.needles.push(escaped.to_string());
                json = escaped.to_string();
            }
        }
        for lower_hex in [false, true] {
            for form in [false, true] {
                let mut encoded = String::new();
                for byte in value.bytes() {
                    if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                        encoded.push(char::from(byte));
                    } else if form && byte == b' ' {
                        encoded.push('+');
                    } else if lower_hex {
                        encoded.push_str(&format!("%{byte:02x}"));
                    } else {
                        encoded.push_str(&format!("%{byte:02X}"));
                    }
                }
                self.needles.push(encoded);
            }
        }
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

    pub(crate) fn text(&self, value: &str) -> String {
        // Single pass over the original avoids processing replacement markers
        // again when credentials overlap or are shorter than the marker.
        let mut safe = String::with_capacity(value.len());
        let mut offset = 0;
        while offset < value.len() {
            let rest = &value[offset..];
            if let Some(secret) = self
                .needles
                .iter()
                .find(|secret| encoded_starts_with(rest, secret))
            {
                safe.push_str("[REDACTED]");
                offset += secret.len();
            } else {
                let ch = rest.chars().next().expect("nonempty suffix");
                safe.push(ch);
                offset += ch.len_utf8();
            }
        }
        safe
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
                safe_message(message);
                if let Some(code) = error_code {
                    safe_message(code);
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

// Percent and Unicode-escape hex digits are case insensitive. Other bytes
// remain case sensitive, including the credential itself.
fn encoded_starts_with(value: &str, secret: &str) -> bool {
    let value = value.as_bytes();
    let secret = secret.as_bytes();
    if value.len() < secret.len() {
        return false;
    }
    let mut index = 0;
    while index < secret.len() {
        let digits = if secret[index] == b'%' {
            2
        } else if secret[index..].starts_with(b"\\u") {
            4
        } else {
            0
        };
        let prefix = if digits == 4 { 2 } else { 1 };
        let end = index + prefix + digits;
        if digits > 0
            && end <= secret.len()
            && secret[index + prefix..end]
                .iter()
                .all(u8::is_ascii_hexdigit)
        {
            if value[index..index + prefix] != secret[index..index + prefix]
                || !value[index + prefix..end].eq_ignore_ascii_case(&secret[index + prefix..end])
            {
                return false;
            }
            index = end;
        } else {
            if value[index] != secret[index] {
                return false;
            }
            index += 1;
        }
    }
    true
}
