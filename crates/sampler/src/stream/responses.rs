use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::time::Instant;

use protocol::conversation::responses::reasoning_display_text;
use protocol::{
    pack_responses_tool_id, validate_provider_state_limits, ApiBackend, AssistantPhase,
    BackendToolCallItem, ConversationItem, ConversationResponse, ProviderRawItem, ProviderScope,
    ProviderStateError, ReasoningItem, StopReason, TokenUsage, ToolCall, MAX_PROVIDER_ITEM_BYTES,
    MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    error_payload_body, pointer_u64, remember_fault, token_usage_from_fields, AccumTool, Delta,
    ReasoningClock, StreamFault,
};

fn parse_usage(response: &serde_json::Value) -> Option<TokenUsage> {
    token_usage_from_fields(
        pointer_u64(response, "/usage/input_tokens"),
        pointer_u64(response, "/usage/output_tokens"),
        pointer_u64(response, "/usage/total_tokens"),
        pointer_u64(response, "/usage/input_tokens_details/cached_tokens"),
        pointer_u64(response, "/usage/input_tokens_details/cache_write_tokens"),
        pointer_u64(response, "/usage/output_tokens_details/reasoning_tokens"),
    )
}

#[derive(Clone)]
struct CapturedOutputItem {
    raw: ProviderRawItem,
    value: serde_json::Value,
}

#[derive(Default)]
struct ReasoningTimings {
    clock: ReasoningClock,
    identities: Vec<ReasoningIdentity>,
}

struct ReasoningIdentity {
    output_index: Option<u64>,
    item_id: Option<String>,
}

impl ReasoningTimings {
    // Added/done packets can link item IDs to indices without starting a clock.
    fn register(&mut self, output_index: Option<u64>, item_id: Option<&str>) -> u64 {
        let key = item_id
            .and_then(|id| {
                self.identities
                    .iter()
                    .position(|item| item.item_id.as_deref() == Some(id))
            })
            .or_else(|| {
                output_index.and_then(|index| {
                    self.identities
                        .iter()
                        .position(|item| item.output_index == Some(index))
                })
            })
            .or_else(|| {
                if output_index.is_none() && item_id.is_none() {
                    self.identities
                        .iter()
                        .position(|item| item.output_index.is_none() && item.item_id.is_none())
                } else {
                    None
                }
            });
        let key = match key {
            Some(key) => {
                let identity = &mut self.identities[key];
                identity.output_index = identity.output_index.or(output_index);
                if identity.item_id.is_none() {
                    identity.item_id = item_id.map(str::to_string);
                }
                key
            }
            None => {
                self.identities.push(ReasoningIdentity {
                    output_index,
                    item_id: item_id.map(str::to_string),
                });
                self.identities.len() - 1
            }
        };
        key as u64
    }

    fn observe(&mut self, data: &serde_json::Value, now: Instant) {
        let key = self.register(
            data["output_index"].as_u64(),
            data["item_id"].as_str().filter(|id| !id.is_empty()),
        );
        self.clock.observe_thinking(key, now);
    }

    fn duration_ms(
        &self,
        output_index: u64,
        item_id: Option<&str>,
        only_reasoning_item: bool,
    ) -> Option<u64> {
        let key = item_id
            .and_then(|id| {
                self.identities
                    .iter()
                    .position(|item| item.item_id.as_deref() == Some(id))
            })
            .or_else(|| {
                self.identities
                    .iter()
                    .position(|item| item.output_index == Some(output_index))
            });
        key.and_then(|key| self.clock.duration_ms(key as u64))
            .or_else(|| {
                // Legacy streams without either identity are safe to attach only
                // when the terminal output contains a single reasoning item.
                if only_reasoning_item {
                    self.identities
                        .iter()
                        .position(|item| item.output_index.is_none() && item.item_id.is_none())
                        .and_then(|key| self.clock.duration_ms(key as u64))
                } else {
                    None
                }
            })
    }

