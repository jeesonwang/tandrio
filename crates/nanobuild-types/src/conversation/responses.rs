use serde_json::{json, Value};

use super::{sanitize_tool_arguments, wrap_system_reminder, ConversationItem, ConversationRequest};

pub fn encode_responses(req: &ConversationRequest) -> Value {
    encode_responses_with_options(req, None)
}

pub fn encode_responses_with_options(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
) -> Value {
    let mut instructions = String::new();
    let mut input = Vec::new();

    for item in &req.items {
        match item {
            ConversationItem::System(s) => {
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(&s.content);
            }
            ConversationItem::User(u) => input.push(json!({
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": u.content }],
            })),
            ConversationItem::SystemReminder(s) => input.push(json!({
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": wrap_system_reminder(&s.content) }],
            })),
            ConversationItem::Assistant(a) => {
                if !a.content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": a.content }],
                    }));
                }
                for tc in &a.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        "arguments": sanitize_tool_arguments(&tc.id, &tc.name, &tc.arguments),
                    }));
                }
            }
            ConversationItem::ToolResult(t) => input.push(json!({
                "type": "function_call_output",
                "call_id": t.tool_call_id,
                "output": t.content,
            })),
        }
    }

    let mut body = json!({
        "model": req.model,
        "stream": true,
        "instructions": instructions,
        "input": input,
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            }))
            .collect::<Vec<_>>());
    }
    if let Some(max_tokens) = max_completion_tokens {
        body["max_output_tokens"] = json!(max_tokens);
    }
    body
}
