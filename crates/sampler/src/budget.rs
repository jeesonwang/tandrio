use protocol::{ApiBackend, ConversationItem, ConversationRequest};

// Token estimates intentionally stay lightweight and provider-independent. Keep
// additional room for chat templates and tokenizer differences that are not
// represented in ConversationRequest.
const REQUEST_TOKEN_SAFETY_MARGIN: u64 = 1_024;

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

    pub fn from_raw_for_test(input_tokens: u64, conservative_input_tokens: u64) -> Self {
        Self {
            input_tokens,
            conservative_input_tokens,
        }
    }
}

pub fn estimate_request_token_budget(request: &ConversationRequest) -> RequestTokenEstimate {
    let mut estimate = TokenEstimateBuilder::default();
    for item in &request.items {
        estimate.add_item(item);
    }
    for tool in &request.tools {
        estimate.add_text(&tool.name);
        estimate.add_text(&tool.description);
        if let Ok(parameters) = serde_json::to_string(&tool.parameters) {
            estimate.add_text(&parameters);
        }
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

#[derive(Default)]
struct TokenEstimateBuilder {
    bytes: usize,
    conservative_tokens: u64,
}

const IMAGE_ESTIMATE_CHARS: usize = 24_000;

impl TokenEstimateBuilder {
    fn add_item(&mut self, item: &ConversationItem) {
        match item {
            ConversationItem::System(item) => self.add_text(&item.content),
            ConversationItem::User(item) => {
                self.add_text(&item.content);
                for _ in &item.images {
                    self.add_text(&"i".repeat(IMAGE_ESTIMATE_CHARS));
                }
            }
            ConversationItem::Assistant(item) => {
                self.add_text(&item.content);
                for call in &item.tool_calls {
                    self.add_text(&call.name);
                    self.add_text(&call.arguments);
                }
            }
            ConversationItem::ToolResult(item) => {
                self.add_text(&item.content);
                for _ in &item.images {
                    self.add_text(&"i".repeat(IMAGE_ESTIMATE_CHARS));
                }
            }
            ConversationItem::SystemReminder(item) => self.add_text(&item.content),
            ConversationItem::Reasoning(item) => {
                if let Some(raw) = &item.raw {
                    self.add_text(raw.as_json_str());
                } else {
                    if let Some(text) = &item.text {
                        self.add_text(text);
                    }
                    if let Some(encrypted) = &item.encrypted {
                        self.add_text(encrypted);
                    }
                }
            }
            ConversationItem::BackendToolCall(item) => {
                self.add_text(item.raw.as_json_str());
            }
            ConversationItem::SessionMeta(_) | ConversationItem::Route(_) => {}
            ConversationItem::BackgroundTaskNotice(item) => {
                self.add_text(&protocol::background_task_notice_fragment(item));
            }
            ConversationItem::AgentMessage(item) => {
                self.add_text(&protocol::agent_message_fragment(item));
            }
            ConversationItem::TurnAborted(item) => {
                self.add_text(&protocol::turn_aborted_fragment(item));
            }
        }
    }

    fn add_text(&mut self, text: &str) {
        self.bytes = self.bytes.saturating_add(text.len());
        let mut ascii_chars = 0u64;
        let mut non_ascii_chars = 0u64;
        for character in text.chars() {
            if character.is_ascii() {
                ascii_chars = ascii_chars.saturating_add(1);
            } else {
                // Provider tokenizers vary considerably for CJK, emoji, and other
                // Unicode text. Two tokens per scalar is intentionally conservative.
                non_ascii_chars = non_ascii_chars.saturating_add(1);
            }
        }
        self.conservative_tokens = self
            .conservative_tokens
            .saturating_add(ascii_chars.saturating_add(3).saturating_div(4))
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
}