    fn single_duration_ms(&self) -> Option<u64> {
        let durations = self.clock.durations_ms();
        match durations.as_slice() {
            [duration] => Some(*duration),
            _ => None,
        }
    }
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

fn parse_assistant_phase(raw: Option<&str>) -> Option<AssistantPhase> {
    raw.and_then(AssistantPhase::parse)
}

#[derive(Default)]
struct ResponseOutput {
    items: Vec<ConversationItem>,
    text: String,
    tools: Vec<ToolCall>,
    phase: Option<AssistantPhase>,
    saw_final: bool,
    empty_partial_at: usize,
    completed_web_search: bool,
    refused: bool,
}

impl ResponseOutput {
    fn start_message(&mut self, phase: Option<AssistantPhase>, unfinished: bool) {
        // Even a failed final message rules out treating an unphased
        // preview as the answer. Remember its channel before downgrading it.
        self.saw_final |= phase == Some(AssistantPhase::FinalAnswer);
        let phase = if unfinished {
            Some(AssistantPhase::PartialAnswer)
        } else {
            phase
        };
        if self.tools.is_empty() && self.phase != phase {
            self.flush_assistant();
        }
        if self.phase.is_none() || (self.text.is_empty() && self.tools.is_empty()) {
            self.phase = phase;
        }
    }

    fn flush_assistant(&mut self) {
        let phase = self.phase.take();
        if phase == Some(AssistantPhase::PartialAnswer)
            && self.tools.is_empty()
            && self.text.trim().is_empty()
        {
            // An empty draft leaves no visible row to separate the preceding
            // preview from any later unphased answer.
            self.empty_partial_at = self.items.len();
        }
        if !self.text.is_empty() || !self.tools.is_empty() {
            self.items.push(ConversationItem::assistant_with_phase(
                std::mem::take(&mut self.text),
                std::mem::take(&mut self.tools),
                phase,
            ));
        }
    }
}

fn items_from_output(
    scope: &ProviderScope,
    output: &[(u64, CapturedOutputItem)],
    reasoning_timings: &ReasoningTimings,
    length_stop: bool,
) -> ResponseOutput {
    let mut result = ResponseOutput::default();
    let only_reasoning_item = output
        .iter()
        .filter(|(_, item)| item.value["type"].as_str() == Some("reasoning"))
        .count()
        == 1;
    for (output_index, captured) in output {
        let item = &captured.value;
        match item["type"].as_str() {
            Some("reasoning") => {
                result.flush_assistant();
                let encrypted = item["encrypted_content"].as_str().map(str::to_string);
                result
                    .items
                    .push(ConversationItem::Reasoning(ReasoningItem {
                        scope: scope.clone(),
                        text: reasoning_display_text(item),
                        encrypted,
                        id: item["id"].as_str().map(str::to_string),
                        raw: Some(captured.raw.clone()),
                        duration_ms: reasoning_timings.duration_ms(
                            *output_index,
                            item["id"].as_str(),
                            only_reasoning_item,
                        ),
                    }));
            }
            Some("message") => {
                // "in_progress" on output_item.added is normal. Here the
                // message came from terminal output or output_item.done.
                let unfinished = match item["status"].as_str() {
                    Some("failed" | "cancelled" | "in_progress") => true,
                    Some("incomplete") => !length_stop,
                    _ => false,
                };
                result.start_message(parse_assistant_phase(item["phase"].as_str()), unfinished);
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        let text = match part["type"].as_str() {
                            Some("output_text") => part["text"].as_str(),
                            Some("refusal") => {
                                result.refused = true;
                                part["refusal"].as_str()
                            }
                            _ => None,
                        };
                        result.text.push_str(text.unwrap_or_default());
                    }
                }
            }
            Some("function_call") => {
                let call_id = item["call_id"].as_str().unwrap_or("");
                let item_id = item["id"].as_str().filter(|id| !id.is_empty());
                result.tools.push(ToolCall {
                    id: pack_responses_tool_id(call_id, item_id),
                    name: item["name"].as_str().unwrap_or("").to_string(),
                    arguments: item["arguments"].as_str().unwrap_or("").to_string(),
                });
            }
            Some(kind) => {
                result.flush_assistant();
                result.completed_web_search |= kind == "web_search_call"
                    && matches!(item["status"].as_str(), None | Some("completed"));
                result
                    .items
                    .push(ConversationItem::BackendToolCall(BackendToolCallItem {
                        scope: scope.clone(),
                        id: item["id"].as_str().unwrap_or("").to_string(),
                        name: kind.to_string(),
                        raw: captured.raw.clone(),
                        summary: None,
                    }));
            }
            None => {}
        }
    }
    result
}

