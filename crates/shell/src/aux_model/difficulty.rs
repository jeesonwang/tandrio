use std::time::Duration;

use protocol::{ConversationItem, Temperature, ThinkingLevel};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tools::redact_and_bound;

use super::{strip_markdown_code_fence, AuxCallOptions, AuxModelRole, AuxModelRouter};

pub const DEFAULT_DIFFICULTY_TIMEOUT: Duration = Duration::from_secs(4);
pub const MAX_DIFFICULTY_PROMPT_CHARS: usize = 4_000;
const DIFFICULTY_MAX_OUTPUT_TOKENS: u32 = 32;

const DIFFICULTY_SYSTEM_PROMPT: &str = "\
Classify the reasoning difficulty of the user's programming task.

Output ONLY one of these three exact lowercase labels:
- simple: trivial lookup, single small edit, short explanation, formatting, or simple command
- medium: typical feature implementation, multi-file bug fix, test writing, or focused refactor
- complex: deep architectural design, subtle concurrency/security debugging, or cross-crate refactoring

Respond with ONLY `simple`, `medium`, or `complex` (or {\"difficulty\":\"simple\"|\"medium\"|\"complex\"}). No explanation.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DifficultyLevel {
    Simple,
    #[default]
    Medium,
    Complex,
}

impl DifficultyLevel {
    pub const fn to_thinking_level(self) -> ThinkingLevel {
        match self {
            Self::Simple => ThinkingLevel::Low,
            Self::Medium => ThinkingLevel::Medium,
            Self::Complex => ThinkingLevel::High,
        }
    }
}

pub async fn classify_difficulty(
    router: &AuxModelRouter,
    user_prompt: &str,
    cancel: &CancellationToken,
) -> Option<DifficultyLevel> {
    classify_difficulty_inner(router, user_prompt, DEFAULT_DIFFICULTY_TIMEOUT, cancel).await
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub async fn classify_difficulty_with_timeout(
    router: &AuxModelRouter,
    user_prompt: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<DifficultyLevel> {
    classify_difficulty_inner(router, user_prompt, timeout, cancel).await
}

async fn classify_difficulty_inner(
    router: &AuxModelRouter,
    user_prompt: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<DifficultyLevel> {
    if cancel.is_cancelled() {
        return None;
    }
    let trimmed_input = user_prompt.trim();
    if trimmed_input.is_empty() {
        return None;
    }
    let bounded = redact_and_bound(trimmed_input, MAX_DIFFICULTY_PROMPT_CHARS);
    let trimmed = bounded.text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let options = AuxCallOptions {
        response_contract: super::AuxResponseContract::Text,
        review_endpoint: None,
        role: AuxModelRole::DifficultyClassify,
        temperature: Some(Temperature::ZERO),
        thinking_level: Some(ThinkingLevel::Off),
        max_output_tokens: DIFFICULTY_MAX_OUTPUT_TOKENS,
        timeout,
    };
    let items = vec![
        ConversationItem::system(DIFFICULTY_SYSTEM_PROMPT),
        ConversationItem::user(trimmed.to_string()),
    ];

    let (response, _) = router
        .complete(AuxModelRole::DifficultyClassify, items, &options, cancel)
        .await
        .ok()?;
    if cancel.is_cancelled() {
        return None;
    }
    parse_difficulty_level(&response.response.text())
}

pub fn parse_difficulty_level(raw: &str) -> Option<DifficultyLevel> {
    let stripped = strip_markdown_code_fence(raw);
    if stripped.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(stripped) {
        return match value.get("difficulty").and_then(Value::as_str) {
            Some(label) => match_exact_difficulty_label(label.trim()),
            None => None,
        };
    }
    if stripped.contains('\n') {
        return None;
    }
    match_exact_difficulty_label(stripped)
}

fn match_exact_difficulty_label(label: &str) -> Option<DifficultyLevel> {
    if label.eq_ignore_ascii_case("simple") {
        Some(DifficultyLevel::Simple)
    } else if label.eq_ignore_ascii_case("medium") {
        Some(DifficultyLevel::Medium)
    } else if label.eq_ignore_ascii_case("complex") {
        Some(DifficultyLevel::Complex)
    } else {
        None
    }
}
