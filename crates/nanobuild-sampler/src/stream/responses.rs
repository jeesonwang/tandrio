use std::collections::HashMap;

use nanobuild_types::{ConversationResponse, StopReason, TokenUsage};

use super::{into_response, AccumTool, Delta};

fn parse_usage(response: &serde_json::Value) -> Option<TokenUsage> {
    let input_tokens = response
        .pointer("/usage/input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let output_tokens = response
        .pointer("/usage/output_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    (input_tokens > 0 || output_tokens > 0).then_some(TokenUsage {
        input_tokens,
        output_tokens,
    })
}

#[derive(Default)]
pub struct ResponsesAccumulator {
    pub content: String,
    pub tools: Vec<AccumTool>,
    pub index_map: HashMap<u32, usize>, // output_index -> tools slot
    pub saw_output: bool,
    pub completed: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
}

impl ResponsesAccumulator {
    pub fn apply(&mut self, event: &str, data: &serde_json::Value) -> Vec<Delta> {
        match event {
            "response.output_text.delta" => {
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return vec![];
                }
                self.saw_output = true;
                self.content.push_str(text);
                vec![Delta::Text(text.to_string())]
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return vec![];
                }
                self.saw_output = true;
                vec![Delta::Thinking(text.to_string())]
            }
            "response.output_item.added" => {
                let item = &data["item"];
                if item["type"].as_str() != Some("function_call") {
                    return vec![];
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
                vec![Delta::Tool {
                    index: output_index,
                    id: Some(id),
                    name: Some(name),
                    arguments_delta: None,
                }]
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
                vec![Delta::Tool {
                    index: output_index,
                    id: None,
                    name: None,
                    arguments_delta: Some(chunk.to_string()),
                }]
            }
            "response.completed" => {
                self.usage = parse_usage(&data["response"]);
                self.stop_reason = Some(StopReason::Stop);
                self.completed = true;
                vec![]
            }
            "response.incomplete" => {
                self.usage = parse_usage(&data["response"]);
                self.stop_reason = Some(StopReason::MaxTokens);
                self.completed = true;
                vec![]
            }
            _ => vec![],
        }
    }

    pub fn into_response(self) -> ConversationResponse {
        into_response(self.content, self.tools, self.usage, self.stop_reason)
    }
}
