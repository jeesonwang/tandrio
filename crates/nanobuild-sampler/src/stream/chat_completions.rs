use crate::events::SamplingError;
use crate::stream::{opt_u64, pointer_u64, token_usage_from_fields, AccumTool, Delta};
use nanobuild_types::{
    validate_provider_state_limits, ApiBackend, ConversationItem, ConversationResponse,
    ProviderScope, ProviderStateError, ReasoningItem, StopReason, TokenUsage, ToolCall,
};

pub struct ChatCompletionsAccumulator {
    pub content: String,
    pub reasoning: String,
    pub tools: Vec<AccumTool>,
    pub saw_output: bool,
    pub saw_done: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
    pub scope: ProviderScope,
}

impl ChatCompletionsAccumulator {
    pub fn new(scope: ProviderScope) -> Self {
        debug_assert_eq!(
            scope.backend,
            ApiBackend::ChatCompletions,
            "ChatCompletionsAccumulator requires ChatCompletions provider_scope"
        );
        Self {
            content: String::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            saw_output: false,
            saw_done: false,
            usage: None,
            stop_reason: None,
            scope,
        }
    }

    pub fn apply_chunk(&mut self, v: &serde_json::Value) -> Vec<Delta> {
        let mut out = Vec::new();
        if let Some(usage) = v.get("usage") {
            self.usage = token_usage_from_fields(
                opt_u64(usage, "prompt_tokens"),
                opt_u64(usage, "completion_tokens"),
                opt_u64(usage, "total_tokens"),
                pointer_u64(usage, "/prompt_tokens_details/cached_tokens"),
                pointer_u64(usage, "/completion_tokens_details/reasoning_tokens"),
            );
        }
        if let Some(reason) = v
            .pointer("/choices/0/finish_reason")
            .and_then(|v| v.as_str())
        {
            self.stop_reason = match reason {
                "length" => Some(StopReason::MaxTokens),
                "tool_calls" | "function_call" => Some(StopReason::ToolCalls),
                "stop" => Some(StopReason::Stop),
                _ => self.stop_reason,
            };
        }
        let Some(delta) = v.pointer("/choices/0/delta") else {
            return out;
        };
        if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
            if !text.is_empty() {
                self.saw_output = true;
                self.content.push_str(text);
                out.push(Delta::Text(text.to_string()));
            }
        }
        if let Some(text) = delta.get("reasoning_content").and_then(|c| c.as_str()) {
            if !text.is_empty() {
                self.saw_output = true;
                self.reasoning.push_str(text);
                out.push(Delta::Thinking(text.to_string()));
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
            for call in calls {
                let index = call.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                while self.tools.len() <= index as usize {
                    self.tools.push(AccumTool {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                }
                let slot = &mut self.tools[index as usize];
                let id = call.get("id").and_then(|x| x.as_str()).map(str::to_string);
                let name = call
                    .pointer("/function/name")
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                let arguments_delta = call
                    .pointer("/function/arguments")
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                if let Some(id) = id.as_ref() {
                    slot.id = id.clone();
                }
                if let Some(name) = name.as_ref() {
                    slot.name = name.clone();
                }
                if let Some(chunk) = arguments_delta.as_ref() {
                    slot.arguments.push_str(chunk);
                }
                if id.is_some()
                    || name.is_some()
                    || arguments_delta.as_ref().is_some_and(|s| !s.is_empty())
                {
                    self.saw_output = true;
                    out.push(Delta::Tool {
                        index,
                        id,
                        name,
                        arguments_delta,
                    });
                }
            }
        }
        out
    }

    pub fn into_response(self) -> Result<ConversationResponse, ProviderStateError> {
        let mut items = Vec::new();
        if !self.reasoning.is_empty() {
            items.push(ConversationItem::Reasoning(ReasoningItem {
                scope: self.scope.clone(),
                text: Some(self.reasoning),
                encrypted: None,
                id: None,
                raw: None,
            }));
        }
        let tools: Vec<ToolCall> = self
            .tools
            .into_iter()
            .map(AccumTool::into_tool_call)
            .collect();
        if !self.content.is_empty() || !tools.is_empty() {
            items.push(ConversationItem::assistant(self.content, tools));
        }
        let response = ConversationResponse {
            items,
            usage: self.usage,
            stop_reason: self.stop_reason,
        };
        validate_provider_state_limits(&response.items)?;
        Ok(response)
    }
}

/// 按行消费 SSE。`data: [DONE]` 设 `saw_done`。没有 `event:` 行。
pub fn push_sse_line(
    acc: &mut ChatCompletionsAccumulator,
    line: &str,
) -> Result<Vec<Delta>, SamplingError> {
    let line = line.trim_end();
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(Vec::new());
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(Vec::new());
    }
    if data == "[DONE]" {
        acc.saw_done = true;
        return Ok(Vec::new());
    }
    let v: serde_json::Value =
        serde_json::from_str(data).map_err(|e| SamplingError::Transport {
            message: e.to_string(),
        })?;
    Ok(acc.apply_chunk(&v))
}
