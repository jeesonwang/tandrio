use std::time::Duration;

use chat::SESSION_PREVIEW_TITLE_CHARS;
use protocol::{ConversationItem, Temperature, ThinkingLevel};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tools::redact_sensitive_text;

use super::{
    char_boundary_index, extract_user_text_source_with_store, strip_markdown_code_fence,
    strip_system_reminder_blocks, strip_terminal_escapes, AuxCallOptions, AuxModelRole,
    AuxModelRouter,
};

pub const DEFAULT_TITLE_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_CONVERSATION_CHARS: usize = 1_000;
const MAX_USER_LANGUAGE_SAMPLE_CHARS: usize = 200;
const RECENT_MESSAGE_WINDOW: usize = 20;
const TITLE_MAX_OUTPUT_TOKENS: u32 = 100;

const TITLE_PROMPT_EXAMPLE_TITLES: &[&str] = &[
    "Fix login button on mobile",
    "Add OAuth authentication flow",
    "Debug failing CI pipeline tests",
    "重构用户鉴权中间件",
];

const TITLE_SYSTEM_PROMPT: &str = "\
Generate a concise title that captures what this programming-assistant session is about. Think of it as a git commit subject for the session.

Rules:
- 3-7 words, or about 8-20 characters for Chinese, Japanese or Korean.
- Write the title in the main language of the user's messages in the conversation.
- Use sentence case only for languages with letter case. Capitalize only the first word and proper nouns.
- Keep personal names, code identifiers, file paths and product names exactly as written. Do not translate or transliterate them.
- No trailing punctuation.
- No quotes, backticks, or markdown.
- Be specific about the user's actual goal — name the feature, bug, or subject area. Avoid vague \"Code changes\", \"Help request\", \"Conversation\".

