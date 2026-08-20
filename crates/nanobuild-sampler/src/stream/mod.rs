pub mod chat_completions;
pub mod messages;
pub mod responses;

use nanobuild_types::{ApiBackend, ConversationResponse, StopReason, TokenUsage, ToolCall};

pub struct SseEvent {
    pub event: String, // default "message"
    pub data: String,
}

pub enum StreamKind {
    ChatCompletions,
    Responses,
    Messages,
}

impl StreamKind {
    pub fn from_backend(backend: ApiBackend) -> Self {
        match backend {
            ApiBackend::ChatCompletions => Self::ChatCompletions,
            ApiBackend::Responses => Self::Responses,
            ApiBackend::Messages => Self::Messages,
        }
    }
}

pub enum Delta {
    Text(String),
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

impl AccumTool {
    pub fn into_tool_call(self) -> ToolCall {
        ToolCall {
            id: self.id,
            name: self.name,
            arguments: self.arguments,
        }
    }
}

pub fn into_response(
    content: String,
    tools: Vec<AccumTool>,
    usage: Option<TokenUsage>,
    stop_reason: Option<StopReason>,
) -> ConversationResponse {
    ConversationResponse {
        content,
        tool_calls: tools.into_iter().map(AccumTool::into_tool_call).collect(),
        usage,
        stop_reason,
        model_metadata: None,
    }
}

#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: String,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line);
            if let Some(ev) = self.push_line(&line) {
                out.push(ev);
            }
        }
        out
    }

    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let leftover = std::mem::take(&mut self.buf);
            let line = String::from_utf8_lossy(&leftover);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(ev) = self.push_line(line) {
                return Some(ev);
            }
        }
        self.flush()
    }

    fn push_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.flush();
        }
        if line.starts_with(':') {
            return None;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = strip_one_space(rest).to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = strip_one_space(rest);
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest);
        }
        None
    }

    fn flush(&mut self) -> Option<SseEvent> {
        if self.event.is_empty() && self.data.is_empty() {
            return None;
        }
        let event = if self.event.is_empty() {
            "message".to_string()
        } else {
            std::mem::take(&mut self.event)
        };
        let data = std::mem::take(&mut self.data);
        Some(SseEvent { event, data })
    }
}

fn strip_one_space(s: &str) -> &str {
    s.strip_prefix(' ').unwrap_or(s)
}
