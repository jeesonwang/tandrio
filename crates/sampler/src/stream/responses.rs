use std::collections::{BTreeMap, HashMap};

use protocol::{
    pack_responses_tool_id, validate_provider_state_limits, ApiBackend, BackendToolCallItem,
    ConversationItem, ConversationResponse, ProviderRawItem, ProviderScope, ProviderStateError,
    ReasoningItem, StopReason, TokenUsage, ToolCall, MAX_PROVIDER_ITEM_BYTES,
    MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    error_payload_body, flush_assistant, pointer_u64, remember_fault, token_usage_from_fields,
    AccumTool, Delta, StreamFault,
};

fn parse_usage(response: &serde_json::Value) -> Option<TokenUsage> {
    token_usage_from_fields(
        pointer_u64(response, "/usage/input_tokens"),
        pointer_u64(response, "/usage/output_tokens"),
        pointer_u64(response, "/usage/total_tokens"),
        pointer_u64(response, "/usage/input_tokens_details/cached_tokens"),
        pointer_u64(response, "/usage/output_tokens_details/reasoning_tokens"),
    )
}

#[derive(Clone)]
struct CapturedOutputItem {
    raw: ProviderRawItem,
    value: serde_json::Value,
}

#[derive(Deserialize, Default)]
struct CompletedMirror {
    #[serde(default)]
    response: Option<CompletedResponseMirror>,
}

#[derive(Deserialize, Default)]
struct CompletedResponseMirror {
    #[serde(default)]
    output: Option<Vec<Box<RawValue>>>,
}

#[derive(Deserialize)]
struct DoneMirror {
    #[serde(default)]
    output_index: u64,
    #[serde(default)]
    item: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct OutputMeta {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
}

fn opaque_output_meta(
    raw: &RawValue,
) -> Result<Option<(&'static str, Option<String>)>, ProviderStateError> {
    let meta: OutputMeta =
        serde_json::from_str(raw.get()).map_err(|_| ProviderStateError::InvalidRawItem {
            kind: "unknown",
            id: None,
        })?;
    Ok(match meta.kind.as_deref() {
        Some("reasoning") => Some(("reasoning", meta.id)),
        Some("message" | "function_call") | None => None,
        Some(_) => Some(("backend_tool_call", meta.id)),
    })
}

fn capture_output_item(raw: &RawValue) -> Result<CapturedOutputItem, ProviderStateError> {
    if let Some((kind, id)) = opaque_output_meta(raw)? {
        let bytes = raw.get().len();
        if bytes > MAX_PROVIDER_ITEM_BYTES {
            return Err(ProviderStateError::ItemTooLarge {
                kind,
                id,
                bytes,
                limit: MAX_PROVIDER_ITEM_BYTES,
            });
        }
    }
    let json = raw.get().to_string();
    let raw = ProviderRawItem::new(json)?;
    let value = raw.parse_wire_copy()?;
    Ok(CapturedOutputItem { raw, value })
}

fn captured_provider_state_bytes(item: &CapturedOutputItem) -> usize {
    match item.value["type"].as_str() {
        Some("reasoning") => item.raw.byte_len(),
        Some("message" | "function_call") | None => 0,
        Some(_) => item.raw.byte_len(),
    }
}

fn checked_provider_state_total(total: usize, added: usize) -> Result<usize, ProviderStateError> {
    let total = total.saturating_add(added);
    if total > MAX_PROVIDER_STATE_PER_RESPONSE_BYTES {
        return Err(ProviderStateError::ResponseTooLarge {
            bytes: total,
            limit: MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
        });
    }
    Ok(total)
}

fn capture_output_items(
    output: &[Box<RawValue>],
) -> Result<(Vec<CapturedOutputItem>, usize), ProviderStateError> {
    let mut captured = Vec::with_capacity(output.len());
    let mut total = 0usize;
    for raw in output {
        let item = capture_output_item(raw.as_ref())?;
        total = checked_provider_state_total(total, captured_provider_state_bytes(&item))?;
        captured.push(item);
    }
    Ok((captured, total))
}

fn parse_completed_output(raw_data: &str) -> Option<Vec<Box<RawValue>>> {
    serde_json::from_str::<CompletedMirror>(raw_data)
        .ok()?
        .response?
        .output
}

fn parse_done_item(raw_data: &str) -> Option<(u32, Box<RawValue>)> {
    let mirror: DoneMirror = serde_json::from_str(raw_data).ok()?;
    Some((mirror.output_index as u32, mirror.item?))
}

fn items_from_output(
    scope: &ProviderScope,
    output: &[CapturedOutputItem],
) -> Vec<ConversationItem> {
    let mut items = Vec::new();
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for captured in output {
        let item = &captured.value;
        match item["type"].as_str() {
            Some("reasoning") => {
                flush_assistant(&mut items, &mut text, &mut tool_calls);
                let encrypted = item["encrypted_content"].as_str().map(str::to_string);
                let summary_text = item["summary"]
                    .as_array()
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .filter(|t| !t.is_empty());
                items.push(ConversationItem::Reasoning(ReasoningItem {
                    scope: scope.clone(),
                    text: summary_text,
                    encrypted,
                    id: item["id"].as_str().map(str::to_string),
                    raw: Some(captured.raw.clone()),
                }));
            }
            Some("message") => {
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        if part["type"].as_str() == Some("output_text") {
                            text.push_str(part["text"].as_str().unwrap_or(""));
                        }
                    }
                }
            }
            Some("function_call") => {
                let call_id = item["call_id"].as_str().unwrap_or("");
                let item_id = item["id"].as_str().filter(|id| !id.is_empty());
                tool_calls.push(ToolCall {
                    id: pack_responses_tool_id(call_id, item_id),
                    name: item["name"].as_str().unwrap_or("").to_string(),
                    arguments: item["arguments"].as_str().unwrap_or("").to_string(),
                });
            }
            Some(_) => {
                flush_assistant(&mut items, &mut text, &mut tool_calls);
                items.push(ConversationItem::BackendToolCall(BackendToolCallItem {
                    scope: scope.clone(),
                    id: item["id"].as_str().unwrap_or("").to_string(),
                    name: item["type"].as_str().unwrap_or("").to_string(),
                    raw: captured.raw.clone(),
                    summary: None,
                }));
            }
            None => {}
        }
    }
    flush_assistant(&mut items, &mut text, &mut tool_calls);
    items
}

