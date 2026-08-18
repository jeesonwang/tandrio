use crate::events::SamplingError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    FatalAuth,
    FatalContext,
    FatalHttp,
    RetryRateLimit { retry_after_ms: u64 },
    RetryTransient,
}

pub fn is_context_overflow(status: u16, body: &str) -> bool {
    if status != 400 {
        return false;
    }
    let b = body.to_ascii_lowercase();
    b.contains("context_length_exceeded")
        || b.contains("maximum context")
        || b.contains("context length")
        || b.contains("too many tokens")
}

pub fn classify(status: u16, body: &str, retry_after: Option<&str>) -> RetryClass {
    match status {
        401 | 403 => RetryClass::FatalAuth,
        400 if is_context_overflow(status, body) => RetryClass::FatalContext,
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

pub fn to_error(class: RetryClass, status: u16, body: &str) -> SamplingError {
    match class {
        RetryClass::FatalAuth => SamplingError::Auth {
            status,
            message: body.into(),
        },
        RetryClass::FatalContext => SamplingError::ContextOverflow {
            message: body.into(),
        },
        _ => SamplingError::Http {
            status,
            message: body.into(),
        },
    }
}