#[derive(Default)]
struct StreamedItem {
    message_id: Option<String>,
    phase: Option<AssistantPhase>,
    // Deltas from different items may interleave in the accumulated text.
    text_ranges: Vec<Range<usize>>,
    tool_slots: Vec<usize>,
}

impl StreamedItem {
    fn record_text(&mut self, range: Range<usize>) {
        match self.text_ranges.last_mut() {
            Some(last) if last.end == range.start => last.end = range.end,
            _ => self.text_ranges.push(range),
        }
    }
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
    end_turn: Option<bool>,
    completed_web_search: bool,
    refused: bool,
    streamed_items: BTreeMap<u64, StreamedItem>,
    current_message: Option<u64>,
    output_items: Option<Vec<(u64, CapturedOutputItem)>>,
    done_items: BTreeMap<u32, CapturedOutputItem>,
    provider_state_bytes: usize,
    reasoning_timings: ReasoningTimings,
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
            end_turn: None,
            completed_web_search: false,
            refused: false,
            streamed_items: BTreeMap::new(),
            current_message: None,
            output_items: None,
            done_items: BTreeMap::new(),
            provider_state_bytes: 0,
            reasoning_timings: ReasoningTimings::default(),
        }
    }

    fn ingest_terminal_output(&mut self, raw_data: &str) -> Result<(), ProviderStateError> {
        if let Some(output) = parse_completed_output(raw_data) {
            let (captured, total) = capture_output_items(&output)?;
            self.output_items = Some(
                captured
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| (index as u64, item))
                    .collect(),
            );
            self.provider_state_bytes = total;
        } else if !self.done_items.is_empty() {
            self.output_items = Some(
                std::mem::take(&mut self.done_items)
                    .into_iter()
                    .map(|(index, item)| (u64::from(index), item))
                    .collect(),
            );
        }
        if let Some(output) = &mut self.output_items {
            for (index, captured) in output {
                let item = &mut captured.value;
                if item["type"] != "message" {
                    continue;
                }
                // A terminal copy can omit the phase from an earlier event.
                // Trust explicit terminal fields first. Never inherit across
                // message IDs or from a tool occupying the same output slot.
                let id = item["id"].as_str();
                let done = u32::try_from(*index)
                    .ok()
                    .and_then(|i| self.done_items.get(&i))
                    .map(|x| &x.value)
                    .filter(|d| d["type"] == "message" && d["id"].as_str() == id);
                let streamed = self
                    .streamed_items
                    .get(index)
                    .filter(|s| s.message_id.as_deref() == id);
                if item["phase"].as_str().is_none_or(|s| s.trim().is_empty()) {
                    if let Some(phase) = done
                        .and_then(|d| d["phase"].as_str())
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            streamed
                                .and_then(|s| s.phase.as_ref())
                                .map(AssistantPhase::as_str)
                        })
                    {
                        item["phase"] = serde_json::Value::String(phase.to_owned());
                    }
                }
                // Only the done event carries a terminal status. An added
                // message normally starts out in progress.
                if item["status"].is_null() {
                    if let Some(status) = done.and_then(|d| d["status"].as_str()) {
                        item["status"] = serde_json::Value::String(status.to_owned());
                    }
                }
            }
        }
        self.done_items.clear();
        Ok(())
    }

    fn note_fault(&mut self, body: String, fatal: bool) {
        remember_fault(&mut self.fault, body, fatal);
        self.completed = true;
    }

    fn message_index(
        &self,
        data: &serde_json::Value,
        id: Option<&str>,
        current: Option<u64>,
    ) -> u64 {
        if let Some(index) = data["output_index"].as_u64() {
            return index;
        }
        if let Some(id) = id {
            if let Some((&index, _)) = self
                .streamed_items
                .iter()
                .find(|(_, item)| item.message_id.as_deref() == Some(id))
            {
                return index;
            }
        } else if let Some(index) = current {
            return index;
        }
        self.next_streamed_index()
    }

    fn next_streamed_index(&self) -> u64 {
        self.streamed_items
            .last_key_value()
            .map_or(0, |(index, _)| index.saturating_add(1))
    }

    pub fn apply(
        &mut self,
        event: &str,
        data: &serde_json::Value,
        raw_data: &str,
    ) -> Result<Vec<Delta>, ProviderStateError> {
        self.apply_at(event, data, raw_data, Instant::now())
    }

    fn apply_at(
        &mut self,
        event: &str,
        data: &serde_json::Value,
        raw_data: &str,
        now: Instant,
    ) -> Result<Vec<Delta>, ProviderStateError> {
        let event_type = if event == "message" {
            data.get("type").and_then(|v| v.as_str()).unwrap_or(event)
        } else {
            event
        };
        match event_type {
            "response.output_text.delta" | "response.refusal.delta" => {
                if event_type == "response.refusal.delta" {
                    self.refused = true;
                }
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return Ok(vec![]);
                }
                self.saw_output = true;
                let start = self.content.len();
                self.content.push_str(text);
                let id = data["item_id"].as_str();
                let index = self.message_index(data, id, Some(self.current_message.unwrap_or(0)));
                let item = self.streamed_items.entry(index).or_default();
                if item.message_id.is_none() {
                    item.message_id = id.map(str::to_string);
                }
                item.record_text(start..self.content.len());
                self.reasoning_timings.clock.observe_text(now);
                Ok(vec![Delta::Text(text.to_string())])
            }
            "response.refusal.done" => {
                self.refused = true;
                Ok(vec![])
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return Ok(vec![]);
                }
                self.saw_output = true;
                self.reasoning.push_str(text);
                self.reasoning_timings.observe(data, now);
                Ok(vec![Delta::Thinking(text.to_string())])
            }
            "response.output_item.added" => {
                let item = &data["item"];
                if item["type"].as_str() == Some("reasoning") {
                    let key = self.reasoning_timings.register(
                        data["output_index"].as_u64(),
                        item["id"].as_str().filter(|id| !id.is_empty()),
                    );
                    self.reasoning_timings.clock.start_pending(key, now);
                    return Ok(vec![Delta::ThinkingStarted]);
                }
                if item["type"].as_str() == Some("message") {
                    let id = item["id"].as_str();
                    let index = self.message_index(data, id, None);
                    let message = self.streamed_items.entry(index).or_default();
                    message.message_id = id.map(str::to_string);
                    message.phase = parse_assistant_phase(item["phase"].as_str());
                    self.current_message = Some(index);
                    return Ok(vec![]);
                }
                if item["type"].as_str() == Some("web_search_call") {
                    if item["status"].as_str() == Some("completed") {
                        self.completed_web_search = true;
                        self.saw_output = true;
                    }
                    return Ok(vec![]);
                }
                if item["type"].as_str() != Some("function_call") {
                    return Ok(vec![]);
                }
                let wire_index = data["output_index"].as_u64();
                let output_index = wire_index.unwrap_or(0) as u32;
                // Unindexed argument deltas target the latest call in slot zero.
                // Each added call still has its own position in the final output.
                let ordered_index = wire_index.unwrap_or_else(|| self.next_streamed_index());
                let slot = self.tools.len();
                self.index_map.insert(output_index, slot);
                self.streamed_items
                    .entry(ordered_index)
                    .or_default()
                    .tool_slots
                    .push(slot);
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
                let mut deltas = Vec::new();
                if let Some(duration_ms) = self.reasoning_timings.clock.observe_text(now) {
                    deltas.push(Delta::ThinkingFinished {
                        duration_ms: Some(duration_ms),
                    });
                }
                deltas.push(Delta::Tool {
                    index: output_index,
                    id: Some(stored_id),
                    name: Some(name),
                    arguments_delta: None,
                });
                Ok(deltas)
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
            "response.web_search_call.completed" => {
                self.completed_web_search = true;
                self.saw_output = true;
                Ok(vec![])
            }
            "response.output_item.done" => {
                let mut thinking_done = None;
                let mut tool_done = None;
                if let Some((index, raw)) = parse_done_item(raw_data) {
                    let mut captured = capture_output_item(raw.as_ref())?;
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
                    if captured.value["type"].as_str() == Some("reasoning") {
                        let key = self.reasoning_timings.register(
                            Some(u64::from(index)),
                            captured.value["id"].as_str().filter(|id| !id.is_empty()),
                        );
                        if let Some(duration_ms) = self
                            .reasoning_timings
                            .clock
                            .finish_or_cancel_segment(key, now)
                        {
                            thinking_done = Some(Delta::ThinkingFinished { duration_ms });
                        }
                    }
                    if captured.value["type"].as_str() == Some("web_search_call")
                        && matches!(captured.value["status"].as_str(), None | Some("completed"))
                    {
                        self.completed_web_search = true;
                    }
                    if captured.value["type"].as_str() == Some("function_call") {
                        let tool_slot = self.index_map.get(&index).and_then(|&s| self.tools.get(s));
                        let call_id = captured.value["call_id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| tool_slot.map(|t| t.id.as_str()))
                            .unwrap_or("")
                            .to_string();
                        let item_id = captured.value["id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| tool_slot.and_then(|t| t.provider_item_id.as_deref()))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let name = captured.value["name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| tool_slot.map(|t| t.name.as_str()))
                            .unwrap_or("")
                            .to_string();
                        let arguments = captured.value["arguments"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| tool_slot.map(|t| t.arguments.as_str()))
                            .unwrap_or("")
                            .to_string();
                        if !call_id.is_empty() {
                            captured.value["call_id"] = serde_json::Value::String(call_id.clone());
                        }
                        if let Some(ref item_id) = item_id {
                            captured.value["id"] = serde_json::Value::String(item_id.clone());
                        }
                        if !name.is_empty() {
                            captured.value["name"] = serde_json::Value::String(name.clone());
                        }
                        if !arguments.is_empty() {
                            captured.value["arguments"] =
                                serde_json::Value::String(arguments.clone());
                        }
                        let call = ToolCall {
                            id: pack_responses_tool_id(&call_id, item_id.as_deref()),
                            name,
                            arguments,
                        };
                        if !call.id.is_empty() && !call.name.is_empty() {
                            tool_done = Some(Delta::ToolDone { index, call });
                        }
                    }
                    self.done_items.insert(index, captured);
                    self.provider_state_bytes = total;
                    self.saw_output = true;
                }
                Ok(thinking_done.into_iter().chain(tool_done).collect())
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "error"
            | "response.failed" => {
                self.finish(event_type, data, raw_data)?;
                Ok(vec![])
            }
            _ => Ok(vec![]),
        }
    }

    fn finish(
        &mut self,
        event: &str,
        data: &serde_json::Value,
        raw_data: &str,
    ) -> Result<(), ProviderStateError> {
        let response = &data["response"];
        let status = response["status"].as_str();
        self.usage = parse_usage(response);
        if matches!(event, "error" | "response.failed")
            || matches!(status, Some("failed" | "error" | "cancelled"))
            || !response["error"].is_null()
            || !data["error"].is_null()
        {
            self.note_fault(error_payload_body(data), false);
            return Ok(());
        }
        self.completed = true;
        self.end_turn = response["end_turn"].as_bool();
        if event == "response.incomplete" || status == Some("incomplete") {
            let reason = response["incomplete_details"]["reason"]
                .as_str()
                .filter(|r| !r.is_empty());
            match reason {
                Some("max_output_tokens") => self.stop_reason = Some(StopReason::MaxTokens),
                // Older generic terminal packets report truncation without a reason.
                None if event != "response.incomplete" => {
                    self.stop_reason = Some(StopReason::MaxTokens)
                }
                reason => {
                    if matches!(reason, Some("content_filter" | "refusal")) {
                        self.stop_reason = Some(StopReason::ProviderRefusal);
                    }
                    let body = match reason {
                        Some(reason) => format!("Response incomplete: {reason}"),
                        None => "Response incomplete without a provider reason".to_string(),
                    };
                    self.note_fault(body, true);
                    return Ok(());
                }
            }
        } else {
            self.stop_reason = Some(StopReason::Stop);
        }
        self.ingest_terminal_output(raw_data)
    }

    pub fn into_response(mut self) -> Result<ConversationResponse, ProviderStateError> {
        self.reasoning_timings.clock.finish(Instant::now());
        let streamed_reasoning = self.reasoning;
        let mut output = match self.output_items {
            Some(output) => items_from_output(
                &self.scope,
                &output,
                &self.reasoning_timings,
                self.stop_reason == Some(StopReason::MaxTokens),
            ),
            None if self.current_message.is_none() => ResponseOutput {
                text: self.content,
                tools: self
                    .tools
                    .into_iter()
                    .map(AccumTool::into_tool_call)
                    .collect(),
                ..ResponseOutput::default()
            },
            None => {
                let mut result = ResponseOutput::default();
                for item in self.streamed_items.into_values() {
                    if item.message_id.is_some()
                        || item.phase.is_some()
                        || !item.text_ranges.is_empty()
                    {
                        result.start_message(item.phase, false);
                        for range in item.text_ranges {
                            result.text.push_str(&self.content[range]);
                        }
                    }
                    for slot in item.tool_slots {
                        result.tools.push(self.tools[slot].to_tool_call());
                    }
                }
                result
            }
        };
        output.flush_assistant();
        let mut items = output.items;
        // Empty messages are omitted from history. Preserve their boundaries
        // without adding synthetic display rows or touching tool batches.
        let draft_end = if !output.saw_final {
            output.empty_partial_at
        } else if items.iter().any(|item| {
            matches!(item, ConversationItem::Assistant(a) if a.phase == Some(AssistantPhase::FinalAnswer))
        }) {
            0
        } else {
            items.len()
        };
        for item in &mut items[..draft_end] {
            if let ConversationItem::Assistant(a) = item {
                if a.phase.is_none() && a.tool_calls.is_empty() {
                    a.phase = Some(AssistantPhase::PartialAnswer);
                }
            }
        }
        // A terminal reasoning item, including xisoft's completed output, stays
        // the replay source. Deltas fill in a packet that has none.
        if !streamed_reasoning.is_empty() && !items.iter().any(reasoning_item_covers_replay) {
            let item = ConversationItem::Reasoning(ReasoningItem {
                scope: self.scope.clone(),
                text: Some(streamed_reasoning),
                encrypted: None,
                id: None,
                raw: None,
                duration_ms: self.reasoning_timings.single_duration_ms(),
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
        // A flat, persisted history cannot distinguish a reasoning-only pause from the
        // start of the following tool sample. Record the pairing while its scope is known.
        let mut has_reasoning_id = false;
        for item in &mut items {
            match item {
                ConversationItem::Reasoning(reasoning) => {
                    has_reasoning_id = reasoning.id.as_deref().is_some_and(|id| !id.is_empty());
                }
                ConversationItem::Assistant(assistant) if !assistant.tool_calls.is_empty() => {
                    assistant.responses_tool_ids_paired = Some(has_reasoning_id);
                }
                _ => {}
            }
        }
        let mut response = ConversationResponse {
            items,
            usage: self.usage,
            stop_reason: self.stop_reason,
        };
        if response.stop_reason == Some(StopReason::Stop) {
            let completed_web_search = output.completed_web_search || self.completed_web_search;
            if output.refused || self.refused {
                response.stop_reason = Some(StopReason::ProviderRefusal);
            } else if response.tool_calls().is_empty()
                && (self.end_turn == Some(false)
                    || (completed_web_search && response.text().trim().is_empty()))
            {
                response.stop_reason = Some(StopReason::PauseTurn);
            }
        }
        validate_provider_state_limits(&response.items)?;
        Ok(response)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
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
                            .saturating_add(t.provider_item_id.as_ref().map_or(0, String::len))
                    })
                    .sum::<usize>(),
            );
        let captured_raw_bytes: usize = self
            .output_items
            .as_ref()
            .map_or(0, |items| {
                items.iter().map(|(_, item)| item.raw.byte_len()).sum()
            })
            .saturating_add(
                self.done_items
                    .values()
                    .map(|item| item.raw.byte_len())
                    .sum(),
            );
        let streamed_items_bytes: usize = self
            .streamed_items
            .values()
            .map(|item| {
                std::mem::size_of::<StreamedItem>()
                    .saturating_add(item.message_id.as_ref().map_or(0, String::len))
                    .saturating_add(match &item.phase {
                        Some(AssistantPhase::Other(s)) => s.len(),
                        _ => 0,
                    })
                    .saturating_add(
                        item.text_ranges
                            .len()
                            .saturating_mul(std::mem::size_of::<Range<usize>>()),
                    )
                    .saturating_add(
                        item.tool_slots
                            .len()
                            .saturating_mul(std::mem::size_of::<usize>()),
                    )
            })
            .sum();
        let reasoning_identity_bytes: usize = self
            .reasoning_timings
            .identities
            .iter()
            .map(|id| {
                std::mem::size_of::<ReasoningIdentity>()
                    .saturating_add(id.item_id.as_ref().map_or(0, String::len))
            })
            .sum();
        self.content
            .len()
            .saturating_add(self.reasoning.len())
            .saturating_add(tools_bytes)
            .saturating_add(streamed_items_bytes)
            .saturating_add(reasoning_identity_bytes)
            .saturating_add(self.provider_state_bytes.max(captured_raw_bytes))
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use serde_json::{json, Value};

    fn accumulator() -> ResponsesAccumulator {
        ResponsesAccumulator::new(ProviderScope::new(ApiBackend::Responses, "test", "model"))
    }

    fn apply(acc: &mut ResponsesAccumulator, event: &str, data: Value, at: Instant) {
        acc.apply_at(event, &data, &data.to_string(), at).unwrap();
    }

    fn reasoning_durations(acc: ResponsesAccumulator) -> Vec<Option<u64>> {
        acc.into_response()
            .unwrap()
            .items
            .into_iter()
            .filter_map(|item| match item {
                ConversationItem::Reasoning(reasoning) => Some(reasoning.duration_ms),
                _ => None,
            })
            .collect()
    }

    fn reasoning(id: &str, text: &str) -> Value {
        json!({"type":"reasoning","id":id,"summary":[{"type":"summary_text","text":text}]})
    }

    fn text(text: &str) -> Value {
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
    }

    #[test]
    fn reasoning_duration_skips_unstreamed_terminal_items() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.reasoning_summary_text.delta",
            json!({"output_index":3,"item_id":"rs_visible","delta":"visible"}),
            start,
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"output_index":4,"delta":"answer"}),
            start + Duration::from_millis(3200),
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"response":{"output":[text("before"), reasoning("rs_hidden", "hidden"), {"type":"web_search_call","id":"ws_1"}, reasoning("rs_visible", "visible"), text("answer")]}}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [None, Some(3200)]);
    }

    #[test]
    fn reasoning_duration_is_recorded_for_each_streamed_item() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"output_index":0,"delta":"first"}),
            start,
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"output_index":1,"delta":"first answer"}),
            start + Duration::from_millis(100),
        );
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"output_index":2,"delta":"second"}),
            start + Duration::from_millis(500),
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"output_index":3,"delta":"second answer"}),
            start + Duration::from_millis(800),
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"response":{"output":[reasoning("rs_first", "first"), text("first answer"), reasoning("rs_second", "second"), text("second answer")]}}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [Some(100), Some(300)]);
    }

    #[test]
    fn reasoning_duration_matches_item_id_without_output_index() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"item_id":"rs_visible","delta":"visible"}),
            start,
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"delta":"answer"}),
            start + Duration::from_millis(3200),
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"response":{"output":[reasoning("rs_hidden", "hidden"), reasoning("rs_visible", "visible"), text("answer")]}}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [None, Some(3200)]);
    }

    #[test]
    fn reasoning_duration_keeps_sparse_done_item_indices() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.output_item.done",
            json!({"output_index":4,"item":{"type":"reasoning","encrypted_content":"enc","summary":[]}}),
            start,
        );
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"output_index":9,"delta":"visible"}),
            start,
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"delta":"answer"}),
            start + Duration::from_millis(3200),
        );
        apply(
            &mut acc,
            "response.output_item.done",
            json!({"output_index":9,"item":{"type":"reasoning","summary":[{"type":"summary_text","text":"visible"}]}}),
            start,
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"type":"response.completed"}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [None, Some(3200)]);
    }

    #[test]
    fn reasoning_duration_links_index_and_id_deltas_via_added_item() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.output_item.added",
            json!({"output_index":9,"item":{"type":"reasoning","id":"rs_visible"}}),
            start,
        );
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"output_index":9,"delta":"vis"}),
            start,
        );
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"item_id":"rs_visible","delta":"ible"}),
            start + Duration::from_millis(100),
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"delta":"answer"}),
            start + Duration::from_millis(3200),
        );
        apply(
            &mut acc,
            "response.output_item.done",
            json!({"output_index":9,"item":{"type":"reasoning","summary":[{"type":"summary_text","text":"visible"}]}}),
            start,
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"type":"response.completed"}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [Some(3200)]);
    }

    #[test]
    fn reasoning_duration_is_absent_for_added_but_unstreamed_items() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.output_item.added",
            json!({"output_index":0,"item":reasoning("rs_hidden", "hidden")}),
            start,
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"response":{"output":[reasoning("rs_hidden", "hidden")]}}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [None]);
    }

    #[test]
    fn reasoning_duration_preserves_indexed_delta_fallback() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"output_index":3,"item_id":"rs_visible","delta":"visible"}),
            start,
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"delta":"answer"}),
            start + Duration::from_millis(3200),
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"response":{"output":[text("answer")]}}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [Some(3200)]);
    }

    #[test]
    fn reasoning_duration_does_not_guess_between_unidentified_items() {
        let start = Instant::now();
        let mut acc = accumulator();
        apply(
            &mut acc,
            "response.reasoning_text.delta",
            json!({"delta":"visible"}),
            start,
        );
        apply(
            &mut acc,
            "response.output_text.delta",
            json!({"delta":"answer"}),
            start + Duration::from_millis(3200),
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"response":{"output":[reasoning("rs_hidden", "hidden"), reasoning("rs_visible", "visible"), text("answer")]}}),
            start,
        );
        assert_eq!(reasoning_durations(acc), [None, None]);
    }

    #[test]
    fn reasoning_duration_preserves_unindexed_single_item_and_delta_fallback() {
        for output in [
            json!([reasoning("rs_visible", "visible"), text("answer")]),
            json!([text("answer")]),
        ] {
            let start = Instant::now();
            let mut acc = accumulator();
            apply(
                &mut acc,
                "response.reasoning_text.delta",
                json!({"delta":"visible"}),
                start,
            );
            apply(
                &mut acc,
                "response.output_text.delta",
                json!({"delta":"answer"}),
                start + Duration::from_millis(3200),
            );
            apply(
                &mut acc,
                "response.completed",
                json!({"response":{"output":output}}),
                start,
            );
            assert_eq!(reasoning_durations(acc), [Some(3200)]);
        }
    }

    #[test]
    fn reasoning_duration_includes_silent_time_between_added_and_summary_and_freezes_before_tool() {
        let start = Instant::now();
        let mut acc = accumulator();
        let added = json!({"output_index":0,"item":{"type":"reasoning","id":"rs_1"}});
        let deltas = acc
            .apply_at(
                "response.output_item.added",
                &added,
                &added.to_string(),
                start,
            )
            .unwrap();
        assert_eq!(deltas, vec![Delta::ThinkingStarted]);
        assert!(!acc.saw_output);

        apply(
            &mut acc,
            "response.reasoning_summary_text.delta",
            json!({"output_index":0,"item_id":"rs_1","delta":"brief"}),
            start + Duration::from_millis(8000),
        );
        let done = json!({"output_index":0,"item":reasoning("rs_1", "brief")});
        let done_deltas = acc
            .apply_at(
                "response.output_item.done",
                &done,
                &done.to_string(),
                start + Duration::from_millis(8200),
            )
            .unwrap();
        assert_eq!(
            done_deltas,
            vec![Delta::ThinkingFinished {
                duration_ms: Some(8200)
            }]
        );
        apply(
            &mut acc,
            "response.output_item.added",
            json!({"output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"wait_agent"}}),
            start + Duration::from_millis(8250),
        );
        apply(
            &mut acc,
            "response.output_item.done",
            json!({"output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"wait_agent","arguments":"{}"}}),
            start + Duration::from_millis(18000),
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"type":"response.completed"}),
            start + Duration::from_millis(18100),
        );
        assert_eq!(reasoning_durations(acc), [Some(8200)]);
    }

    #[test]
    fn unstreamed_reasoning_added_then_done_cancels_without_duration() {
        let start = Instant::now();
        let mut acc = accumulator();
        let added = json!({"output_index":0,"item":{"type":"reasoning","id":"rs_hidden"}});
        let deltas = acc
            .apply_at(
                "response.output_item.added",
                &added,
                &added.to_string(),
                start,
            )
            .unwrap();
        assert_eq!(deltas, vec![Delta::ThinkingStarted]);

        let done = json!({"output_index":0,"item":{"type":"reasoning","id":"rs_hidden","encrypted_content":"enc","summary":[]}});
        let done_deltas = acc
            .apply_at(
                "response.output_item.done",
                &done,
                &done.to_string(),
                start + Duration::from_millis(2000),
            )
            .unwrap();
        assert_eq!(
            done_deltas,
            vec![Delta::ThinkingFinished { duration_ms: None }]
        );
        apply(
            &mut acc,
            "response.completed",
            json!({"type":"response.completed"}),
            start + Duration::from_millis(2100),
        );
        assert_eq!(reasoning_durations(acc), [None]);
    }
}
