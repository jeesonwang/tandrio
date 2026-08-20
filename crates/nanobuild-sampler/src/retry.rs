use nanobuild_types::ResponseModelMetadata;

use crate::events::{is_context_overflow_hint, SamplingError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    FatalAuth,
    FatalHttp,
    RetryRateLimit { retry_after_ms: u64 },
    RetryTransient,
}

pub fn classify_with_retry_hint(
    status: u16,
    body: &str,
    error_code: Option<&str>,
    retry_after: Option<&str>,
    should_retry: Option<bool>,
) -> RetryClass {
    match status {
        401 | 403 => RetryClass::FatalAuth,
        _ if should_retry == Some(false) => RetryClass::FatalHttp,
        _ if is_context_overflow_hint(body, error_code) => RetryClass::FatalHttp,
        400..=499 if status != 429 => RetryClass::FatalHttp,
        429 => {
            let ms = retry_after
                .and_then(|s| s.parse::<u64>().ok())
                .map(|s| s.saturating_mul(1000))
                .unwrap_or(0);
            RetryClass::RetryRateLimit { retry_after_ms: ms }
        }
        _ => RetryClass::RetryTransient,
    }
}

pub fn backoff_ms(attempt: u32, retry_after_ms: Option<u64>) -> u64 {
    if let Some(ms) = retry_after_ms {
        if ms > 0 {
            return ms;
        }
    }
    200u64.saturating_mul(1u64 << attempt.min(4))
}

pub const MAX_RETRIES: u32 = 2;

pub fn to_error(
    class: RetryClass,
    status: u16,
    body: &str,
    error_code: Option<String>,
    should_retry: Option<bool>,
    model_metadata: Option<ResponseModelMetadata>,
) -> SamplingError {
    match class {
        RetryClass::FatalAuth => SamplingError::Auth {
            status,
            message: body.into(),
        },
        _ => SamplingError::Api {
            status,
            message: body.into(),
            error_code,
            should_retry,
            model_metadata,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_text_match_is_narrow_and_status_independent() {
        assert!(is_context_overflow_hint(
            "The prompt is too long for this model's context window",
            None,
        ));
        assert!(!is_context_overflow_hint(
            "documentation about context length and token counting",
            None,
        ));
    }

    #[test]
    fn server_no_retry_hint_makes_five_xx_deterministic() {
        assert_eq!(
            classify_with_retry_hint(500, "failed", None, None, Some(false)),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn structured_context_code_vetoes_five_xx_retry() {
        assert_eq!(
            classify_with_retry_hint(500, "failed", Some("prompt_too_long"), None, None),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn generic_too_many_tokens_does_not_override_rate_limit_retry() {
        assert_eq!(
            classify_with_retry_hint(429, "too many tokens per minute", None, Some("2"), None),
            RetryClass::RetryRateLimit {
                retry_after_ms: 2_000
            }
        );
    }
}
