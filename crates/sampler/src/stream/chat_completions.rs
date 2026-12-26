use crate::events::SamplingError;
use std::collections::BTreeMap;
use std::time::Instant;

use crate::stream::{
    error_payload_body, opt_u64, pointer_u64, remember_fault, token_usage_from_fields, AccumTool,
    Delta, ReasoningClock, StreamFault,
};
use protocol::{
    validate_provider_state_limits, ApiBackend, ConversationItem, ConversationResponse,
    ProviderScope, ProviderStateError, ReasoningItem, StopReason, TokenUsage, ToolCall,
};

pub struct ChatCompletionsAccumulator {
    pub content: String,
    pub reasoning: String,
    pub tools: BTreeMap<u32, AccumTool>,
    pub emitted_tool_done: usize,
    pub saw_output: bool,
    pub saw_done: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
    pub fault: Option<StreamFault>,
    pub scope: ProviderScope,
    reasoning_clock: ReasoningClock,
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
            tools: BTreeMap::new(),
            emitted_tool_done: 0,
            saw_output: false,
            saw_done: false,
            usage: None,
            stop_reason: None,
            fault: None,
            scope,
            reasoning_clock: ReasoningClock::default(),
        }
    }

    fn note_fault(&mut self, body: String, fatal: bool) {
        remember_fault(&mut self.fault, body, fatal);
        self.saw_done = true;
    }

    fn flush_remaining_tools(&mut self, out: &mut Vec<Delta>) {
        let Ok(emitted_u32) = u32::try_from(self.emitted_tool_done) else {
            return;
        };
        let keys: Vec<u32> = self
            .tools
            .range(emitted_u32..)
            .map(|(&idx, _)| idx)
            .collect();
        for idx in keys {
            let tool = &self.tools[&idx];
            if !tool.id.is_empty() && !tool.name.is_empty() {
                out.push(Delta::ToolDone {
                    index: idx,
                    call: tool.to_tool_call(),
                });
            }
            self.emitted_tool_done = (idx as usize).saturating_add(1);
        }
    }

    pub fn apply_chunk(&mut self, v: &serde_json::Value) -> Vec<Delta> {
        self.apply_chunk_at(v, Instant::now())
    }

    fn apply_chunk_at(&mut self, v: &serde_json::Value, now: Instant) -> Vec<Delta> {
        let mut out = Vec::new();
        if let Some(usage) = chat_usage_object(v) {
            self.usage = token_usage_from_fields(
                opt_u64(usage, "prompt_tokens"),
                opt_u64(usage, "completion_tokens"),
                opt_u64(usage, "total_tokens"),
                chat_cached_tokens(usage),
                pointer_u64(usage, "/prompt_tokens_details/cache_write_tokens"),
                pointer_u64(usage, "/completion_tokens_details/reasoning_tokens"),
            );
        }
        if let Some(delta) = v.pointer("/choices/0/delta") {
            // A boundary chunk can contain both thought and answer text.
            // Start the clock and emit thinking before text freezes it.
            if let Some(text) = first_reasoning_delta(delta) {
                self.saw_output = true;
                self.reasoning.push_str(text);
                self.reasoning_clock.observe_thinking(0, now);
                out.push(Delta::Thinking(text.to_string()));
            }
            if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
                if !text.is_empty() {
                    self.saw_output = true;
                    self.content.push_str(text);
                    self.reasoning_clock.observe_text(now);
                    out.push(Delta::Text(text.to_string()));
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                for call in calls {
                    let index = call.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                    let emitted_u32 = u32::try_from(self.emitted_tool_done).unwrap_or(u32::MAX);
                    if index > emitted_u32 {
                        let ready: Vec<u32> = self
                            .tools
                            .range(emitted_u32..index)
                            .map(|(&k, _)| k)
                            .collect();
                        for prev_idx in ready {
                            let tool = &self.tools[&prev_idx];
                            if !tool.id.is_empty()
                                && !tool.name.is_empty()
                                && serde_json::from_str::<serde_json::Value>(&tool.arguments)
                                    .is_ok()
                            {
                                out.push(Delta::ToolDone {
                                    index: prev_idx,
                                    call: tool.to_tool_call(),
                                });
                                self.emitted_tool_done = (prev_idx as usize).saturating_add(1);
                            } else {
                                break;
                            }
                        }
                    }
                    let slot = self.tools.entry(index).or_insert_with(|| AccumTool {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                        provider_item_id: None,
                    });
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
                        if let Some(duration_ms) = self.reasoning_clock.observe_text(now) {
                            out.push(Delta::ThinkingFinished {
                                duration_ms: Some(duration_ms),
                            });
                        }
                        out.push(Delta::Tool {
                            index,
                            id,
                            name,
                            arguments_delta,
                        });
                    }
                }
            }
        }
        if self.fault.is_none() {
            if let Some(error) = v.get("error") {
                if !error.is_null() {
                    self.note_fault(error_payload_body(v), false);
                }
            }
        }
        if self.fault.is_none() {
            if let Some(reason) = v
                .pointer("/choices/0/finish_reason")
                .and_then(|reason| reason.as_str())
            {
                match reason {
                    "length" => self.stop_reason = Some(StopReason::MaxTokens),
                    "tool_calls" | "function_call" => {
                        self.stop_reason = Some(StopReason::ToolCalls);
                        self.flush_remaining_tools(&mut out);
                    }
                    "stop" | "end" => {
                        self.stop_reason = Some(StopReason::Stop);
                        if let Ok(emitted_u32) = u32::try_from(self.emitted_tool_done) {
                            if self.tools.range(emitted_u32..).next().is_some() {
                                self.flush_remaining_tools(&mut out);
                            }
                        }
                    }
                    "content_filter" => {
                        self.stop_reason = Some(StopReason::ProviderRefusal);
                        self.note_fault("Provider finish_reason: content_filter".into(), true)
                    }
                    "refusal" => {
                        self.stop_reason = Some(StopReason::ProviderRefusal);
                        self.note_fault("Provider finish_reason: refusal".into(), true)
                    }
                    "network_error" => {
                        self.note_fault("Provider finish_reason: network_error".into(), false)
                    }
                    other => {
                        self.note_fault(format!("Provider finish_reason: {other}"), true);
                    }
                }
            }
        }
        out
    }

    pub fn into_response(mut self) -> Result<ConversationResponse, ProviderStateError> {
        self.reasoning_clock.finish(Instant::now());
        let duration_ms = self.reasoning_clock.duration_ms(0);
        let mut items = Vec::new();
        if !self.reasoning.is_empty() {
            items.push(ConversationItem::Reasoning(ReasoningItem {
                scope: self.scope.clone(),
                text: Some(self.reasoning),
                encrypted: None,
                id: None,
                raw: None,
                duration_ms,
            }));
        }
        let tools: Vec<ToolCall> = self
            .tools
            .into_values()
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

    pub(crate) fn retained_bytes(&self) -> usize {
        let tool_struct_bytes = self
            .tools
            .len()
            .saturating_mul(std::mem::size_of::<AccumTool>().saturating_add(16));
        self.content
            .len()
            .saturating_add(self.reasoning.len())
            .saturating_add(tool_struct_bytes)
            .saturating_add(
                self.tools
                    .values()
                    .map(|t| {
                        t.id.len()
                            .saturating_add(t.name.len())
                            .saturating_add(t.arguments.len())
                    })
                    .sum::<usize>(),
            )
    }
}

