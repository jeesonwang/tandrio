use std::collections::HashMap;
use std::time::Instant;

use protocol::{
    validate_provider_state_limits, ApiBackend, ConversationItem, ConversationResponse,
    ProviderRawItem, ProviderScope, ProviderStateError, ReasoningItem, StopReason, TokenUsage,
    ToolCall, MAX_PROVIDER_ITEM_BYTES, MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
};

const REDACTED_THINKING_TEXT: &str = "[Reasoning redacted]";

use super::{
    error_payload_body, flush_assistant, opt_u64, remember_fault, token_usage_from_observed,
    AccumTool, Delta, ReasoningClock, StreamFault,
};

pub enum BlockKind {
    Text,
    Tool(usize),
    Thinking,
}

pub struct MessagesAccumulator {
    pub content: String,
    pub text_blocks: HashMap<u32, String>,
    pub tools: Vec<AccumTool>,
    pub blocks: HashMap<u32, BlockKind>,
    pub tool_slots: HashMap<u32, usize>,
    pub thinking: HashMap<u32, String>,
    pub signatures: HashMap<u32, String>,
    pub redacted: HashMap<u32, String>,
    pub block_order: Vec<u32>,
    pub saw_output: bool,
    pub stopped: bool,
    pub(crate) preserve_pause_turn: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
    pub fault: Option<StreamFault>,
    pub scope: ProviderScope,
    uncached_input: Option<u64>,
    cache_read: Option<u64>,
    cache_creation: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    provider_state_bytes: usize,
    reasoning_clock: ReasoningClock,
    last_boundary: Option<Instant>,
}

impl MessagesAccumulator {
    pub fn new(scope: ProviderScope) -> Self {
        debug_assert_eq!(
            scope.backend,
            ApiBackend::Messages,
            "MessagesAccumulator requires Messages provider_scope"
        );
        Self {
            content: String::new(),
            text_blocks: HashMap::new(),
            tools: Vec::new(),
            blocks: HashMap::new(),
            tool_slots: HashMap::new(),
            thinking: HashMap::new(),
            signatures: HashMap::new(),
            redacted: HashMap::new(),
            block_order: Vec::new(),
            saw_output: false,
            stopped: false,
            preserve_pause_turn: false,
            usage: None,
            stop_reason: None,
            fault: None,
            scope,
            uncached_input: None,
            cache_read: None,
            cache_creation: None,
            output_tokens: None,
            total_tokens: None,
            provider_state_bytes: 0,
            reasoning_clock: ReasoningClock::default(),
            last_boundary: None,
        }
    }

    fn record_block(&mut self, index: u32) {
        if !self.blocks.contains_key(&index) {
            self.block_order.push(index);
        }
    }

    fn merge_usage_object(&mut self, usage: &serde_json::Value) {
        if let Some(value) = opt_u64(usage, "input_tokens") {
            self.uncached_input = Some(value);
        }
        if let Some(value) = opt_u64(usage, "cache_read_input_tokens") {
            self.cache_read = Some(value);
        }
        if let Some(value) = opt_u64(usage, "cache_creation_input_tokens") {
            self.cache_creation = Some(value);
        }
        if let Some(value) = opt_u64(usage, "output_tokens") {
            self.output_tokens = Some(value);
        }
        if let Some(value) = opt_u64(usage, "total_tokens") {
            self.total_tokens = Some(value);
        }
        let compact_input = match (self.uncached_input, self.cache_read, self.cache_creation) {
            (None, None, None) => None,
            (uncached, read, created) => Some(
                uncached
                    .unwrap_or(0)
                    .saturating_add(read.unwrap_or(0))
                    .saturating_add(created.unwrap_or(0)),
            ),
        };
        self.usage = token_usage_from_observed(
            compact_input,
            self.output_tokens,
            self.total_tokens,
            self.cache_read,
            self.cache_creation,
            None,
            self.uncached_input.is_some(),
            self.output_tokens.is_some(),
            false,
        );
    }

