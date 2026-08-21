use serde_json::{json, Value};

use super::{sanitize_tool_arguments, wrap_system_reminder, ConversationItem, ConversationRequest};

const MAX_TOKENS: u32 = 8192;

pub fn encode_messages(req: &ConversationRequest) -> Value {
    encode_messages_with_options(req, Some(MAX_TOKENS))
}

pub fn encode_messages_with_options(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
) -> Value {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tools = |pending: &mut Vec<Value>, msgs: &mut Vec<Value>| {
        if !pending.is_empty() {
            msgs.push(json!({"role": "user", "content": pending.clone()}));
            pending.clear();
        }
    };

    for item in &req.items {
        match item {
            ConversationItem::System(s) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(&s.content);
            }
            ConversationItem::User(u) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({"role": "user", "content": u.content}));
            }
            ConversationItem::SystemReminder(s) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({
                    "role": "user",
                    "content": wrap_system_reminder(&s.content),
                }));
            }
            ConversationItem::Assistant(a) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                let mut content = Vec::new();
                if !a.content.is_empty() {
                    content.push(json!({"type": "text", "text": a.content}));
                }
                for tc in &a.tool_calls {
                    let input: Value = serde_json::from_str(&sanitize_tool_arguments(
                        &tc.id,
                        &tc.name,
                        &tc.arguments,
                    ))
                    .expect("sanitize_tool_arguments always returns a JSON object");
                    content.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": input,
                    }));
                }
                messages.push(json!({"role": "assistant", "content": content}));
            }
            ConversationItem::ToolResult(t) => {
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": t.tool_call_id,
                    "content": t.content,
                }));
            }
        }
    }
    flush_tools(&mut pending_tool_results, &mut messages);

    let mut body = json!({
        "model": req.model,
        "stream": true,
        "max_tokens": max_completion_tokens.unwrap_or(MAX_TOKENS),
        "system": system,
        "messages": messages,
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters,
            }))
            .collect::<Vec<_>>());
    }
    body
}