fn chat_usage_object(chunk: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
        return Some(usage);
    }
    chunk
        .pointer("/choices/0/usage")
        .filter(|usage| usage.is_object())
}

/// Cached tokens stay out of `input_tokens`. OpenAI nests them, DeepSeek uses
/// `prompt_cache_hit_tokens`, and Kimi puts `cached_tokens` on the usage object.
fn chat_cached_tokens(usage: &serde_json::Value) -> Option<u64> {
    pointer_u64(usage, "/prompt_tokens_details/cached_tokens")
        .or_else(|| opt_u64(usage, "prompt_cache_hit_tokens"))
        .or_else(|| opt_u64(usage, "cached_tokens"))
}

fn first_reasoning_delta(delta: &serde_json::Value) -> Option<&str> {
    // Providers repeat thoughts under multiple keys; the first non-empty wins.
    for key in ["reasoning_content", "reasoning", "reasoning_text"] {
        if let Some(text) = delta.get(key).and_then(|value| value.as_str()) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Process one SSE line. `data: [DONE]` sets `saw_done`.
/// Ignore non-data lines, including `event:` lines.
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use serde_json::json;

    #[test]
    fn reasoning_duration_freezes_when_first_chunk_also_contains_text() {
        let start = Instant::now();
        let mut acc = ChatCompletionsAccumulator::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "model",
        ));
        let deltas = acc.apply_chunk_at(
            &json!({"choices":[{"delta":{"reasoning_content":"thought","content":"answer"}}]}),
            start,
        );
        acc.apply_chunk_at(
            &json!({"choices":[{"delta":{"content":" continued"}}]}),
            start + Duration::from_millis(3200),
        );
        let response = acc.into_response().unwrap();
        let ConversationItem::Reasoning(reasoning) = &response.items[0] else {
            panic!("{:?}", response.items);
        };
        assert_eq!(reasoning.duration_ms, Some(0));
        assert_eq!(response.text(), "answer continued");
        assert!(matches!(&deltas[..], [Delta::Thinking(_), Delta::Text(_)]));
    }

    #[test]
    fn u32_max_tool_index_flushed_twice_emits_tool_done_only_once() {
        let mut acc = ChatCompletionsAccumulator::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "model",
        ));
        let d1 = acc.apply_chunk(&json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": u32::MAX,
                        "id": "call_max",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }));
        let tool_done_count_1 = d1
            .iter()
            .filter(|d| matches!(d, Delta::ToolDone { .. }))
            .count();
        assert_eq!(tool_done_count_1, 1);

        let d2 = acc.apply_chunk(&json!({
            "choices": [{
                "delta": {},
                "finish_reason": "stop"
            }]
        }));
        let tool_done_count_2 = d2
            .iter()
            .filter(|d| matches!(d, Delta::ToolDone { .. }))
            .count();
        assert_eq!(tool_done_count_2, 0);
    }

    #[test]
    fn reasoning_duration_freezes_on_first_tool_call_chunk() {
        let start = Instant::now();
        let mut acc = ChatCompletionsAccumulator::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "model",
        ));
        acc.apply_chunk_at(
            &json!({"choices":[{"delta":{"reasoning_content":"thought"}}]}),
            start,
        );
        let deltas = acc.apply_chunk_at(
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"wait_agent","arguments":""}}]}}]}),
            start + Duration::from_millis(2400),
        );
        assert_eq!(
            deltas,
            vec![
                Delta::ThinkingFinished {
                    duration_ms: Some(2400)
                },
                Delta::Tool {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("wait_agent".into()),
                    arguments_delta: Some(String::new()),
                },
            ]
        );
        acc.apply_chunk_at(
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}),
            start + Duration::from_millis(9000),
        );
        let response = acc.into_response().unwrap();
        let ConversationItem::Reasoning(reasoning) = &response.items[0] else {
            panic!("{:?}", response.items);
        };
        assert_eq!(reasoning.duration_ms, Some(2400));
    }
}