    fn append_signature(&mut self, index: u32, signature: &str) -> Result<(), ProviderStateError> {
        let item_bytes = self
            .signatures
            .get(&index)
            .map(String::len)
            .unwrap_or(0)
            .saturating_add(signature.len());
        if item_bytes > MAX_PROVIDER_ITEM_BYTES {
            return Err(ProviderStateError::ItemTooLarge {
                kind: "reasoning",
                id: None,
                bytes: item_bytes,
                limit: MAX_PROVIDER_ITEM_BYTES,
            });
        }
        let total = self.provider_state_bytes.saturating_add(signature.len());
        if total > MAX_PROVIDER_STATE_PER_RESPONSE_BYTES {
            return Err(ProviderStateError::ResponseTooLarge {
                bytes: total,
                limit: MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
            });
        }
        self.signatures
            .entry(index)
            .or_default()
            .push_str(signature);
        self.provider_state_bytes = total;
        Ok(())
    }

    fn record_redacted(&mut self, index: u32, data: &str) -> Result<(), ProviderStateError> {
        let raw_json = redacted_thinking_json(data);
        if raw_json.len() > MAX_PROVIDER_ITEM_BYTES {
            return Err(ProviderStateError::ItemTooLarge {
                kind: "reasoning",
                id: None,
                bytes: raw_json.len(),
                limit: MAX_PROVIDER_ITEM_BYTES,
            });
        }
        let total = self.provider_state_bytes.saturating_add(raw_json.len());
        if total > MAX_PROVIDER_STATE_PER_RESPONSE_BYTES {
            return Err(ProviderStateError::ResponseTooLarge {
                bytes: total,
                limit: MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
            });
        }
        self.redacted.insert(index, data.to_string());
        self.provider_state_bytes = total;
        Ok(())
    }

    fn note_fault(&mut self, body: String, fatal: bool) {
        remember_fault(&mut self.fault, body, fatal);
        self.stopped = true;
    }

    // Named responses can deliver the complete input on block start. Preserve
    // that object without prefixing the usual empty placeholder to JSON deltas.
    pub(crate) fn apply_named(
        &mut self,
        ev: &super::ParsedSseEvent,
    ) -> Result<Vec<Delta>, crate::SamplingError> {
        let data = crate::actor::parse_sse_data(&ev.raw_data)?;
        let event = if ev.event == "message" {
            data["type"].as_str().unwrap_or(&ev.event)
        } else {
            &ev.event
        };
        let deltas = self
            .apply(event, &data)
            .map_err(crate::SamplingError::from_provider_state)?;
        if let Some(slot) = data["index"]
            .as_u64()
            .and_then(|i| u32::try_from(i).ok())
            .and_then(|i| self.tool_slots.get(&i))
        {
            let args = &mut self.tools[*slot].arguments;
            if event == "content_block_start"
                && data["content_block"]["input"]
                    .as_object()
                    .is_some_and(|o| !o.is_empty())
            {
                *args = data["content_block"]["input"].to_string();
            } else if event == "content_block_stop" && args.is_empty() {
                args.push_str("{}");
            }
        }
        Ok(deltas)
    }

    pub fn apply(
        &mut self,
        event: &str,
        data: &serde_json::Value,
    ) -> Result<Vec<Delta>, ProviderStateError> {
        self.apply_at(event, data, Instant::now())
    }

