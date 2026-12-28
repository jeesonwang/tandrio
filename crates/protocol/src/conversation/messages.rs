use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::{
    prepared_image, sanitize_tool_arguments, unpack_responses_tool_id, wrap_system_reminder,
    ConversationItem, ConversationRequest, InvocationOutcome, ProviderStateError, ReasoningItem,
    ReasoningRequest, ToolChoice, ToolResultItem, UserItem,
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
    encode_messages_with_cache_control(req, max_completion_tokens, true)
}

/// An endpoint that rejected cache controls can omit them before budget accounting.
pub fn encode_messages_with_cache_control(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
    allow_cache_control: bool,
) -> Result<Value, ProviderStateError> {
    req.validate_tool_choice()?;
    let normalized = super::normalize_notices(&req.items)?;
    let items = normalized.as_ref();
    let tool_ids = MessagesToolIdMap::from_items(items);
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

    for item in items {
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
                messages.push(json!({
                    "role": "user",
                    "content": messages_user_content(u)?,
                }));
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
                    let call_id = tool_ids.wire_id(&tc.id);
                    let input: Value = serde_json::from_str(&sanitize_tool_arguments(
                        &call_id,
                        &tc.name,
                        &tc.arguments,
                    ))
                    .expect("sanitize_tool_arguments always returns a JSON object");
                    pending_assistant.push(json!({
                        "type": "tool_use",
                        "id": call_id,
                        "name": tc.name,
                        "input": input,
                    }));
                }
            }
            ConversationItem::ToolResult(t) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                pending_tool_results.push(messages_tool_result(t, &tool_ids)?);
            }
            ConversationItem::Reasoning(r) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                // A signature-less thinking block is rejected on the next request.
                // Redacted data replays as redacted_thinking. Unsigned text becomes
                // a normal text block. A signature still replays as thinking.
                if let Some(block) = messages_reasoning_block(r, &req.provider_scope) {
                    pending_assistant.push(block);
                }
            }
            ConversationItem::BackendToolCall(b) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                // Messages v1 has no supported replay format for server-side tool calls.
                // Never convert them to assistant text, even on the same backend.
                let _ = b;
            }
            ConversationItem::SessionMeta(_) | ConversationItem::Route(_) => {}
            ConversationItem::BackgroundTaskNotice(notice) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({
                    "role": "user",
                    "content": super::notice::background_task_notice_fragment(notice),
                }));
            }
            ConversationItem::AgentMessage(msg) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({
                    "role": "user",
                    "content": super::notice::agent_message_fragment(msg),
                }));
            }
            ConversationItem::TurnAborted(aborted) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({
                    "role": "user",
                    "content": super::notice::turn_aborted_fragment(aborted),
                }));
            }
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
        match &req.tool_choice {
            ToolChoice::None => body["tool_choice"] = json!({"type": "none"}),
            ToolChoice::Named(name) => {
                body["tool_choice"] =
                    json!({"type": "tool", "name": name, "disable_parallel_tool_use": true});
            }
            ToolChoice::Auto if req.parallel_tool_calls == Some(false) => {
                body["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
            }
            ToolChoice::Auto => {}
        }
    }
    match &req.reasoning {
        ReasoningRequest::MessagesAdaptive { effort } => {
            body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
            body["output_config"] = json!({"effort": effort});
        }
        ReasoningRequest::MessagesDisabled => {
            body["thinking"] = json!({"type": "disabled"});
        }
        ReasoningRequest::Omit | ReasoningRequest::Effort(_) => {}
    }
    if let Some(temperature) = req.temperature {
        if !matches!(req.reasoning, ReasoningRequest::MessagesAdaptive { .. }) {
            body["temperature"] = json!(temperature.as_f32());
        }
    }
    if allow_cache_control
        && req
            .prompt_cache_options
            .is_none_or(|options| options.enabled && options.apply_messages_cache_control)
    {
        apply_cache_control(&mut body);
    }
    super::charge_encoded_value(&body)?;
    Ok(body)
}

fn messages_user_content(user: &UserItem) -> Result<Value, ProviderStateError> {
    if user.images.is_empty() {
        return Ok(json!(user.content));
    }
    let mut parts = Vec::new();
    if !user.content.is_empty() {
        parts.push(json!({"type": "text", "text": user.content}));
    }
    for (index, image) in user.images.iter().enumerate() {
        parts.push(json!({
            "type": "text",
            "text": crate::attached_image_label(index + 1),
        }));
        parts.push(messages_image_block(image)?);
    }
    Ok(json!(parts))
}