Good examples:
{\"title\": \"Fix login button on mobile\"}
{\"title\": \"Add OAuth authentication flow\"}
{\"title\": \"Debug failing CI pipeline tests\"}
{\"title\": \"重构用户鉴权中间件\"}

Bad (too vague): {\"title\": \"Code changes\"}
Bad (too long): {\"title\": \"Investigate and fix the session title generation issue in the chat recording service\"}
Bad (wrong case): {\"title\": \"Fix Login Button On Mobile\"}
Bad (trailing punctuation): {\"title\": \"Fix login button.\"}

Return ONLY a JSON object with a single \"title\" key. No preamble, no reasoning, no closing remarks.";

pub async fn generate_session_title(
    router: &AuxModelRouter,
    items: &[ConversationItem],
    cancel: &CancellationToken,
) -> Option<String> {
    generate_session_title_inner(router, items, DEFAULT_TITLE_TIMEOUT, cancel).await
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub async fn generate_session_title_with_timeout(
    router: &AuxModelRouter,
    items: &[ConversationItem],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<String> {
    generate_session_title_inner(router, items, timeout, cancel).await
}

async fn generate_session_title_inner(
    router: &AuxModelRouter,
    items: &[ConversationItem],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    if !matches!(router.small_model(), super::SmallModelRoute::Available(_)) {
        return None;
    }

    let conversation_text = build_title_conversation_excerpt(items)?;
    generate_session_title_from_excerpt(router, &conversation_text, timeout, cancel).await
}

pub async fn generate_session_title_from_excerpt(
    router: &AuxModelRouter,
    conversation_excerpt: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<String> {
    if cancel.is_cancelled() || conversation_excerpt.trim().is_empty() {
        return None;
    }
    if !matches!(router.small_model(), super::SmallModelRoute::Available(_)) {
        return None;
    }

    let temperature = Temperature::new(0.2)?;
    let options = AuxCallOptions {
        response_contract: super::AuxResponseContract::Text,
        review_endpoint: None,
        role: AuxModelRole::SessionTitle,
        temperature: Some(temperature),
        thinking_level: Some(ThinkingLevel::Off),
        max_output_tokens: TITLE_MAX_OUTPUT_TOKENS,
        timeout,
    };

    let request_items = vec![
        ConversationItem::system(TITLE_SYSTEM_PROMPT),
        ConversationItem::user(format!(
            "Conversation so far:\n{conversation_excerpt}\n\nGenerate the session title now. Return ONLY a JSON object with a single \"title\" key."
        )),
    ];

    let (response, _) = router
        .complete(AuxModelRole::SessionTitle, request_items, &options, cancel)
        .await
        .ok()?;
    if cancel.is_cancelled() {
        return None;
    }

    let raw_candidate = extract_title_candidate(&response.response.text())?;
    let clean = sanitize_title(&raw_candidate);
    if clean.is_empty() || is_prompt_example_echo(&clean) {
        return None;
    }
    Some(clean)
}

pub fn build_title_conversation_excerpt(items: &[ConversationItem]) -> Option<String> {
    build_title_conversation_excerpt_for_session(items, None)
}

pub fn build_title_conversation_excerpt_for_session(
    items: &[ConversationItem],
    session_path: Option<&std::path::Path>,
) -> Option<String> {
    let client_store = session_path.and_then(|path| chat::ClientContentStore::open(path).ok());
    let mut dialog: Vec<(bool /* is_user */, String)> = Vec::new();
    for item in items {
        match item {
            ConversationItem::User(user) => {
                if item.is_environment_context() {
                    continue;
                }
                let Some(raw) = extract_user_text_source_with_store(user, client_store.as_ref())
                else {
                    continue;
                };
                let without_attachments = if user.user_authored_text.is_none() {
                    super::strip_attached_file_blocks(&raw)
                } else {
                    raw
                };
                let without_reminders = strip_system_reminder_blocks(&without_attachments);
                let redacted = redact_sensitive_text(&without_reminders);
                let trimmed = redacted.trim();
                if !trimmed.is_empty() {
                    dialog.push((true, trimmed.to_string()));
                }
            }
            ConversationItem::Assistant(assistant) => {
                let without_reminders = strip_system_reminder_blocks(&assistant.content);
                let redacted = redact_sensitive_text(&without_reminders);
                let trimmed = redacted.trim();
                if !trimmed.is_empty() {
                    dialog.push((false, trimmed.to_string()));
                }
            }
            _ => {}
        }
    }

    let recent: Vec<(bool, &str)> = {
        let slice = &dialog[dialog.len().saturating_sub(RECENT_MESSAGE_WINDOW)..];
        if slice.iter().any(|(is_user, _)| *is_user) {
            slice
                .iter()
                .map(|(is_user, text)| (*is_user, text.as_str()))
                .collect()
        } else {
            let (_, latest_user_text) = dialog.iter().rev().find(|(is_user, _)| *is_user)?;
            let tail_len = RECENT_MESSAGE_WINDOW.saturating_sub(1);
            let tail = &dialog[dialog.len().saturating_sub(tail_len)..];
            let mut merged = Vec::with_capacity(1 + tail.len());
            merged.push((true, latest_user_text.as_str()));
            merged.extend(tail.iter().map(|(is_user, text)| (*is_user, text.as_str())));
            merged
        }
    };

    let mut transcript = String::new();
    let mut latest_user: Option<(usize, &str)> = None;
    for (is_user, text) in &recent {
        let prefix = if *is_user { "User: " } else { "Assistant: " };
        if !transcript.is_empty() {
            transcript.push('\n');
        }
        if *is_user {
            latest_user = Some((transcript.chars().count() + prefix.chars().count(), *text));
        }
        transcript.push_str(prefix);
        transcript.push_str(text);
    }

    let total_chars = transcript.chars().count();
    if total_chars <= MAX_CONVERSATION_CHARS {
        return Some(transcript);
    }

    let overflow = total_chars - MAX_CONVERSATION_CHARS;
    let header = match latest_user {
        Some((offset, user_text)) if offset < overflow => {
            let cut = char_boundary_index(user_text, MAX_USER_LANGUAGE_SAMPLE_CHARS);
            format!(
                "User (language sample): {}\n\nRecent conversation excerpt:\n",
                &user_text[..cut]
            )
        }
        _ => String::new(),
    };
    let header_chars = header.chars().count();
    let keep_tail_chars = MAX_CONVERSATION_CHARS.saturating_sub(header_chars);
    let drop_chars = total_chars.saturating_sub(keep_tail_chars);
    let tail_start = char_boundary_index(&transcript, drop_chars);
    Some(format!("{header}{}", &transcript[tail_start..]))
}

fn extract_title_candidate(raw: &str) -> Option<String> {
    let stripped = strip_markdown_code_fence(raw);
    if stripped.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(stripped) {
        Ok(Value::Object(map)) => map
            .get("title")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        Ok(Value::String(s)) => Some(s),
        Ok(_) => None,
        Err(_) => {
            if stripped.starts_with('{') {
                return None;
            }
            stripped
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(ToString::to_string)
        }
    }
}

pub fn sanitize_title(raw: &str) -> String {
    let without_escapes = strip_terminal_escapes(raw);
    let mut t = without_escapes.trim().to_string();

    for _ in 0..4 {
        let next = strip_title_wrappers_once(&t);
        if next == t {
            break;
        }
        t = next;
    }

    let collapsed = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let cut = char_boundary_index(&collapsed, SESSION_PREVIEW_TITLE_CHARS);
    collapsed[..cut].trim_end().to_string()
}

fn strip_title_wrappers_once(s: &str) -> String {
    let mut t = s.trim();

    for (open, close) in [
        ('「', '」'),
        ('『', '』'),
        ('【', '】'),
        ('〈', '〉'),
        ('《', '》'),
    ] {
        if t.starts_with(open) && t.ends_with(close) && matching_close_at_end(t, open, close) {
            t = t[open.len_utf8()..t.len() - close.len_utf8()].trim();
            continue;
        }
        if t.starts_with(open) {
            if let Some(end_idx) = t.find(close) {
                let inner_after = t[end_idx + close.len_utf8()..].trim();
                if !inner_after.is_empty() {
                    t = inner_after;
                }
            }
        }
        if t.ends_with(close) {
            if let Some(start_idx) = t.rfind(open) {
                let before = t[..start_idx].trim();
                if !before.is_empty() {
                    t = before;
                }
            }
        }
    }

    t = t.trim_start_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '>' | '*' | '-' | '#' | '`' | '"' | '\'' | '_' | '“' | '”' | '‘' | '’' | '«' | '»'
            )
    });
    t = t.trim_end_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '*' | '`' | '"' | '\'' | '_' | '“' | '”' | '‘' | '’' | '«' | '»'
            )
    });
    t = t.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | '!' | '?' | '。' | '！' | '？' | ',' | '，' | ';' | '；' | ':' | '：'
        )
    });
    t.trim().to_string()
}

fn matching_close_at_end(s: &str, open: char, close: char) -> bool {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return idx + ch.len_utf8() == s.len();
            }
        }
    }
    false
}

pub fn is_prompt_example_echo(title: &str) -> bool {
    let normalized = normalize_for_echo_compare(title);
    if normalized.is_empty() {
        return true;
    }
    TITLE_PROMPT_EXAMPLE_TITLES
        .iter()
        .any(|example| normalize_for_echo_compare(example) == normalized)
}

fn normalize_for_echo_compare(s: &str) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = collapsed.to_lowercase();
    lower
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}
