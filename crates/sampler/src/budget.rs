use std::io::{self, Write};

use protocol::{ApiBackend, ConversationItem, ConversationRequest, ProviderScope};

// Token estimates intentionally stay lightweight and provider-independent. Keep
// additional room for chat templates and tokenizer differences that are not
// represented in ConversationRequest.
pub(crate) const REQUEST_TOKEN_SAFETY_MARGIN: u64 = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestTokenEstimate {
    input_tokens: u64,
    conservative_input_tokens: u64,
}

impl RequestTokenEstimate {
    pub fn input_tokens(self) -> u64 {
        self.input_tokens
    }

    pub fn conservative_input_tokens(self) -> u64 {
        self.conservative_input_tokens
    }

    #[cfg(any(test, feature = "test-util", feature = "test-support"))]
    pub fn from_raw_for_test(input_tokens: u64, conservative_input_tokens: u64) -> Self {
        Self {
            input_tokens,
            conservative_input_tokens,
        }
    }
}

/// Conservative cost of one model-facing text part, without envelope or images.
pub fn conservative_text_tokens(text: &str) -> u64 {
    let mut estimate = TokenEstimateBuilder::default();
    estimate.add_text(text);
    estimate.conservative_tokens
}

pub fn estimate_request_token_budget(request: &ConversationRequest) -> RequestTokenEstimate {
    estimate_with_parts(request, |_, _| {})
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenPart {
    Body(usize),
    Image(usize, usize),
    Call(usize, usize),
    Definition(usize),
    Choice,
}

pub fn estimate_with_parts(
    request: &ConversationRequest,
    visit: impl FnMut(TokenPart, std::ops::Range<usize>),
) -> RequestTokenEstimate {
    estimate_projected(
        request,
        crate::ImageBudget::default().omitted(&request.items),
        visit,
    )
}

pub(crate) fn estimate_projected(
    request: &ConversationRequest,
    omitted_images: usize,
    mut visit: impl FnMut(TokenPart, std::ops::Range<usize>),
) -> RequestTokenEstimate {
    let mut estimate = TokenEstimateBuilder {
        omitted_images,
        ..Default::default()
    };
    for (index, item) in request.items.iter().enumerate() {
        estimate.add_item(index, item, &request.provider_scope, &mut visit);
    }
    for (index, tool) in request.tools.iter().enumerate() {
        measured_part(
            &mut estimate,
            TokenPart::Definition(index),
            &mut visit,
            |estimate| {
                estimate.add_text(&tool.name);
                estimate.add_text(&tool.description);
                estimate.add_json(&tool.parameters);
            },
        );
    }
    if let protocol::ToolChoice::Named(name) = &request.tool_choice {
        measured_part(&mut estimate, TokenPart::Choice, &mut visit, |estimate| {
            estimate.add_text(name);
        });
    }
    estimate.finish()
}

pub(crate) fn effective_max_completion_tokens(
    token_estimate: RequestTokenEstimate,
    context_window: u64,
    configured_max_completion_tokens: u32,
) -> u32 {
    if context_window == 0 || configured_max_completion_tokens == 0 {
        return 0;
    }
    let available = context_window
        .saturating_sub(token_estimate.conservative_input_tokens)
        .saturating_sub(REQUEST_TOKEN_SAFETY_MARGIN)
        .max(1);
    configured_max_completion_tokens.min(available.min(u64::from(u32::MAX)) as u32)
}

/// OpenAI Responses rejects `max_output_tokens` below 16. Chat Completions and
/// Messages accept a single output token.
pub fn minimum_output_tokens(backend: ApiBackend) -> u32 {
    match backend {
        ApiBackend::Responses => 16,
        ApiBackend::ChatCompletions | ApiBackend::Messages => 1,
    }
}

/// Input limit for a replacement history that must leave room to sample.
pub fn max_input_for_next_request(window: u64, backend: ApiBackend) -> u64 {
    window
        .saturating_sub(REQUEST_TOKEN_SAFETY_MARGIN)
        .saturating_sub(u64::from(minimum_output_tokens(backend)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputBudgetShortfall {
    pub available: u32,
    pub minimum: u32,
}

/// Tokens safe to send, or a shortfall when the clamped room is below the
/// endpoint minimum. The shortfall is not raised to the minimum: that would
/// spend the safety margin. The sampler reports it as context overflow so the
/// session compacts, then surfaces the error if the room is still too small.
pub fn resolve_output_budget(
    token_estimate: RequestTokenEstimate,
    context_window: u64,
    configured_max_completion_tokens: u32,
    minimum_output_tokens: u32,
) -> Result<u32, OutputBudgetShortfall> {
    let available = effective_max_completion_tokens(
        token_estimate,
        context_window,
        configured_max_completion_tokens,
    );
    if context_window == 0
        || configured_max_completion_tokens == 0
        || available >= minimum_output_tokens
    {
        Ok(available)
    } else {
        Err(OutputBudgetShortfall {
            available,
            minimum: minimum_output_tokens,
        })
    }
}

pub(crate) fn bound_output(
    e: RequestTokenEstimate,
    w: Option<u64>,
    cap: u32,
    min: u32,
) -> Result<u32, OutputBudgetShortfall> {
    match w {
        Some(n) => resolve_output_budget(e, n, cap, min),
        None => Ok(cap),
    }
}

#[derive(Default)]
struct TokenEstimateBuilder {
    omitted_images: usize,
    bytes: usize,
    conservative_tokens: u64,
}

const IMAGE_ESTIMATE_CHARS: usize = 24_000;

fn measured_part(
    builder: &mut TokenEstimateBuilder,
    part: TokenPart,
    visit: &mut impl FnMut(TokenPart, std::ops::Range<usize>),
    apply: impl FnOnce(&mut TokenEstimateBuilder),
) {
    let start = builder.bytes;
    apply(builder);
    if builder.bytes > start {
        visit(part, start..builder.bytes);
    }
}

// This sink is only used with serde_json, whose complete output is valid UTF-8.
// A non-ASCII scalar starts at a non-continuation byte, even when a write ends
// in the middle of that scalar. Individual write buffers need not be valid UTF-8.
#[derive(Default)]
struct JsonTokenCounter {
    bytes: usize,
    ascii_chars: u64,
    non_ascii_chars: u64,
}

impl Write for JsonTokenCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        for &byte in buf {
            if byte.is_ascii() {
                self.ascii_chars = self.ascii_chars.saturating_add(1);
            } else if byte & 0xc0 != 0x80 {
                self.non_ascii_chars = self.non_ascii_chars.saturating_add(1);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TokenEstimateBuilder {
    fn add_json<T: serde::Serialize + ?Sized>(&mut self, value: &T) {
        let mut count = JsonTokenCounter::default();
        if serde_json::to_writer(&mut count, value).is_ok() {
            self.add_json_count(count);
        }
    }

    fn add_json_count(&mut self, count: JsonTokenCounter) {
        self.bytes = self.bytes.saturating_add(count.bytes);
        self.conservative_tokens = self
            .conservative_tokens
            .saturating_add(count.ascii_chars.saturating_add(3).saturating_div(4))
            .saturating_add(count.non_ascii_chars.saturating_mul(2));
    }

    fn add_image_row(
        &mut self,
        index: usize,
        content: &str,
        count: usize,
        visit: &mut impl FnMut(TokenPart, std::ops::Range<usize>),
    ) {
        let skip = count.min(self.omitted_images);
        self.omitted_images -= skip;
        measured_part(self, TokenPart::Body(index), visit, |estimate| {
            if skip == 0 {
                estimate.add_text(content);
            } else {
                let separator = if content.is_empty() { "" } else { "\n" };
                estimate.add_text_parts(&[
                    content,
                    separator,
                    protocol::RequestBuilder::IMAGE_OMISSION,
                ]);
            }
        });
        for image in skip..count {
            measured_part(self, TokenPart::Image(index, image), visit, |estimate| {
                estimate.bytes = estimate.bytes.saturating_add(IMAGE_ESTIMATE_CHARS);
                estimate.conservative_tokens = estimate
                    .conservative_tokens
                    .saturating_add(IMAGE_ESTIMATE_CHARS.div_ceil(4) as u64);
            });
        }
    }

    fn add_item(
        &mut self,
        index: usize,
        item: &ConversationItem,
        request_scope: &ProviderScope,
        visit: &mut impl FnMut(TokenPart, std::ops::Range<usize>),
    ) {
        match item {
            ConversationItem::System(item) => {
                measured_part(self, TokenPart::Body(index), visit, |estimate| {
                    estimate.add_text(&item.content)
                });
            }
            ConversationItem::User(item) => {
                self.add_image_row(index, &item.content, item.images.len(), visit);
            }
            ConversationItem::Assistant(item) => {
                measured_part(self, TokenPart::Body(index), visit, |estimate| {
                    estimate.add_text(&item.content)
                });
                for (call_index, call) in item.tool_calls.iter().enumerate() {
                    measured_part(
                        self,
                        TokenPart::Call(index, call_index),
                        visit,
                        |estimate| {
                            estimate.add_text(&call.name);
                            estimate.add_text(&call.arguments);
                        },
                    );
                }
            }
            ConversationItem::ToolResult(item) => {
                self.add_image_row(index, &item.content, item.images.len(), visit);
            }
            ConversationItem::SystemReminder(item) => {
                measured_part(self, TokenPart::Body(index), visit, |estimate| {
                    estimate.add_text(&item.content)
                });
            }
            ConversationItem::Reasoning(item) => {
                if &item.scope != request_scope {
                    return;
                }
                if request_scope.backend == ApiBackend::ChatCompletions {
                    if let Some(text) = item.text.as_deref().filter(|text| !text.trim().is_empty())
                    {
                        measured_part(self, TokenPart::Body(index), visit, |estimate| {
                            estimate.add_text(text)
                        });
                    }
                    return;
                }
                if let Some(raw) = &item.raw {
                    measured_part(self, TokenPart::Body(index), visit, |estimate| {
                        estimate.add_text(raw.as_json_str())
                    });
                } else {
                    if let Some(text) = &item.text {
                        measured_part(self, TokenPart::Body(index), visit, |estimate| {
                            estimate.add_text(text)
                        });
                    }
                    if let Some(encrypted) = &item.encrypted {
                        measured_part(self, TokenPart::Body(index), visit, |estimate| {
                            estimate.add_text(encrypted)
                        });
                    }
                }
            }
            ConversationItem::BackendToolCall(item) => {
                if request_scope.backend == ApiBackend::Responses && &item.scope == request_scope {
                    measured_part(self, TokenPart::Body(index), visit, |estimate| {
                        estimate.add_text(item.raw.as_json_str())
                    });
                }
            }
            ConversationItem::SessionMeta(_) | ConversationItem::Route(_) => {}
            ConversationItem::BackgroundTaskNotice(item) => {
                measured_part(self, TokenPart::Body(index), visit, |estimate| {
                    estimate.add_text(&protocol::background_task_notice_fragment(item))
                });
            }
            ConversationItem::AgentMessage(item) => {
                measured_part(self, TokenPart::Body(index), visit, |estimate| {
                    estimate.add_text(&protocol::agent_message_fragment(item))
                });
            }
            ConversationItem::TurnAborted(item) => {
                measured_part(self, TokenPart::Body(index), visit, |estimate| {
                    estimate.add_text(&protocol::turn_aborted_fragment(item))
                });
            }
        }
    }

    fn add_text(&mut self, text: &str) {
        self.add_text_parts(&[text]);
    }

    // A projected omission marker belongs to the same text part. Count it
    // without allocating a second copy of a potentially large user row.
    fn add_text_parts(&mut self, parts: &[&str]) {
        for part in parts {
            self.bytes = self.bytes.saturating_add(part.len());
        }
        let mut ascii_chars = 0u64;
        let mut non_ascii_chars = 0u64;
        let mut digits_or_punctuation = 0u64;
        for character in parts.iter().flat_map(|part| part.chars()) {
            if character.is_ascii() {
                ascii_chars = ascii_chars.saturating_add(1);
                digits_or_punctuation +=
                    u64::from(character.is_ascii_digit() || character.is_ascii_punctuation());
            } else {
                // Provider tokenizers vary considerably for CJK, emoji, and other
                // Unicode text. Two tokens per scalar is intentionally conservative.
                non_ascii_chars = non_ascii_chars.saturating_add(1);
            }
        }
        // Large hex dumps, IDs and compact JSON often tokenize much more
        // densely than prose. Keep byte-based attribution stable.
        let per_token = if ascii_chars >= 1024 && digits_or_punctuation >= ascii_chars.div_ceil(4) {
            2
        } else {
            4
        };
        self.conservative_tokens = self
            .conservative_tokens
            .saturating_add(ascii_chars.div_ceil(per_token))
            .saturating_add(non_ascii_chars.saturating_mul(2));
    }

    fn finish(self) -> RequestTokenEstimate {
        RequestTokenEstimate {
            input_tokens: ((self.bytes.saturating_add(3)) / 4) as u64,
            conservative_input_tokens: self.conservative_tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(content: String) -> ConversationRequest {
        ConversationRequest::new(
            protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "test-model",
            ),
            vec![ConversationItem::user(content)],
            vec![],
        )
    }

    #[test]
    fn dense_ascii_reserves_more_room_than_prose_without_changing_attribution() {
        for text in [
            "0123456789abcdef".repeat(25_000),
            r#"{"id":1234,"v":[1,2,3]}"#.repeat(1024),
        ] {
            let len = text.len() as u64;
            let estimate = estimate_request_token_budget(&request(text));
            assert_eq!(estimate.input_tokens(), len.div_ceil(4));
            assert_eq!(estimate.conservative_input_tokens(), len.div_ceil(2));
        }
        let words = estimate_request_token_budget(&request("ordinary words ".repeat(1000)));
        assert_eq!(words.conservative_input_tokens(), words.input_tokens());
    }

    #[test]
    fn attribution_preserves_rounding() {
        let mut req = request("a".into());
        req.items.push(ConversationItem::user("中"));
        let mut rows = vec![];
        let measured = estimate_with_parts(&req, |_, range| {
            rows.push(range.end.div_ceil(4) - range.start.div_ceil(4));
        });
        assert_eq!(rows, [1, 0]);
        assert_eq!(measured, estimate_request_token_budget(&req));
        assert_eq!(
            (
                measured.input_tokens(),
                measured.conservative_input_tokens()
            ),
            (1, 3)
        );
    }

    #[test]
    fn json_count_matches_independent_string_estimates() {
        let schemas = [
            serde_json::json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            serde_json::json!({"描述": "中文😀é"}),
            serde_json::json!({"escaped": "quote: \" slash: \\ newline:\n tab:\t control:\u{0001}"}),
            serde_json::json!(null),
        ];
        for schema in schemas {
            let mut expected = TokenEstimateBuilder::default();
            expected.add_text(&serde_json::to_string(&schema).unwrap());
            let mut actual = TokenEstimateBuilder::default();
            actual.add_json(&schema);
            assert_eq!(actual.bytes, expected.bytes, "{schema:?}");
            assert_eq!(
                actual.conservative_tokens, expected.conservative_tokens,
                "{schema:?}"
            );
            assert_eq!(actual.finish(), expected.finish(), "{schema:?}");
        }
    }

    #[test]
    fn each_tool_schema_rounds_ascii_independently() {
        let mut request = request(String::new());
        request.tools = vec![
            protocol::ToolSpec {
                name: String::new(),
                description: String::new(),
                parameters: serde_json::json!(0),
            },
            protocol::ToolSpec {
                name: String::new(),
                description: String::new(),
                parameters: serde_json::json!(0),
            },
        ];
        // Each "0" rounds to one token, whereas their combined bytes round to one.
        let mut reference = TokenEstimateBuilder::default();
        for tool in &request.tools {
            reference.add_text(&tool.name);
            reference.add_text(&tool.description);
            reference.add_text(&serde_json::to_string(&tool.parameters).unwrap());
        }
        let actual = estimate_request_token_budget(&request);
        assert_eq!(actual, reference.finish());
        assert_eq!(actual.conservative_input_tokens(), 2);
        assert_eq!(actual.input_tokens(), 1);
    }

    #[test]
    fn named_tool_choice_counts_the_declaration_and_selected_name() {
        let mut request = request(String::new());
        request.tools.push(protocol::ToolSpec {
            name: "respond_approval".into(),
            description: "Reply".into(),
            parameters: serde_json::json!({"type": "object"}),
        });

        let auto = estimate_request_token_budget(&request);
        assert_eq!(auto.input_tokens(), 10);
        assert_eq!(auto.conservative_input_tokens(), 11);

        request.tool_choice = protocol::ToolChoice::Named("respond_approval".into());
        let named = estimate_request_token_budget(&request);
        assert_eq!(named.input_tokens(), 14);
        assert_eq!(named.conservative_input_tokens(), 15);
    }

    #[test]
    fn json_counter_accepts_every_byte_chunk_boundary() {
        let schema = serde_json::json!({"中文😀": "é\n\"\\a"});
        let serialized = serde_json::to_string(&schema).unwrap();
        let mut reference = TokenEstimateBuilder::default();
        reference.add_text(&serialized);
        let expected = reference.finish();
        for chunk_size in 1..=serialized.len() {
            let mut counter = JsonTokenCounter::default();
            for chunk in serialized.as_bytes().chunks(chunk_size) {
                counter.write_all(chunk).unwrap();
            }
            let mut actual = TokenEstimateBuilder::default();
            actual.add_json_count(counter);
            assert_eq!(actual.finish(), expected, "chunk size {chunk_size}");
        }
        // Also exercise every possible two-part split, including inside UTF-8 scalars.
        for split in 0..=serialized.len() {
            let mut counter = JsonTokenCounter::default();
            counter.write_all(&serialized.as_bytes()[..split]).unwrap();
            counter.write_all(&serialized.as_bytes()[split..]).unwrap();
            assert_eq!(counter.bytes, serialized.len());
            assert_eq!(
                counter.ascii_chars,
                serialized.chars().filter(char::is_ascii).count() as u64
            );
            assert_eq!(
                counter.non_ascii_chars,
                serialized.chars().filter(|c| !c.is_ascii()).count() as u64
            );
        }
    }

    #[test]
    fn failed_json_serialization_does_not_change_estimate() {
        struct FailsAfterPrefix;
        impl serde::Serialize for FailsAfterPrefix {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element("中")?;
                Err(serde::ser::Error::custom("synthetic failure"))
            }
        }
        let mut estimate = TokenEstimateBuilder::default();
        estimate.add_text("existing😀");
        let before = (estimate.bytes, estimate.conservative_tokens);
        let mut partial = JsonTokenCounter::default();
        assert!(serde_json::to_writer(&mut partial, &FailsAfterPrefix).is_err());
        assert!(partial.bytes > 0);
        estimate.add_json(&FailsAfterPrefix);
        assert_eq!((estimate.bytes, estimate.conservative_tokens), before);
    }

    #[test]
    fn json_counts_and_builder_saturate_like_text_estimates() {
        let mut counter = JsonTokenCounter {
            bytes: usize::MAX - 1,
            ascii_chars: u64::MAX - 1,
            non_ascii_chars: u64::MAX - 1,
        };
        counter.write_all("aa中中".as_bytes()).unwrap();
        assert_eq!(counter.bytes, usize::MAX);
        assert_eq!(counter.ascii_chars, u64::MAX);
        assert_eq!(counter.non_ascii_chars, u64::MAX);
        let mut ascii_overflow = TokenEstimateBuilder::default();
        ascii_overflow.add_json_count(JsonTokenCounter {
            bytes: 0,
            ascii_chars: u64::MAX,
            non_ascii_chars: 0,
        });
        assert_eq!(ascii_overflow.conservative_tokens, u64::MAX / 4);
        let mut scalar_overflow = TokenEstimateBuilder::default();
        scalar_overflow.add_json_count(JsonTokenCounter {
            bytes: 0,
            ascii_chars: 0,
            non_ascii_chars: u64::MAX,
        });
        assert_eq!(scalar_overflow.conservative_tokens, u64::MAX);

        let mut expected = TokenEstimateBuilder {
            bytes: usize::MAX - 1,
            conservative_tokens: u64::MAX - 1,
            ..Default::default()
        };
        let mut actual = TokenEstimateBuilder {
            bytes: usize::MAX - 1,
            conservative_tokens: u64::MAX - 1,
            ..Default::default()
        };
        let schema = serde_json::json!("中a");
        expected.add_text(&serde_json::to_string(&schema).unwrap());
        actual.add_json(&schema);
        assert_eq!(actual.bytes, usize::MAX);
        assert_eq!(actual.conservative_tokens, u64::MAX);
        let result = actual.finish();
        assert_eq!(result.input_tokens(), (usize::MAX / 4) as u64);
        assert_eq!(result, expected.finish());
    }

    #[test]
    fn keeps_configured_limit_when_context_has_room() {
        let request = request("hi".into());
        assert_eq!(
            effective_max_completion_tokens(
                estimate_request_token_budget(&request),
                131_072,
                8_192
            ),
            8_192
        );
    }

    #[test]
    fn caps_output_to_estimated_remaining_context() {
        let request = request("hi".into());
        assert_eq!(
            effective_max_completion_tokens(estimate_request_token_budget(&request), 4_096, 8_192),
            3_071
        );
    }

    #[test]
    fn non_ascii_input_uses_a_conservative_limit_estimate() {
        let request = request("中".repeat(1_000));
        assert_eq!(
            effective_max_completion_tokens(estimate_request_token_budget(&request), 4_096, 8_192),
            1_072
        );
    }

    #[test]
    fn leaves_one_output_token_when_input_exhausts_context() {
        let request = request("x".repeat(16_384));
        assert_eq!(
            effective_max_completion_tokens(estimate_request_token_budget(&request), 4_096, 8_192),
            1
        );
    }

    #[test]
    fn bg_contract_report_wire_budget() {
        let agent_msg = protocol::AgentMessageItem {
            notice_seq: 1,
            message_id: "msg-1".into(),
            sender_session_id: "sess-agent".into(),
            sender_path: "/root/agent".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("turn-1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "n".repeat(40),
            truncated: false,
            background_tasks: Some(serde_json::from_value(serde_json::json!({
                "owner_agent_path":"/root/agent",
                "detached_running":[{"task_id":"b-41","status":"running","command_summary":"npm run dev"}]
            })).unwrap()),
        };
        let expected_agent_fragment = protocol::agent_message_fragment(&agent_msg);
        assert!(expected_agent_fragment.contains("b-41"));
        for backend in [
            protocol::ApiBackend::ChatCompletions,
            protocol::ApiBackend::Messages,
            protocol::ApiBackend::Responses,
        ] {
            let with_notice = ConversationRequest::new(
                protocol::ProviderScope::new(backend, "test", "test-model"),
                vec![ConversationItem::AgentMessage(agent_msg.clone())],
                vec![],
            );
            assert_eq!(
                estimate_request_token_budget(&with_notice).input_tokens(),
                expected_agent_fragment.len().div_ceil(4) as u64
            );
        }
    }

    #[test]
    fn agent_message_counts_in_budget() {
        let scope = protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "test-model",
        );
        let base =
            ConversationRequest::new(scope.clone(), vec![ConversationItem::user("hi")], vec![]);
        let agent_msg = protocol::AgentMessageItem {
            notice_seq: 1,
            message_id: "msg-1".into(),
            sender_session_id: "sess-agent".into(),
            sender_path: "/root/agent".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("turn-1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "n".repeat(40),
            background_tasks: None,
            truncated: false,
        };
        let expected_agent_fragment = protocol::agent_message_fragment(&agent_msg);
        let with_notice = ConversationRequest::new(
            scope.clone(),
            vec![ConversationItem::AgentMessage(agent_msg)],
            vec![],
        );
        assert_eq!(
            estimate_request_token_budget(&with_notice).input_tokens(),
            (expected_agent_fragment.len() as u64).saturating_add(3) / 4
        );

        let bg_item = protocol::BackgroundTaskNoticeItem {
            notice_seq: 1,
            delivery_id: "deliv-1".into(),
            entries: vec![protocol::BackgroundTaskNoticeEntry {
                task_id: "task-1".into(),
                status: protocol::BackgroundTaskNoticeStatus::Completed,
                exit_code: Some(0),
                signal: None,
                duration_ms: Some(100),
                label: "echo hi".into(),
                output_note: None,
                cleanup_unconfirmed: false,
            }],
            remaining_pending: 0,
            summary: "summary text".into(),
        };
        let expected_fragment = protocol::background_task_notice_fragment(&bg_item);
        let with_bg_notice = ConversationRequest::new(
            scope.clone(),
            vec![ConversationItem::BackgroundTaskNotice(bg_item)],
            vec![],
        );
        let bg_tokens = estimate_request_token_budget(&with_bg_notice).input_tokens();
        assert_eq!(
            bg_tokens,
            (expected_fragment.len() as u64).saturating_add(3) / 4
        );
        let with_meta = ConversationRequest::new(
            scope,
            vec![
                ConversationItem::user("hi"),
                ConversationItem::SessionMeta(protocol::SessionMetaItem {
                    title: Some("title".into()),
                    manual: true,
                    creation_source: None,
                }),
                ConversationItem::Route(protocol::RouteItem {
                    provider: "provider".into(),
                    model: "model".into(),
                    thinking: None,
                }),
            ],
            vec![],
        );
        assert_eq!(
            estimate_request_token_budget(&with_meta).input_tokens(),
            estimate_request_token_budget(&base).input_tokens()
        );
    }

    #[test]
    fn user_and_tool_result_images_increase_the_sampler_budget() {
        let text_only = ConversationRequest::new(
            protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "test-model",
            ),
            vec![
                ConversationItem::user("hi"),
                ConversationItem::tool_result("call", "out"),
            ],
            vec![],
        );
        let mut with_images = text_only.clone();
        match &mut with_images.items[0] {
            ConversationItem::User(user) => {
                user.images
                    .push(protocol::ImageRef::remote("https://example.com/u.png").unwrap());
            }
            other => panic!("{other:?}"),
        }
        match &mut with_images.items[1] {
            ConversationItem::ToolResult(tool) => {
                tool.images.push(protocol::ImageRef::path("/tmp/t.png"));
            }
            other => panic!("{other:?}"),
        }
        let delta = estimate_request_token_budget(&with_images).input_tokens()
            - estimate_request_token_budget(&text_only).input_tokens();
        assert_eq!(delta, 2 * 6_000);
    }

    #[test]
    fn zero_limits_are_not_rewritten_to_one() {
        let request = request("hi".into());
        let estimate = estimate_request_token_budget(&request);

        assert_eq!(effective_max_completion_tokens(estimate, 0, 8_192), 0);
        assert_eq!(effective_max_completion_tokens(estimate, 4_096, 0), 0);
        assert_eq!(resolve_output_budget(estimate, 0, 8_192, 16), Ok(0));
        assert_eq!(resolve_output_budget(estimate, 4_096, 0, 16), Ok(0));
    }

    #[test]
    fn responses_minimum_rejects_the_four_k_repro_budget() {
        // 4096 - 3065 - 1024 safety margin = 7, under the Responses floor of 16.
        let estimate = RequestTokenEstimate::from_raw_for_test(3_065, 3_065);
        assert_eq!(effective_max_completion_tokens(estimate, 4_096, 8_192), 7);
        assert_eq!(
            resolve_output_budget(
                estimate,
                4_096,
                8_192,
                minimum_output_tokens(protocol::ApiBackend::Responses)
            ),
            Err(OutputBudgetShortfall {
                available: 7,
                minimum: 16,
            })
        );
        assert_eq!(
            resolve_output_budget(
                estimate,
                4_096,
                8_192,
                minimum_output_tokens(protocol::ApiBackend::ChatCompletions)
            ),
            Ok(7)
        );
        assert_eq!(
            resolve_output_budget(
                estimate,
                4_096,
                8_192,
                minimum_output_tokens(protocol::ApiBackend::Messages)
            ),
            Ok(7)
        );
    }

    #[test]
    fn responses_budget_at_the_minimum_is_sent() {
        // 4096 - 3056 - 1024 = 16.
        let estimate = RequestTokenEstimate::from_raw_for_test(3_056, 3_056);
        assert_eq!(resolve_output_budget(estimate, 4_096, 8_192, 16), Ok(16));
        let under = RequestTokenEstimate::from_raw_for_test(3_057, 3_057);
        assert_eq!(
            resolve_output_budget(under, 4_096, 8_192, 16),
            Err(OutputBudgetShortfall {
                available: 15,
                minimum: 16,
            })
        );
    }

    #[test]
    fn agent_message_budget_counts_fragment() {
        let scope = protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "test-model",
        );
        let agent_msg = protocol::AgentMessageItem {
            notice_seq: 7,
            message_id: "msg-1".into(),
            sender_session_id: "sess-build".into(),
            sender_path: "/root/build".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("turn-9".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "line1\nline2".into(),
            background_tasks: None,
            truncated: false,
        };
        let aborted = protocol::TurnAbortedItem {
            reason: "fork_boundary".into(),
        };
        let expected_agent_fragment = protocol::agent_message_fragment(&agent_msg);
        let expected_aborted_fragment = protocol::turn_aborted_fragment(&aborted);
        let req = ConversationRequest::new(
            scope,
            vec![
                ConversationItem::AgentMessage(agent_msg),
                ConversationItem::TurnAborted(aborted),
            ],
            vec![],
        );
        let total_bytes = expected_agent_fragment.len() + expected_aborted_fragment.len();
        let estimate = estimate_request_token_budget(&req);
        assert_eq!(
            estimate.input_tokens(),
            (total_bytes as u64).saturating_add(3) / 4
        );
        assert!(estimate.conservative_input_tokens() >= estimate.input_tokens());
    }

    #[test]
    fn estimate_request_token_budget_matches_provider_scope_wire_omission() {
        let responses_scope =
            protocol::ProviderScope::new(protocol::ApiBackend::Responses, "openai", "gpt-test");
        let other_responses_scope = protocol::ProviderScope::new(
            protocol::ApiBackend::Responses,
            "other-openai",
            "gpt-test",
        );
        let messages_scope = protocol::ProviderScope::new(
            protocol::ApiBackend::Messages,
            "anthropic",
            "claude-test",
        );
        let chat_scope = protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "openai-chat",
            "gpt-chat",
        );

        let large_text = "t".repeat(4_096);
        let large_encrypted = "e".repeat(16_384);
        let large_raw = serde_json::json!({
            "type": "web_search_call",
            "id": "ws_1",
            "status": "completed",
            "payload": "r".repeat(16_384),
        })
        .to_string();

        let base_items = vec![
            ConversationItem::user("hello"),
            ConversationItem::assistant("world", vec![]),
        ];
        let mut with_responses_state = base_items.clone();
        with_responses_state.push(ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: responses_scope.clone(),
            text: Some(large_text.clone()),
            encrypted: Some(large_encrypted.clone()),
            id: Some("rs_1".into()),
            raw: None,
            duration_ms: None,
        }));
        with_responses_state.push(ConversationItem::BackendToolCall(
            protocol::BackendToolCallItem {
                scope: responses_scope.clone(),
                id: "ws_1".into(),
                name: "web_search_call".into(),
                raw: protocol::ProviderRawItem::new(large_raw.clone()).unwrap(),
                summary: None,
            },
        ));

        let base_messages = estimate_request_token_budget(&ConversationRequest::new(
            messages_scope.clone(),
            base_items.clone(),
            vec![],
        ));
        let foreign_messages = estimate_request_token_budget(&ConversationRequest::new(
            messages_scope,
            with_responses_state.clone(),
            vec![],
        ));
        assert_eq!(
            foreign_messages.input_tokens(),
            base_messages.input_tokens(),
            "foreign Messages scope must omit Responses reasoning and backend tool calls"
        );

        let base_other_responses = estimate_request_token_budget(&ConversationRequest::new(
            other_responses_scope.clone(),
            base_items.clone(),
            vec![],
        ));
        let foreign_responses = estimate_request_token_budget(&ConversationRequest::new(
            other_responses_scope,
            with_responses_state.clone(),
            vec![],
        ));
        assert_eq!(
            foreign_responses.input_tokens(),
            base_other_responses.input_tokens(),
            "different Responses origin scope must omit foreign reasoning and backend tool calls"
        );

        let matching_responses = estimate_request_token_budget(&ConversationRequest::new(
            responses_scope,
            with_responses_state,
            vec![],
        ));
        assert!(
            matching_responses.input_tokens() > base_other_responses.input_tokens() + 8_000,
            "matching Responses scope must count both Reasoning and BackendToolCall"
        );

        let mut chat_items = base_items.clone();
        chat_items.push(ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: chat_scope.clone(),
            text: Some(large_text.clone()),
            encrypted: Some(large_encrypted),
            id: None,
            raw: None,
            duration_ms: None,
        }));
        chat_items.push(ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: chat_scope.clone(),
            text: Some("   \n\t  ".into()),
            encrypted: Some("ignored-whitespace-reasoning".into()),
            id: None,
            raw: None,
            duration_ms: None,
        }));
        chat_items.push(ConversationItem::BackendToolCall(
            protocol::BackendToolCallItem {
                scope: chat_scope.clone(),
                id: "ws_chat".into(),
                name: "web_search_call".into(),
                raw: protocol::ProviderRawItem::new(large_raw).unwrap(),
                summary: None,
            },
        ));
        let mut expected_chat_only_text = base_items;
        expected_chat_only_text.push(ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: chat_scope.clone(),
            text: Some(large_text),
            encrypted: None,
            id: None,
            raw: None,
            duration_ms: None,
        }));
        let chat_actual = estimate_request_token_budget(&ConversationRequest::new(
            chat_scope.clone(),
            chat_items,
            vec![],
        ));
        let chat_expected = estimate_request_token_budget(&ConversationRequest::new(
            chat_scope,
            expected_chat_only_text,
            vec![],
        ));
        assert_eq!(
            chat_actual.input_tokens(),
            chat_expected.input_tokens(),
            "matching ChatCompletions scope must count only non-empty Reasoning.text and ignore encrypted_content and BackendToolCall"
        );
    }

    #[test]
    fn unknown_window_preserves_output_cap() {
        let e = RequestTokenEstimate::from_raw_for_test(300_000, 300_000);
        assert_eq!(bound_output(e, None, 777, 16), Ok(777));
        assert!(bound_output(e, Some(256000), 777, 16).is_err());
        assert_eq!(bound_output(e, Some(301100), 777, 16), Ok(76));
    }
}