/// Only these blocks can be replayed without reclassifying a draft as text.
pub fn has_native_thinking(reasoning: &ReasoningItem) -> bool {
    reasoning
        .encrypted
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || redacted_thinking_data(reasoning).is_some()
}

fn messages_reasoning_block(
    reasoning: &ReasoningItem,
    scope: &super::ProviderScope,
) -> Option<Value> {
    if reasoning.scope != *scope || reasoning.scope.backend != ApiBackend::Messages {
        return None;
    }
    if let Some(data) = redacted_thinking_data(reasoning) {
        return Some(json!({
            "type": "redacted_thinking",
            "data": data,
        }));
    }
    if let Some(signature) = reasoning
        .encrypted
        .as_deref()
        .filter(|signature| !signature.is_empty())
    {
        return Some(json!({
            "type": "thinking",
            "thinking": reasoning.text.clone().unwrap_or_default(),
            "signature": signature,
        }));
    }
    reasoning
        .text
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(|text| json!({"type": "text", "text": text}))
}

fn redacted_thinking_data(reasoning: &ReasoningItem) -> Option<String> {
    let value = reasoning.raw.as_ref()?.parse_wire_copy().ok()?;
    if value.get("type").and_then(Value::as_str) != Some("redacted_thinking") {
        return None;
    }
    value
        .get("data")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
        .map(str::to_string)
}

fn messages_tool_result(
    tool: &ToolResultItem,
    tool_ids: &MessagesToolIdMap,
) -> Result<Value, ProviderStateError> {
    let call_id = tool_ids.wire_id(&tool.tool_call_id);
    let mut value = if tool.images.is_empty() {
        json!({
            "type": "tool_result",
            "tool_use_id": call_id,
            "content": tool.content,
        })
    } else {
        let mut content = vec![json!({"type": "text", "text": tool.content})];
        for (index, image) in tool.images.iter().enumerate() {
            content.push(json!({
                "type": "text",
                "text": crate::tool_image_label(index + 1, &call_id),
            }));
            content.push(messages_image_block(image)?);
        }
        json!({
            "type": "tool_result",
            "tool_use_id": call_id,
            "content": content,
        })
    };
    if let Some(is_error) = messages_tool_is_error(tool) {
        value["is_error"] = json!(is_error);
    }
    Ok(value)
}

/// Legacy rows omit both fields. `outcome` wins when it was recorded; `ok`
/// covers rows written before outcomes existed.
fn messages_tool_is_error(tool: &ToolResultItem) -> Option<bool> {
    if let Some(outcome) = tool.outcome {
        return Some(outcome != InvocationOutcome::Succeeded);
    }
    tool.ok.map(|ok| !ok)
}

const MESSAGES_TOOL_ID_MAX: usize = 64;

/// Request-local Anthropic tool ids. A call and its result share one wire id.
/// Ids that only differ past 64 characters, or that sanitize to the same
/// string, get a stable suffix so truncation cannot collide.
#[derive(Default)]
struct MessagesToolIdMap {
    assigned: HashMap<String, String>,
    used: HashSet<String>,
}

impl MessagesToolIdMap {
    fn from_items(items: &[ConversationItem]) -> Self {
        let mut map = Self::default();
        for item in items {
            match item {
                ConversationItem::Assistant(assistant) => {
                    for call in &assistant.tool_calls {
                        map.assign(unpack_responses_tool_id(&call.id).call_id);
                    }
                }
                ConversationItem::ToolResult(result) => {
                    map.assign(unpack_responses_tool_id(&result.tool_call_id).call_id);
                }
                _ => {}
            }
        }
        map
    }

    fn assign(&mut self, call_id: &str) {
        if self.assigned.contains_key(call_id) {
            return;
        }
        let sanitized = sanitize_messages_tool_id(call_id);
        let wire = self.allocate(&sanitized, call_id);
        self.used.insert(wire.clone());
        self.assigned.insert(call_id.to_string(), wire);
    }

    fn wire_id(&self, stored: &str) -> String {
        // Stored provider id, sanitized for this API. Not a display id.
        let call_id = unpack_responses_tool_id(stored).call_id;
        if let Some(wire) = self.assigned.get(call_id) {
            return wire.clone();
        }
        let sanitized = sanitize_messages_tool_id(call_id);
        if sanitized.len() <= MESSAGES_TOOL_ID_MAX {
            sanitized
        } else {
            fit_messages_tool_id(&sanitized, &messages_tool_id_hash(call_id))
        }
    }