    fn apply_at(
        &mut self,
        event: &str,
        data: &serde_json::Value,
        now: Instant,
    ) -> Result<Vec<Delta>, ProviderStateError> {
        let deltas = match event {
            "message_start" => {
                self.last_boundary = Some(now);
                if let Some(usage) = data.pointer("/message/usage") {
                    self.merge_usage_object(usage);
                }
                vec![]
            }
            "content_block_start" => {
                let index = data["index"].as_u64().unwrap_or(0) as u32;
                let block = &data["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        let id = block["id"].as_str().unwrap_or("").to_string();
                        let name = block["name"].as_str().unwrap_or("").to_string();
                        self.record_block(index);
                        let slot = if let Some(&existing) = self.tool_slots.get(&index) {
                            self.tools[existing] = AccumTool {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: String::new(),
                                provider_item_id: None,
                            };
                            existing
                        } else {
                            let slot = self.tools.len();
                            self.tools.push(AccumTool {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: String::new(),
                                provider_item_id: None,
                            });
                            self.tool_slots.insert(index, slot);
                            slot
                        };
                        self.blocks.insert(index, BlockKind::Tool(slot));
                        self.saw_output = true;
                        let mut deltas = Vec::new();
                        if let Some(duration_ms) = self.reasoning_clock.observe_text(now) {
                            deltas.push(Delta::ThinkingFinished {
                                duration_ms: Some(duration_ms),
                            });
                        }
                        deltas.push(Delta::Tool {
                            index,
                            id: Some(id),
                            name: Some(name),
                            arguments_delta: None,
                        });
                        deltas
                    }
                    Some("thinking") => {
                        self.record_block(index);
                        self.blocks.insert(index, BlockKind::Thinking);
                        self.thinking.insert(index, String::new());
                        self.reasoning_clock.start_pending(u64::from(index), now);
                        vec![Delta::ThinkingStarted]
                    }
                    Some("redacted_thinking") => {
                        let data = block["data"].as_str().unwrap_or("");
                        if data.is_empty() {
                            vec![]
                        } else {
                            self.record_block(index);
                            self.blocks.insert(index, BlockKind::Thinking);
                            self.record_redacted(index, data)?;
                            self.saw_output = true;
                            let start = self.last_boundary.unwrap_or(now);
                            self.reasoning_clock
                                .observe_thinking_at(u64::from(index), start);
                            let duration_ms =
                                self.reasoning_clock.finish_segment(u64::from(index), now);
                            vec![
                                Delta::Thinking(REDACTED_THINKING_TEXT.to_string()),
                                Delta::ThinkingFinished { duration_ms },
                            ]
                        }
                    }
                    _ => {
                        self.record_block(index);
                        self.blocks.insert(index, BlockKind::Text);
                        self.text_blocks.entry(index).or_default();
                        vec![]
                    }
                }
            }
            "content_block_delta" => {
                let index = data["index"].as_u64().unwrap_or(0) as u32;
                let delta = &data["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or("");
                        if text.is_empty() {
                            return Ok(vec![]);
                        }
                        self.saw_output = true;
                        self.content.push_str(text);
                        self.text_blocks.entry(index).or_default().push_str(text);
                        self.reasoning_clock.observe_text(now);
                        vec![Delta::Text(text.to_string())]
                    }
                    Some("input_json_delta") => {
                        let chunk = delta["partial_json"].as_str().unwrap_or("");
                        if let Some(&slot) = self.tool_slots.get(&index) {
                            self.tools[slot].arguments.push_str(chunk);
                        }
                        self.saw_output = true;
                        vec![Delta::Tool {
                            index,
                            id: None,
                            name: None,
                            arguments_delta: Some(chunk.to_string()),
                        }]
                    }
                    Some("thinking_delta") => {
                        let text = delta["thinking"]
                            .as_str()
                            .or_else(|| delta["text"].as_str())
                            .unwrap_or("");
                        if text.is_empty() {
                            return Ok(vec![]);
                        }
                        self.saw_output = true;
                        self.thinking.entry(index).or_default().push_str(text);
                        self.reasoning_clock.observe_thinking(u64::from(index), now);
                        vec![Delta::Thinking(text.to_string())]
                    }
                    Some("signature_delta") => {
                        let signature = delta["signature"].as_str().unwrap_or("");
                        if !signature.is_empty() {
                            self.append_signature(index, signature)?;
                        }
                        vec![]
                    }
                    _ => vec![],
                }
            }
            "message_delta" => {
                if let Some(usage) = data.get("usage") {
                    self.merge_usage_object(usage);
                }
                if let Some(reason) = data
                    .pointer("/delta/stop_reason")
                    .and_then(|value| value.as_str())
                {
                    match reason {
                        "max_tokens" => self.stop_reason = Some(StopReason::MaxTokens),
                        "model_context_window_exceeded" => {
                            self.stop_reason = Some(StopReason::ModelContextWindowExceeded);
                        }
                        "tool_use" => self.stop_reason = Some(StopReason::ToolCalls),
                        // Main requests keep their normal Messages stop behavior.
                        // A paused summary cannot replace the source transcript.
                        "pause_turn" if self.preserve_pause_turn => {
                            self.stop_reason = Some(StopReason::PauseTurn)
                        }
                        "end_turn" | "stop_sequence" | "pause_turn" => {
                            self.stop_reason = Some(StopReason::Stop)
                        }
                        "refusal" => {
                            self.stop_reason = Some(StopReason::ProviderRefusal);
                            let explanation = data
                                .pointer("/delta/stop_details/explanation")
                                .and_then(|value| value.as_str())
                                .unwrap_or("");
                            let body = if explanation.is_empty() {
                                "Provider stop_reason: refusal".to_string()
                            } else {
                                format!("Provider stop_reason: refusal: {explanation}")
                            };
                            self.note_fault(body, true);
                        }
                        "sensitive" => {
                            self.stop_reason = Some(StopReason::ProviderRefusal);
                            self.note_fault("Provider stop_reason: sensitive".into(), true)
                        }
                        other => {
                            self.note_fault(format!("Provider stop_reason: {other}"), true);
                        }
                    }
                }
                vec![]
            }
            "content_block_stop" => {
                self.last_boundary = Some(now);
                let index = data["index"].as_u64().unwrap_or(0) as u32;
                if let Some(BlockKind::Tool(slot)) = self.blocks.get(&index) {
                    let tool = &self.tools[*slot];
                    if !tool.id.is_empty() && !tool.name.is_empty() {
                        return Ok(vec![Delta::ToolDone {
                            index,
                            call: tool.to_tool_call(),
                        }]);
                    }
                } else if matches!(self.blocks.get(&index), Some(BlockKind::Thinking)) {
                    if let Some(duration_ms) = self
                        .reasoning_clock
                        .finish_or_cancel_segment(u64::from(index), now)
                    {
                        return Ok(vec![Delta::ThinkingFinished { duration_ms }]);
                    }
                }
                vec![]
            }
            "message_stop" => {
                self.stopped = true;
                vec![]
            }
            "error" => {
                self.note_fault(error_payload_body(data), false);
                vec![]
            }
            _ => vec![],
        };
        Ok(deltas)
    }

    pub fn into_response(mut self) -> Result<ConversationResponse, ProviderStateError> {
        self.reasoning_clock.finish(Instant::now());
        let mut items: Vec<ConversationItem> = Vec::new();
        let mut pending_text = String::new();
        let mut pending_tools: Vec<ToolCall> = Vec::new();
        for index in &self.block_order {
            match self.blocks.get(index) {
                Some(BlockKind::Thinking) => {
                    flush_assistant(&mut items, &mut pending_text, &mut pending_tools);
                    if let Some(data) = self.redacted.get(index).filter(|data| !data.is_empty()) {
                        items.push(ConversationItem::Reasoning(ReasoningItem {
                            scope: self.scope.clone(),
                            text: Some(REDACTED_THINKING_TEXT.to_string()),
                            encrypted: None,
                            id: None,
                            raw: Some(ProviderRawItem::new(redacted_thinking_json(data))?),
                            duration_ms: self.reasoning_clock.duration_ms(u64::from(*index)),
                        }));
                    } else {
                        let text = self.thinking.get(index).cloned().filter(|t| !t.is_empty());
                        let encrypted = self
                            .signatures
                            .get(index)
                            .cloned()
                            .filter(|s| !s.is_empty());
                        if text.is_some() || encrypted.is_some() {
                            items.push(ConversationItem::Reasoning(ReasoningItem {
                                scope: self.scope.clone(),
                                text,
                                encrypted,
                                id: None,
                                raw: None,
                                duration_ms: self.reasoning_clock.duration_ms(u64::from(*index)),
                            }));
                        }
                    }
                }
                Some(BlockKind::Text) => {
                    if let Some(text) = self.text_blocks.get(index) {
                        pending_text.push_str(text);
                    }
                }
                Some(BlockKind::Tool(slot)) => {
                    if let Some(tool) = self.tools.get(*slot) {
                        pending_tools.push(tool.to_tool_call());
                    }
                }
                _ => {}
            }
        }
        flush_assistant(&mut items, &mut pending_text, &mut pending_tools);
        if self.block_order.is_empty() && (!self.content.is_empty() || !self.tools.is_empty()) {
            let tools: Vec<ToolCall> = self
                .tools
                .into_iter()
                .map(AccumTool::into_tool_call)
                .collect();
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
        let map_bytes =
            |map: &HashMap<u32, String>| -> usize { map.values().map(String::len).sum::<usize>() };
        let tools_bytes: usize = self
            .tools
            .len()
            .saturating_mul(std::mem::size_of::<AccumTool>())
            .saturating_add(
                self.tools
                    .iter()
                    .map(|t| {
                        t.id.len()
                            .saturating_add(t.name.len())
                            .saturating_add(t.arguments.len())
                    })
                    .sum::<usize>(),
            );
        let block_meta_bytes = self
            .blocks
            .len()
            .saturating_mul(std::mem::size_of::<(u32, BlockKind)>())
            .saturating_add(
                self.block_order
                    .len()
                    .saturating_mul(std::mem::size_of::<u32>()),
            );
        self.content
            .len()
            .saturating_add(self.provider_state_bytes)
            .saturating_add(map_bytes(&self.text_blocks))
            .saturating_add(map_bytes(&self.thinking))
            .saturating_add(map_bytes(&self.signatures))
            .saturating_add(map_bytes(&self.redacted))
            .saturating_add(block_meta_bytes)
            .saturating_add(tools_bytes)
    }
}

