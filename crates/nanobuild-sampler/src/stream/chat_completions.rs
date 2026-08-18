use nanobuild_types::{ConversationResponse, ToolCall};

use crate::events::SamplingError;

pub enum Delta {
    Text(String),
    #[allow(dead_code)]
    Thinking(String),
    Tool {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
}

pub struct AccumTool {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Default)]
pub struct ChatCompletionsAccumulator {
    pub content: String,
    pub tools: Vec<AccumTool>,
    pub saw_output: bool,
    pub saw_done: bool,
}

impl ChatCompletionsAccumulator {
    pub fn apply_chunk(&mut self, v: &serde_json::Value) -> Vec<Delta> {
        let mut out = Vec::new();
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

    pub fn into_response(self) -> ConversationResponse {
        ConversationResponse {
            content: self.content,
            tool_calls: self
                .tools
                .into_iter()
                .map(|t| ToolCall {
                    id: t.id,
                    name: t.name,
                    arguments: t.arguments,
                })
                .collect(),
        }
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