    fn allocate(&self, sanitized: &str, original: &str) -> String {
        let hash = messages_tool_id_hash(original);
        let preferred = if sanitized.len() <= MESSAGES_TOOL_ID_MAX {
            sanitized.to_string()
        } else {
            fit_messages_tool_id(sanitized, &hash)
        };
        if !self.used.contains(&preferred) {
            return preferred;
        }
        for generation in 2..10_000 {
            let candidate = fit_messages_tool_id(sanitized, &format!("{hash}{generation}"));
            if !self.used.contains(&candidate) {
                return candidate;
            }
        }
        let fallback = format!("tool{}", self.used.len());
        if fallback.len() <= MESSAGES_TOOL_ID_MAX && !self.used.contains(&fallback) {
            return fallback;
        }
        format!("tool{:08x}", self.used.len())
    }
}

fn sanitize_messages_tool_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len().max(1));
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('t');
    }
    out
}

fn fit_messages_tool_id(sanitized: &str, suffix_body: &str) -> String {
    let suffix_body = if suffix_body.len() >= MESSAGES_TOOL_ID_MAX {
        &suffix_body[suffix_body.len() - (MESSAGES_TOOL_ID_MAX - 1)..]
    } else {
        suffix_body
    };
    let prefix_len = MESSAGES_TOOL_ID_MAX - (suffix_body.len() + 1);
    let prefix = if sanitized.len() > prefix_len {
        &sanitized[..prefix_len]
    } else {
        sanitized
    };
    format!("{prefix}_{suffix_body}")
}

fn messages_tool_id_hash(input: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", hash as u32)
}

fn messages_image_block(image: &crate::ImageRef) -> Result<Value, ProviderStateError> {
    Ok(match prepared_image(image)? {
        crate::image::PreparedImageUrl::Remote(url) => json!({
            "type": "image",
            "source": {"type": "url", "url": url},
        }),
        crate::image::PreparedImageUrl::Data { media_type, data } => json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data,
            },
        }),
    })
}

fn ephemeral_cache_control() -> Value {
    json!({"type": "ephemeral"})
}

fn mark_message_cache_breakpoint(msg: &mut Value) -> bool {
    let Some(content) = msg.get_mut("content") else {
        return false;
    };
    if let Some(text) = content.as_str() {
        let text = text.to_string();
        *content = json!([{
            "type": "text",
            "text": text,
            "cache_control": ephemeral_cache_control(),
        }]);
        return true;
    }
    let Some(blocks) = content.as_array_mut() else {
        return false;
    };
    for block in blocks.iter_mut().rev() {
        let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "thinking" || ty == "redacted_thinking" {
            continue;
        }
        if block.is_object() {
            block["cache_control"] = ephemeral_cache_control();
            return true;
        }
    }
    false
}

/// Anthropic allows at most four `cache_control` breakpoints. Prefix order is
/// tools → system → messages, so the last tool and system cover the stable
/// harness prefix; two conversation marks cover the previous turn and the tip.
fn apply_cache_control(body: &mut Value) {
    const MAX_BREAKPOINTS: usize = 4;
    let mut used = 0usize;

    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        if let Some(last) = tools.last_mut() {
            if last.is_object() {
                last["cache_control"] = ephemeral_cache_control();
                used += 1;
            }
        }
    }

    if used < MAX_BREAKPOINTS {
        if let Some(system) = body.get("system").and_then(Value::as_str) {
            if !system.is_empty() {
                let text = system.to_string();
                body["system"] = json!([{
                    "type": "text",
                    "text": text,
                    "cache_control": ephemeral_cache_control(),
                }]);
                used += 1;
            }
        }
    }

    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    if used >= MAX_BREAKPOINTS || messages.is_empty() {
        return;
    }

    let tip = (0..messages.len())
        .rev()
        .find(|&i| mark_message_cache_breakpoint(&mut messages[i]));
    used += usize::from(tip.is_some());
    if used >= MAX_BREAKPOINTS {
        return;
    }
    let Some(tip) = tip else {
        return;
    };
    let prev = messages[..tip]
        .iter()
        .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("assistant"))
        .and_then(|assistant| {
            messages[..assistant]
                .iter()
                .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
        });
    if let Some(prev) = prev {
        mark_message_cache_breakpoint(&mut messages[prev]);
    }
}