fn redacted_thinking_json(data: &str) -> String {
    serde_json::json!({
        "type": "redacted_thinking",
        "data": data,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use serde_json::json;

    #[test]
    fn reasoning_duration_ignores_empty_and_missing_text_deltas() {
        let start = Instant::now();
        let mut acc =
            MessagesAccumulator::new(ProviderScope::new(ApiBackend::Messages, "test", "model"));
        acc.apply_at(
            "content_block_start",
            &json!({"index":0,"content_block":{"type":"thinking"}}),
            start,
        )
        .unwrap();
        acc.apply_at(
            "content_block_delta",
            &json!({"index":0,"delta":{"type":"thinking_delta","thinking":"thought"}}),
            start,
        )
        .unwrap();
        acc.apply_at(
            "content_block_start",
            &json!({"index":1,"content_block":{"type":"text","text":""}}),
            start,
        )
        .unwrap();
        let empty = acc
            .apply_at(
                "content_block_delta",
                &json!({"index":1,"delta":{"type":"text_delta","text":""}}),
                start + Duration::from_millis(100),
            )
            .unwrap();
        let missing = acc
            .apply_at(
                "content_block_delta",
                &json!({"index":1,"delta":{"type":"text_delta"}}),
                start + Duration::from_millis(200),
            )
            .unwrap();
        acc.apply_at(
            "content_block_delta",
            &json!({"index":1,"delta":{"type":"text_delta","text":"answer"}}),
            start + Duration::from_millis(3200),
        )
        .unwrap();
        let response = acc.into_response().unwrap();
        let ConversationItem::Reasoning(reasoning) = &response.items[0] else {
            panic!("{:?}", response.items);
        };
        assert_eq!(reasoning.duration_ms, Some(3200));
        assert_eq!(response.text(), "answer");
        assert!(empty.is_empty());
        assert!(missing.is_empty());
    }

    #[test]
    fn thinking_duration_starts_at_block_start_and_freezes_at_block_stop_before_tool_use() {
        let start = Instant::now();
        let mut acc =
            MessagesAccumulator::new(ProviderScope::new(ApiBackend::Messages, "test", "model"));
        let start_deltas = acc
            .apply_at(
                "content_block_start",
                &json!({"index":0,"content_block":{"type":"thinking"}}),
                start,
            )
            .unwrap();
        assert_eq!(start_deltas, vec![Delta::ThinkingStarted]);
        assert!(!acc.saw_output);

        acc.apply_at(
            "content_block_delta",
            &json!({"index":0,"delta":{"type":"thinking_delta","thinking":"thought"}}),
            start + Duration::from_millis(5000),
        )
        .unwrap();
        let stop_deltas = acc
            .apply_at(
                "content_block_stop",
                &json!({"index":0}),
                start + Duration::from_millis(5300),
            )
            .unwrap();
        assert_eq!(
            stop_deltas,
            vec![Delta::ThinkingFinished {
                duration_ms: Some(5300)
            }]
        );

        acc.apply_at(
            "content_block_start",
            &json!({"index":1,"content_block":{"type":"tool_use","id":"c1","name":"wait_agent"}}),
            start + Duration::from_millis(5400),
        )
        .unwrap();
        acc.apply_at(
            "content_block_delta",
            &json!({"index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            start + Duration::from_millis(15000),
        )
        .unwrap();
        let response = acc.into_response().unwrap();
        let ConversationItem::Reasoning(reasoning) = &response.items[0] else {
            panic!("{:?}", response.items);
        };
        assert_eq!(reasoning.duration_ms, Some(5300));
    }

    #[test]
    fn redacted_thinking_duration_uses_previous_boundary_and_does_not_emit_duplicate_finish() {
        let start = Instant::now();
        let mut acc =
            MessagesAccumulator::new(ProviderScope::new(ApiBackend::Messages, "test", "model"));
        acc.apply_at("message_start", &json!({"type":"message_start"}), start)
            .unwrap();
        let redacted_deltas = acc
            .apply_at(
                "content_block_start",
                &json!({"index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}),
                start + Duration::from_millis(6000),
            )
            .unwrap();
        assert_eq!(
            redacted_deltas,
            vec![
                Delta::Thinking(REDACTED_THINKING_TEXT.to_string()),
                Delta::ThinkingFinished {
                    duration_ms: Some(6000)
                },
            ]
        );
        let stop_deltas = acc
            .apply_at(
                "content_block_stop",
                &json!({"index":0}),
                start + Duration::from_millis(6001),
            )
            .unwrap();
        assert!(stop_deltas.is_empty());
        acc.apply_at(
            "content_block_start",
            &json!({"index":1,"content_block":{"type":"text","text":""}}),
            start + Duration::from_millis(6005),
        )
        .unwrap();
        acc.apply_at(
            "content_block_delta",
            &json!({"index":1,"delta":{"type":"text_delta","text":"answer"}}),
            start + Duration::from_millis(6010),
        )
        .unwrap();
        let response = acc.into_response().unwrap();
        let ConversationItem::Reasoning(reasoning) = &response.items[0] else {
            panic!("{:?}", response.items);
        };
        assert_eq!(reasoning.duration_ms, Some(6000));
    }
}
