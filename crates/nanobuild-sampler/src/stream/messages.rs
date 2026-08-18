use std::collections::HashMap;

use nanobuild_types::ConversationResponse;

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
}

impl MessagesAccumulator {
    pub fn apply(&mut self, event: &str, data: &serde_json::Value) -> Vec<Delta> {
        match event {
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
            "message_stop" => {
                self.stopped = true;
                vec![]
            }
            _ => vec![],
        }
    }

    pub fn into_response(self) -> ConversationResponse {
        into_response(self.content, self.tools)
    }
}
