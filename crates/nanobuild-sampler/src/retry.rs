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
            let ms = retry_after.and_then(retry_after_ms).unwrap_or(0);
            RetryClass::RetryRateLimit { retry_after_ms: ms }
        }
        _ => RetryClass::RetryTransient,
    }
}

fn retry_after_ms(value: &str) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        date.signed_duration_since(chrono::Utc::now())
            .num_milliseconds()
            .max(0) as u64,
    )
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

    #[test]
    fn http_date_retry_after_produces_positive_wait() {
        let future = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        match classify_with_retry_hint(429, "slow down", None, Some(&future), None) {
            RetryClass::RetryRateLimit { retry_after_ms } => {
                assert!(retry_after_ms > 0, "{retry_after_ms}");
                assert!(retry_after_ms <= 31_000, "{retry_after_ms}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn past_http_date_retry_after_clamps_to_zero() {
        let past = (chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc2822();
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, Some(&past), None),
            RetryClass::RetryRateLimit { retry_after_ms: 0 }
        );
    }

    #[test]
    fn unparseable_retry_after_falls_back_to_backoff() {
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, Some("not a date"), None),
            RetryClass::RetryRateLimit { retry_after_ms: 0 }
        );
    }
}
