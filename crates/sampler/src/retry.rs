use crate::events::{is_context_overflow_hint, SamplingError};

/// Provider-requested waits longer than this fail the attempt instead of sleeping.
pub const MAX_SERVER_RETRY_DELAY_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReasonKind {
    RateLimited,
    ServerError,
    NetworkError,
    StreamInterrupted,
    TransientError,
}

impl RetryReasonKind {
    pub fn display_label(self) -> &'static str {
        match self {
            Self::RateLimited => "Rate limited",
            Self::ServerError => "Server error",
            Self::NetworkError => "Network error",
            Self::StreamInterrupted => "Stream interrupted",
            Self::TransientError => "Transient error",
        }
    }

    pub fn format_retry_line(
        self,
        attempt: u32,
        max_retries: u32,
        remaining: std::time::Duration,
    ) -> String {
        let secs = remaining.as_millis().div_ceil(1000);
        format!(
            "{} · retry {attempt}/{max_retries} in {secs}s",
            self.display_label()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    FatalAuth,
    FatalHttp,
    RetryRateLimit {
        retry_after_ms: u64,
    },
    RetryTransient,
    /// `retry-after-ms` or `Retry-After` asked for longer than [`MAX_SERVER_RETRY_DELAY_MS`].
    RetryDelayRejected {
        requested_ms: u64,
    },
}

pub fn classify_with_retry_hint(
    status: u16,
    body: &str,
    error_code: Option<&str>,
    retry_after_ms_header: Option<&str>,
    retry_after: Option<&str>,
    should_retry: Option<bool>,
) -> RetryClass {
    if should_retry == Some(false) {
        return fatal_for_status(status);
    }
    if is_context_overflow_hint(body, error_code) || is_quota_exhausted(body, error_code) {
        return RetryClass::FatalHttp;
    }
    let retryable = should_retry == Some(true) || is_retryable_status(status);
    if !retryable {
        return fatal_for_status(status);
    }
    match server_retry_delay(retry_after_ms_header, retry_after) {
        ServerDelay::Rejected(requested_ms) => RetryClass::RetryDelayRejected { requested_ms },
        ServerDelay::Wait(retry_after_ms) => RetryClass::RetryRateLimit { retry_after_ms },
        ServerDelay::Absent if status == 429 => RetryClass::RetryRateLimit { retry_after_ms: 0 },
        ServerDelay::Absent => RetryClass::RetryTransient,
    }
}

fn fatal_for_status(status: u16) -> RetryClass {
    match status {
        401 | 403 => RetryClass::FatalAuth,
        _ => RetryClass::FatalHttp,
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || status >= 500
}

fn is_quota_exhausted(body: &str, error_code: Option<&str>) -> bool {
    let body = body.to_ascii_lowercase();
    let code = error_code.unwrap_or_default().to_ascii_lowercase();
    let values = [body.as_str(), code.as_str()];
    // Explicit balance/billing failures win even if the message links to rate
    // limit documentation. An ambiguous quota failure may be a short-term limit.
    if values.iter().any(|value| explicit_quota_exhaustion(value)) {
        return true;
    }
    if values.iter().any(|value| rate_limit_hint(value)) {
        return false;
    }
    values.iter().any(|value| value.contains("quota exceeded"))
}

fn explicit_quota_exhaustion(value: &str) -> bool {
    value.contains("insufficient_quota")
        || value.contains("insufficient_balance")
        || value.contains("insufficient balance")
        || value.contains("billing_hard_limit_reached")
        || value.contains("billing_not_active")
        || value.contains("billing hard limit")
        || value.contains("billing limit exceeded")
}

pub fn is_rate_limit_hint(body: &str, error_code: Option<&str>) -> bool {
    let body = body.to_ascii_lowercase();
    let code = error_code.unwrap_or_default().to_ascii_lowercase();
    rate_limit_hint(&body) || rate_limit_hint(&code)
}

pub fn classify_http_retry_reason(
    status: u16,
    body: &str,
    error_code: Option<&str>,
) -> RetryReasonKind {
    if status == 429 || is_rate_limit_hint(body, error_code) {
        RetryReasonKind::RateLimited
    } else if matches!(status, 408 | 409) || status >= 500 {
        RetryReasonKind::ServerError
    } else {
        RetryReasonKind::TransientError
    }
}

pub(crate) fn classify_stream_retry_reason(
    class: RetryClass,
    body: &str,
    error_code: Option<&str>,
) -> RetryReasonKind {
    if matches!(class, RetryClass::RetryRateLimit { .. }) || is_rate_limit_hint(body, error_code) {
        RetryReasonKind::RateLimited
    } else {
        RetryReasonKind::StreamInterrupted
    }
}

fn rate_limit_hint(value: &str) -> bool {
    value.contains("rate_limit")
        || value.contains("rate limit")
        || value.contains("rate-limit")
        || value.contains("ratelimit")
        || value.contains("throttl")
        || value.contains("too many requests")
        || value.contains("per minute")
        || value.contains("per second")
}

enum ServerDelay {
    Absent,
    Wait(u64),
    Rejected(u64),
}

/// `retry-after-ms` is milliseconds and wins. `Retry-After` is seconds or an HTTP date.
fn server_retry_delay(
    retry_after_ms_header: Option<&str>,
    retry_after: Option<&str>,
) -> ServerDelay {
    if let Some(raw) = nonempty(retry_after_ms_header) {
        if let Some(ms) = parse_millis(raw) {
            return cap_delay(ms);
        }
    }
    if let Some(raw) = nonempty(retry_after) {
        if let Some(ms) = retry_after_header_ms(raw) {
            return cap_delay(ms);
        }
    }
    ServerDelay::Absent
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn cap_delay(ms: u64) -> ServerDelay {
    if ms > MAX_SERVER_RETRY_DELAY_MS {
        ServerDelay::Rejected(ms)
    } else {
        ServerDelay::Wait(ms)
    }
}

fn parse_millis(raw: &str) -> Option<u64> {
    let value: f64 = raw.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(value as u64)
}

fn retry_after_header_ms(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.parse::<f64>() {
        if seconds.is_finite() && seconds >= 0.0 {
            let ms = seconds * 1000.0;
            if ms.is_finite() {
                return Some(ms as u64);
            }
        }
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        date.signed_duration_since(chrono::Utc::now())
            .num_milliseconds()
            .max(0) as u64,
    )
}

pub fn backoff_ms(attempt: u32, retry_after_ms: Option<u64>) -> u64 {
    backoff_ms_with_jitter(attempt, retry_after_ms, jitter_seed())
}

pub(crate) fn backoff_ms_with_jitter(
    attempt: u32,
    retry_after_ms: Option<u64>,
    jitter_raw: u64,
) -> u64 {
    if let Some(ms) = retry_after_ms {
        if ms > 0 {
            return ms;
        }
    }
    let base = 200u64.saturating_mul(1u64 << attempt.min(4));
    let half = base / 2;
    let span = base.saturating_sub(half).saturating_add(1);
    half.saturating_add(jitter_raw % span)
}

fn jitter_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let state = std::collections::hash_map::RandomState::new();
    let mut hasher = state.build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.finish()
}

pub const MAX_RETRIES: u32 = 2;

/// Stream payloads have no HTTP status. Reuse overflow/quota classification and
/// known fatal provider codes; unknown failures remain transient. The caller
/// applies the "already produced output" guard before retrying.
pub fn classify_stream_payload(body: &str, error_code: Option<&str>) -> RetryClass {
    if is_context_overflow_hint(body, error_code) || is_quota_exhausted(body, error_code) {
        return RetryClass::FatalHttp;
    }
    let code = error_code.unwrap_or_default().to_ascii_lowercase();
    match code.as_str() {
        "authentication_error"
        | "invalid_api_key"
        | "permission_error"
        | "permission_denied"
        | "unauthorized"
        | "forbidden" => RetryClass::FatalAuth,
        "invalid_request_error"
        | "invalid_request"
        | "invalid_argument"
        | "bad_request"
        | "model_not_found"
        | "not_found_error"
        | "content_filter"
        | "content_policy_violation" => RetryClass::FatalHttp,
        _ if rate_limit_hint(&code) => RetryClass::RetryRateLimit { retry_after_ms: 0 },
        _ => RetryClass::RetryTransient,
    }
}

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
        RetryClass::RetryDelayRejected { requested_ms } => {
            let seconds = requested_ms.div_ceil(1000);
            let max_seconds = MAX_SERVER_RETRY_DELAY_MS.div_ceil(1000);
            SamplingError::Api {
                status,
                message: format!(
                    "Server requested {seconds}s retry delay (max: {max_seconds}s). {body}"
                ),
                error_code,
                should_retry: Some(false),
            }
        }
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
            classify_with_retry_hint(500, "failed", None, None, None, Some(false)),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn structured_context_code_vetoes_five_xx_retry() {
        assert_eq!(
            classify_with_retry_hint(500, "failed", Some("prompt_too_long"), None, None, None),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn generic_too_many_tokens_does_not_override_rate_limit_retry() {
        assert_eq!(
            classify_with_retry_hint(
                429,
                "too many tokens per minute",
                None,
                None,
                Some("2"),
                None
            ),
            RetryClass::RetryRateLimit {
                retry_after_ms: 2_000
            }
        );
    }

    #[test]
    fn http_date_retry_after_produces_positive_wait() {
        let future = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        match classify_with_retry_hint(429, "slow down", None, None, Some(&future), None) {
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
            classify_with_retry_hint(429, "slow down", None, None, Some(&past), None),
            RetryClass::RetryRateLimit { retry_after_ms: 0 }
        );
    }

    #[test]
    fn added_overflow_phrases_do_not_capture_rate_limit_text() {
        assert!(is_context_overflow_hint(
            "Your input exceeds the context window of this model",
            None,
        ));
        assert!(is_context_overflow_hint(
            "Request exceeds the maximum size",
            Some("request_too_large"),
        ));
        assert!(is_context_overflow_hint(
            "the request exceeds the available context size, try increasing it",
            None,
        ));
        assert!(is_context_overflow_hint(
            "Range of input length should be [1, 30720]",
            None,
        ));
        assert!(is_context_overflow_hint("Prompt too long", None));
        assert!(!is_context_overflow_hint(
            "too many tokens per minute",
            None,
        ));
        assert_eq!(
            classify_stream_payload("prompt is too long", Some("prompt_too_long")),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_stream_payload("upstream connect reset", None),
            RetryClass::RetryTransient
        );
    }

    #[test]
    fn unparseable_retry_after_falls_back_to_backoff() {
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, None, Some("not a date"), None),
            RetryClass::RetryRateLimit { retry_after_ms: 0 }
        );
    }

    #[test]
    fn retry_after_ms_wins_and_stays_milliseconds() {
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, Some("1500"), Some("9"), None),
            RetryClass::RetryRateLimit {
                retry_after_ms: 1_500
            }
        );
        assert_eq!(
            classify_with_retry_hint(503, "unavailable", None, Some("nope"), Some("2"), None),
            RetryClass::RetryRateLimit {
                retry_after_ms: 2_000
            }
        );
    }

    #[test]
    fn retry_after_above_sixty_seconds_rejects_the_attempt() {
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, Some("60000"), None, None),
            RetryClass::RetryRateLimit {
                retry_after_ms: 60_000
            }
        );
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, Some("60001"), None, None),
            RetryClass::RetryDelayRejected {
                requested_ms: 60_001
            }
        );
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, None, Some("61"), None),
            RetryClass::RetryDelayRejected {
                requested_ms: 61_000
            }
        );
        let later = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc2822();
        match classify_with_retry_hint(429, "slow down", None, None, Some(&later), None) {
            RetryClass::RetryDelayRejected { requested_ms } => {
                assert!(requested_ms > MAX_SERVER_RETRY_DELAY_MS, "{requested_ms}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn should_retry_true_retries_other_four_xx_and_false_still_stops() {
        assert_eq!(
            classify_with_retry_hint(400, "bad", None, None, None, Some(true)),
            RetryClass::RetryTransient
        );
        assert_eq!(
            classify_with_retry_hint(401, "no", None, None, None, Some(true)),
            RetryClass::RetryTransient
        );
        assert_eq!(
            classify_with_retry_hint(400, "bad", None, None, None, None),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_with_retry_hint(408, "timeout", None, None, None, None),
            RetryClass::RetryTransient
        );
        assert_eq!(
            classify_with_retry_hint(409, "conflict", None, None, None, None),
            RetryClass::RetryTransient
        );
        assert_eq!(
            classify_with_retry_hint(408, "timeout", None, None, None, Some(false)),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_with_retry_hint(429, "slow down", None, None, Some("1"), Some(false)),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn quota_429_is_fatal_even_when_the_provider_asks_to_retry() {
        assert_eq!(
            classify_with_retry_hint(429, "insufficient_quota", None, None, Some("1"), None),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_with_retry_hint(
                429,
                "slow down",
                Some("insufficient_quota"),
                None,
                Some("1"),
                Some(true)
            ),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_with_retry_hint(
                429,
                "Quota exceeded for this project",
                None,
                None,
                None,
                None
            ),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_with_retry_hint(
                429,
                "billing hard limit reached",
                None,
                None,
                None,
                Some(true)
            ),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_with_retry_hint(400, "prompt is too long", None, None, None, Some(true)),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn temporary_quota_limits_remain_retryable() {
        for (message, code) in [
            ("Quota exceeded", Some("rate_limit_exceeded")),
            ("Quota exceeded", Some("Throttling.RateQuota")),
            ("Quota exceeded: too many tokens per minute", None),
            ("Quota exceeded: requests per second", None),
            ("Quota exceeded due to throttling", None),
        ] {
            assert_eq!(
                classify_with_retry_hint(429, message, code, None, Some("1"), Some(true)),
                RetryClass::RetryRateLimit {
                    retry_after_ms: 1_000
                },
                "{message}: {code:?}"
            );
        }
        assert_eq!(
            classify_with_retry_hint(
                503,
                "billing service temporarily unavailable",
                None,
                None,
                None,
                None
            ),
            RetryClass::RetryTransient
        );
    }

    #[test]
    fn explicit_quota_exhaustion_wins_over_rate_limit_documentation() {
        let message = "You exceeded your current quota; see rate limit documentation";
        assert_eq!(
            classify_with_retry_hint(
                429,
                message,
                Some("INSUFFICIENT_QUOTA"),
                None,
                Some("1"),
                Some(true)
            ),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_stream_payload(message, Some("insufficient_quota")),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_stream_payload("billing hard limit reached; see rate limits", None),
            RetryClass::FatalHttp
        );
    }

    #[test]
    fn stream_fatal_codes_and_transient_errors_have_distinct_classes() {
        assert_eq!(
            classify_stream_payload("prompt is too long", Some("invalid_request_error")),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_stream_payload("invalid credentials", Some("AUTHENTICATION_ERROR")),
            RetryClass::FatalAuth
        );
        assert_eq!(
            classify_stream_payload("invalid schema", Some("invalid_request_error")),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_stream_payload("policy rejection", Some("content_filter")),
            RetryClass::FatalHttp
        );
        assert_eq!(
            classify_stream_payload("Quota exceeded: per minute limit", Some("rate_limit_error")),
            RetryClass::RetryRateLimit { retry_after_ms: 0 }
        );
        assert_eq!(
            classify_stream_payload("temporarily unavailable", Some("server_error")),
            RetryClass::RetryTransient
        );
    }

    #[test]
    fn rejected_delay_message_names_the_cap_and_does_not_ask_to_retry() {
        let error = to_error(
            RetryClass::RetryDelayRejected {
                requested_ms: 277_403_000,
            },
            429,
            "slow down",
            None,
            None,
        );
        match error {
            SamplingError::Api {
                message,
                should_retry,
                ..
            } => {
                assert_eq!(should_retry, Some(false));
                assert!(message.contains("Server requested 277403s retry delay (max: 60s)."));
                assert!(message.contains("slow down"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn retry_reason_classification_separates_429_503_stream_and_fallback() {
        assert_eq!(RetryReasonKind::RateLimited.display_label(), "Rate limited");
        assert_eq!(RetryReasonKind::ServerError.display_label(), "Server error");
        assert_eq!(
            RetryReasonKind::NetworkError.display_label(),
            "Network error"
        );
        assert_eq!(
            RetryReasonKind::StreamInterrupted.display_label(),
            "Stream interrupted"
        );
        assert_eq!(
            RetryReasonKind::TransientError.display_label(),
            "Transient error"
        );

        assert_eq!(
            classify_http_retry_reason(429, "slow down", None),
            RetryReasonKind::RateLimited
        );
        // 503 with Retry-After hits RetryRateLimit in RetryClass, but reason stays ServerError.
        assert_eq!(
            classify_http_retry_reason(503, "unavailable", None),
            RetryReasonKind::ServerError
        );
        assert_eq!(
            classify_http_retry_reason(408, "timeout", None),
            RetryReasonKind::ServerError
        );
        assert_eq!(
            classify_http_retry_reason(409, "conflict", None),
            RetryReasonKind::ServerError
        );
        assert_eq!(
            classify_http_retry_reason(503, "too many requests", None),
            RetryReasonKind::RateLimited
        );
        assert_eq!(
            classify_http_retry_reason(400, "bad", None),
            RetryReasonKind::TransientError
        );

        assert_eq!(
            classify_stream_retry_reason(
                RetryClass::RetryRateLimit { retry_after_ms: 0 },
                "slow down",
                Some("rate_limit_error")
            ),
            RetryReasonKind::RateLimited
        );
        assert_eq!(
            classify_stream_retry_reason(
                RetryClass::RetryTransient,
                "upstream failed",
                Some("server_error")
            ),
            RetryReasonKind::StreamInterrupted
        );
    }

    #[test]
    fn backoff_ms_preserves_retry_after_and_jitters_exponential_base() {
        assert_eq!(backoff_ms_with_jitter(0, Some(4000), 0), 4000);
        assert_eq!(backoff_ms_with_jitter(3, Some(40), 999), 40);

        for attempt in 0..=4 {
            let base = 200u64 << attempt;
            let low = backoff_ms_with_jitter(attempt, None, 0);
            let high = backoff_ms_with_jitter(attempt, Some(0), base / 2);
            assert!(
                (base / 2..=base).contains(&low) && (base / 2..=base).contains(&high),
                "attempt {attempt}: low={low} high={high} base={base}"
            );
            assert_eq!(low, base / 2);
            assert_eq!(high, base);
        }
    }
}
