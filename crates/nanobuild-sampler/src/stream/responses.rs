use std::collections::{BTreeMap, HashMap};

use nanobuild_types::{
    validate_provider_state_limits, ApiBackend, BackendToolCallItem, ConversationItem,
    ConversationResponse, ProviderRawItem, ProviderScope, ProviderStateError, ReasoningItem,
    StopReason, TokenUsage, ToolCall,
};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{flush_assistant, pointer_u64, token_usage_from_fields, AccumTool, Delta};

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

fn capture_output_item(raw: &RawValue) -> Result<CapturedOutputItem, ProviderStateError> {
    let json = raw.get().to_string();
    let raw = ProviderRawItem::new(json)?;
    let value = raw.parse_wire_copy()?;
    Ok(CapturedOutputItem { raw, value })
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
                tool_calls.push(ToolCall {
                    id: item["call_id"].as_str().unwrap_or("").to_string(),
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
    pub tools: Vec<AccumTool>,
    pub index_map: HashMap<u32, usize>,
    pub saw_output: bool,
    pub completed: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
    pub scope: ProviderScope,
    output_items: Option<Vec<ConversationItem>>,
    done_items: BTreeMap<u32, CapturedOutputItem>,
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
            tools: Vec::new(),
            index_map: HashMap::new(),
            saw_output: false,
            completed: false,
            usage: None,
            stop_reason: None,
            scope,
            output_items: None,
            done_items: BTreeMap::new(),
        }
    }

    fn ingest_terminal_output(&mut self, raw_data: &str) -> Result<(), ProviderStateError> {
        if let Some(output) = parse_completed_output(raw_data) {
            let captured = output
                .iter()
                .map(|item| capture_output_item(item.as_ref()))
                .collect::<Result<Vec<_>, _>>()?;
            self.output_items = Some(items_from_output(&self.scope, &captured));
        } else if !self.done_items.is_empty() {
            let captured: Vec<CapturedOutputItem> = self.done_items.values().cloned().collect();
            self.output_items = Some(items_from_output(&self.scope, &captured));
        }
        Ok(())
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
                let id = item
                    .get("call_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                self.tools.push(AccumTool {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                });
                self.saw_output = true;
                Ok(vec![Delta::Tool {
                    index: output_index,
                    id: Some(id),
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
                    self.done_items
                        .insert(index, capture_output_item(raw.as_ref())?);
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
                self.stop_reason = Some(StopReason::MaxTokens);
                self.completed = true;
                self.ingest_terminal_output(raw_data)?;
                Ok(vec![])
            }
            _ => Ok(vec![]),
        }
    }

    pub fn into_response(self) -> Result<ConversationResponse, ProviderStateError> {
        let items = match self.output_items {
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
        let response = ConversationResponse {
            items,
            usage: self.usage,
            stop_reason: self.stop_reason,
        };
        validate_provider_state_limits(&response.items)?;
        Ok(response)
    }
}
