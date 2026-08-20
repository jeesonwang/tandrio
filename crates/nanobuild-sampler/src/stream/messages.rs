use std::collections::HashMap;

use nanobuild_types::{ConversationResponse, StopReason, TokenUsage};

use super::{into_response, AccumTool, Delta};

pub enum BlockKind {
    Text,
    Tool,
    Thinking,
}

#[derive(Default)]
pub struct MessagesAccumulator {
    pub content: String,
    pub tools: Vec<AccumTool>,
    pub blocks: HashMap<u32, BlockKind>,
    pub tool_slots: HashMap<u32, usize>, // content block index -> tools slot
    pub saw_output: bool,
    pub stopped: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
}

impl MessagesAccumulator {
    pub fn apply(&mut self, event: &str, data: &serde_json::Value) -> Vec<Delta> {
        match event {
            "message_start" => {
                let input_tokens = data
                    .pointer("/message/usage/input_tokens")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                if input_tokens > 0 {
                    self.usage = Some(TokenUsage {
                        input_tokens,
                        output_tokens: 0,
                    });
                }
                vec![]
            }
            "content_block_start" => {
                let index = data["index"].as_u64().unwrap_or(0) as u32;
                let block = &data["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        self.blocks.insert(index, BlockKind::Tool);
                        let id = block["id"].as_str().unwrap_or("").to_string();
                        let name = block["name"].as_str().unwrap_or("").to_string();
                        let slot = self.tools.len();
                        self.tools.push(AccumTool {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: String::new(),
                        });
                        self.tool_slots.insert(index, slot);
                        self.saw_output = true;
                        vec![Delta::Tool {
                            index,
                            id: Some(id),
                            name: Some(name),
                            arguments_delta: None,
                        }]
                    }
                    Some("thinking") => {
                        self.blocks.insert(index, BlockKind::Thinking);
                        vec![]
                    }
                    _ => {
                        self.blocks.insert(index, BlockKind::Text);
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
                        self.saw_output = true;
                        self.content.push_str(text);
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
                            return vec![];
                        }
                        self.saw_output = true;
                        vec![Delta::Thinking(text.to_string())]
                    }
                    _ => vec![],
                }
            }
            "message_delta" => {
                if let Some(output_tokens) = data
                    .pointer("/usage/output_tokens")
                    .and_then(|value| value.as_u64())
                {
                    self.usage
                        .get_or_insert_with(TokenUsage::default)
                        .output_tokens = output_tokens;
                }
                if let Some(reason) = data
                    .pointer("/delta/stop_reason")
                    .and_then(|value| value.as_str())
                {
                    self.stop_reason = match reason {
                        "max_tokens" => Some(StopReason::MaxTokens),
                        "model_context_window_exceeded" => {
                            Some(StopReason::ModelContextWindowExceeded)
                        }
                        "tool_use" => Some(StopReason::ToolCalls),
                        "end_turn" | "stop_sequence" => Some(StopReason::Stop),
                        _ => self.stop_reason,
                    };
                }
                vec![]
            }
            "message_stop" => {
                self.stopped = true;
                vec![]
            }
            _ => vec![],
        }
    }

    pub fn into_response(self) -> ConversationResponse {
        into_response(self.content, self.tools, self.usage, self.stop_reason)
    }
}