pub struct ResponsesAccumulator {
    pub content: String,
    pub reasoning: String,
    pub tools: Vec<AccumTool>,
    pub index_map: HashMap<u32, usize>,
    pub saw_output: bool,
    pub completed: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
    pub fault: Option<StreamFault>,
    pub scope: ProviderScope,
    output_items: Option<Vec<ConversationItem>>,
    done_items: BTreeMap<u32, CapturedOutputItem>,
    provider_state_bytes: usize,
}

impl ResponsesAccumulator {
    pub fn new(scope: ProviderScope) -> Self {
        debug_assert_eq!(
            scope.backend,
            ApiBackend::Responses,
            "ResponsesAccumulator requires Responses provider_scope"
        );
        Self {
            content: String::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            index_map: HashMap::new(),
            saw_output: false,
            completed: false,
            usage: None,
            stop_reason: None,
            fault: None,
            scope,
            output_items: None,
            done_items: BTreeMap::new(),
            provider_state_bytes: 0,
        }
    }

    fn ingest_terminal_output(&mut self, raw_data: &str) -> Result<(), ProviderStateError> {
        if let Some(output) = parse_completed_output(raw_data) {
            let (captured, total) = capture_output_items(&output)?;
            self.output_items = Some(items_from_output(&self.scope, &captured));
            self.done_items.clear();
            self.provider_state_bytes = total;
        } else if !self.done_items.is_empty() {
            let captured: Vec<CapturedOutputItem> =
                std::mem::take(&mut self.done_items).into_values().collect();
            self.output_items = Some(items_from_output(&self.scope, &captured));
        }
        Ok(())
    }

    fn note_fault(&mut self, body: String, fatal: bool) {
        remember_fault(&mut self.fault, body, fatal);
        self.completed = true;
    }

