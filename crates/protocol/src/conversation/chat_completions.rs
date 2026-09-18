use serde_json::{json, Value};

use super::{
    sanitize_tool_arguments, wrap_system_reminder, ConversationItem, ConversationRequest,
    ProviderStateError, ToolChoice,
};

pub fn encode_chat_completions(req: &ConversationRequest) -> Result<Value, ProviderStateError> {
    encode_chat_completions_inner(req, None, false)
}

pub fn encode_chat_completions_with_options(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
    include_usage: bool,
) -> Result<Value, ProviderStateError> {
    encode_chat_completions_inner(req, max_completion_tokens, include_usage)
}

fn encode_chat_completions_inner(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
    include_usage: bool,
) -> Result<Value, ProviderStateError> {
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "messages": items_to_chat_messages(&req.items),
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                }
            }))
            .collect::<Vec<_>>());
        if req.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!("none");
        }
    }
    if let Some(max_tokens) = max_completion_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if include_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    Ok(body)
}

pub fn items_to_chat_messages(items: &[ConversationItem]) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::System(s) => Some(json!({"role": "system", "content": s.content})),
            ConversationItem::User(u) => Some(json!({"role": "user", "content": u.content})),
            ConversationItem::SystemReminder(s) => Some(json!({
                "role": "user",
                "content": wrap_system_reminder(&s.content),
            })),
            ConversationItem::Assistant(a) => {
                let mut msg = json!({"role": "assistant", "content": a.content});
                if !a.tool_calls.is_empty() {
                    msg["tool_calls"] = Value::Array(
                        a.tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": sanitize_tool_arguments(&tc.id, &tc.name, &tc.arguments),
                                    }
                                })
                            })
                            .collect(),
                    );
                }
                Some(msg)
            }
            ConversationItem::ToolResult(t) => Some(json!({
                "role": "tool",
                "tool_call_id": t.tool_call_id,
                "content": t.content,
            })),
            ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::SessionMeta(_) => None,
        })
        .collect()
}
