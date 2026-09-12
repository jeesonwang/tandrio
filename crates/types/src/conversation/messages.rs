use serde_json::{json, Value};

use super::{
    sanitize_tool_arguments, wrap_system_reminder, ConversationItem, ConversationRequest,
    ProviderStateError,
};
use crate::ApiBackend;

const MAX_TOKENS: u32 = 8192;

pub fn encode_messages(req: &ConversationRequest) -> Result<Value, ProviderStateError> {
    encode_messages_with_options(req, Some(MAX_TOKENS))
}

pub fn encode_messages_with_options(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
) -> Result<Value, ProviderStateError> {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let mut pending_assistant: Vec<Value> = Vec::new();

    let flush_tools = |pending: &mut Vec<Value>, msgs: &mut Vec<Value>| {
        if !pending.is_empty() {
            msgs.push(json!({"role": "user", "content": pending.clone()}));
            pending.clear();
        }
    };
    let flush_assistant = |pending: &mut Vec<Value>, msgs: &mut Vec<Value>| {
        if !pending.is_empty() {
            msgs.push(json!({"role": "assistant", "content": pending.clone()}));
            pending.clear();
        }
    };

    for item in &req.items {
        match item {
            ConversationItem::System(s) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tools(&mut pending_tool_results, &mut messages);
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(&s.content);
            }
            ConversationItem::User(u) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tools(&mut pending_tool_results, &mut messages);
                let content = if u.images.is_empty() {
                    json!(u.content)
                } else {
                    let mut parts = vec![json!({"type": "text", "text": u.content})];
                    for url in &u.images {
                        parts.push(json!({
                            "type": "image",
                            "source": {"type": "url", "url": url},
                        }));
                    }
                    json!(parts)
                };
                messages.push(json!({"role": "user", "content": content}));
            }
            ConversationItem::SystemReminder(s) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({
                    "role": "user",
                    "content": wrap_system_reminder(&s.content),
                }));
            }
            ConversationItem::Assistant(a) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                if !a.content.is_empty() {
                    pending_assistant.push(json!({"type": "text", "text": a.content}));
                }
                for tc in &a.tool_calls {
                    let input: Value = serde_json::from_str(&sanitize_tool_arguments(
                        &tc.id,
                        &tc.name,
                        &tc.arguments,
                    ))
                    .expect("sanitize_tool_arguments always returns a JSON object");
                    pending_assistant.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": input,
                    }));
                }
            }
            ConversationItem::ToolResult(t) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": t.tool_call_id,
                    "content": t.content,
                }));
            }
            ConversationItem::Reasoning(r) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                if r.scope == req.provider_scope
                    && r.scope.backend == ApiBackend::Messages
                    && r.encrypted
                        .as_deref()
                        .is_some_and(|signature| !signature.is_empty())
                {
                    pending_assistant.push(json!({
                        "type": "thinking",
                        "thinking": r.text.clone().unwrap_or_default(),
                        "signature": r.encrypted.clone().expect("checked above"),
                    }));
                }
            }
            ConversationItem::BackendToolCall(b) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                // Messages v1 不定义当前计划支持的 server-side replay item。
                // 包括同 backend/foreign backend 在内都不转换成 assistant text。
                let _ = b;
            }
            ConversationItem::SessionMeta(_) => {}
        }
    }
    flush_assistant(&mut pending_assistant, &mut messages);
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
    Ok(body)
}