    pub fn apply(
        &mut self,
        event: &str,
        data: &serde_json::Value,
        raw_data: &str,
    ) -> Result<Vec<Delta>, ProviderStateError> {
        match event {
            "response.output_text.delta" => {
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return Ok(vec![]);
                }
                self.saw_output = true;
                self.content.push_str(text);
                Ok(vec![Delta::Text(text.to_string())])
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return Ok(vec![]);
                }
                self.saw_output = true;
                self.reasoning.push_str(text);
                Ok(vec![Delta::Thinking(text.to_string())])
            }
            "response.output_item.added" => {
                let item = &data["item"];
                if item["type"].as_str() != Some("function_call") {
                    return Ok(vec![]);
                }
                let output_index = data
                    .get("output_index")
                    .and_then(|i| i.as_u64())
                    .unwrap_or(0) as u32;
                let slot = self.tools.len();
                self.index_map.insert(output_index, slot);
                let call_id = item
                    .get("call_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let item_id = item
                    .get("id")
                    .and_then(|x| x.as_str())
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                let name = item
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let stored_id = pack_responses_tool_id(&call_id, item_id.as_deref());
                self.tools.push(AccumTool {
                    id: call_id,
                    name: name.clone(),
                    arguments: String::new(),
                    provider_item_id: item_id,
                });
                self.saw_output = true;
                Ok(vec![Delta::Tool {
                    index: output_index,
                    id: Some(stored_id),
                    name: Some(name),
                    arguments_delta: None,
                }])
            }
            "response.function_call_arguments.delta" => {
                let output_index = data
                    .get("output_index")
                    .and_then(|i| i.as_u64())
                    .unwrap_or(0) as u32;
                let chunk = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if let Some(&slot) = self.index_map.get(&output_index) {
                    self.tools[slot].arguments.push_str(chunk);
                }
                self.saw_output = true;
                Ok(vec![Delta::Tool {
                    index: output_index,
                    id: None,
                    name: None,
                    arguments_delta: Some(chunk.to_string()),
                }])
            }
            "response.output_item.done" => {
                if let Some((index, raw)) = parse_done_item(raw_data) {
                    let captured = capture_output_item(raw.as_ref())?;
                    let previous = self
                        .done_items
                        .get(&index)
                        .map(captured_provider_state_bytes)
                        .unwrap_or(0);
                    let without_previous = self.provider_state_bytes.saturating_sub(previous);
                    let total = checked_provider_state_total(
                        without_previous,
                        captured_provider_state_bytes(&captured),
                    )?;
                    self.done_items.insert(index, captured);
                    self.provider_state_bytes = total;
                    self.saw_output = true;
                }
                Ok(vec![])
            }
            "response.completed" => {
                self.usage = parse_usage(&data["response"]);
                self.stop_reason = Some(StopReason::Stop);
                self.completed = true;
                self.ingest_terminal_output(raw_data)?;
                Ok(vec![])
            }
            "response.incomplete" => {
                self.usage = parse_usage(&data["response"]);
                let reason = data
                    .pointer("/response/incomplete_details/reason")
                    .and_then(|reason| reason.as_str())
                    .filter(|reason| !reason.is_empty());
                if reason == Some("max_output_tokens") {
                    self.stop_reason = Some(StopReason::MaxTokens);
                    self.completed = true;
                    self.ingest_terminal_output(raw_data)?;
                } else {
                    let body = match reason {
                        Some(reason) => format!("Response incomplete: {reason}"),
                        None => "Response incomplete without a provider reason".to_string(),
                    };
                    self.note_fault(body, true);
                }
                Ok(vec![])
            }
            "error" | "response.failed" => {
                self.note_fault(error_payload_body(data), false);
                Ok(vec![])
            }
            _ => Ok(vec![]),
        }
    }

    pub fn into_response(self) -> Result<ConversationResponse, ProviderStateError> {
        let streamed_reasoning = self.reasoning;
        let mut items = match self.output_items {
            Some(items) => items,
            None => {
                let tools: Vec<ToolCall> = self
                    .tools
                    .into_iter()
                    .map(AccumTool::into_tool_call)
                    .collect();
                if self.content.is_empty() && tools.is_empty() {
                    Vec::new()
                } else {
                    vec![ConversationItem::assistant(self.content, tools)]
                }
            }
        };
        // A terminal reasoning item, including xisoft's completed output, stays
        // the replay source. Deltas fill in a packet that has none.
        if !streamed_reasoning.is_empty() && !items.iter().any(reasoning_item_covers_replay) {
            let item = ConversationItem::Reasoning(ReasoningItem {
                scope: self.scope.clone(),
                text: Some(streamed_reasoning),
                encrypted: None,
                id: None,
                raw: None,
            });
            if let Some(index) = items
                .iter()
                .position(|item| matches!(item, ConversationItem::Assistant(_)))
            {
                items.insert(index, item);
            } else {
                items.insert(0, item);
            }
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

fn reasoning_item_covers_replay(item: &ConversationItem) -> bool {
    let ConversationItem::Reasoning(reasoning) = item else {
        return false;
    };
    reasoning.text.as_ref().is_some_and(|text| !text.is_empty())
        || reasoning
            .encrypted
            .as_ref()
            .is_some_and(|text| !text.is_empty())
        || reasoning.raw.is_some()
}
