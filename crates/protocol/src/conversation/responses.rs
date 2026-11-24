use serde_json::{json, Value};

use super::{
    require_image_url, sanitize_tool_arguments, unpack_responses_tool_id, wrap_system_reminder,
    ConversationItem, ConversationRequest, ProviderStateError, ReasoningRequest, ToolChoice,
    ToolResultItem, UserItem,
};
use crate::ApiBackend;

pub fn encode_responses(req: &ConversationRequest) -> Result<Value, ProviderStateError> {
    encode_responses_with_options(req, None)
}

pub fn encode_responses_with_options(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
) -> Result<Value, ProviderStateError> {
    let normalized = super::normalize_subagent_notices(&req.items)?;
    let items = normalized.as_ref();
    let mut instructions = String::new();
    let mut input = Vec::new();
    // Assistant items have no source scope. Reuse fc_ ids only after replaying
    // original reasoning in this response; client input starts a new response.
    let mut can_replay_tool_item_ids = false;

    for item in items {
        match item {
            ConversationItem::System(s) => {
                can_replay_tool_item_ids = false;
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(&s.content);
            }
            ConversationItem::User(u) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": responses_user_content(u)?,
                }));
            }
            ConversationItem::SystemReminder(s) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": wrap_system_reminder(&s.content) }],
                }));
            }
            ConversationItem::Assistant(a) => {
                if !a.content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": a.content }],
                    }));
                }
                for tc in &a.tool_calls {
                    let ids = unpack_responses_tool_id(&tc.id);
                    let mut call = json!({
                        "type": "function_call",
                        "call_id": ids.call_id,
                        "name": tc.name,
                        "arguments": sanitize_tool_arguments(ids.call_id, &tc.name, &tc.arguments),
                    });
                    if let Some(item_id) = ids.item_id.filter(|_| can_replay_tool_item_ids) {
                        call["id"] = json!(item_id);
                    }
                    input.push(call);
                }
            }
            ConversationItem::ToolResult(t) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": unpack_responses_tool_id(&t.tool_call_id).call_id,
                    "output": responses_tool_output(t)?,
                }));
            }
            ConversationItem::Reasoning(r) => {
                can_replay_tool_item_ids = false;
                if r.scope != req.provider_scope
                    || r.scope.backend != ApiBackend::Responses
                    || r.is_empty()
                {
                    continue;
                }
                let mut wire = match &r.raw {
                    Some(raw) => raw.parse_wire_copy()?,
                    None => {
                        let mut item = json!({"type": "reasoning"});
                        if let Some(id) = &r.id {
                            item["id"] = json!(id);
                        }
                        if let Some(encrypted) = &r.encrypted {
                            item["encrypted_content"] = json!(encrypted);
                        }
                        if let Some(text) = &r.text {
                            item["summary"] = json!([{"type": "summary_text", "text": text}]);
                        }
                        item
                    }
                };
                strip_responses_output_only_fields(&mut wire);
                can_replay_tool_item_ids = wire
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty());
                input.push(wire);
            }
            ConversationItem::BackendToolCall(b) => {
                if b.scope != req.provider_scope || b.scope.backend != ApiBackend::Responses {
                    can_replay_tool_item_ids = false;
                    continue;
                }
                let mut wire = b.raw.parse_wire_copy()?;
                strip_responses_output_only_fields(&mut wire);
                input.push(wire);
            }
            ConversationItem::Route(_) => can_replay_tool_item_ids = false,
            ConversationItem::SessionMeta(_) => continue,
            ConversationItem::SubagentNotice(notice) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": super::notice::subagent_notice_fragment(notice),
                    }],
                }));
            }
            ConversationItem::BackgroundTaskNotice(notice) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": super::notice::background_task_notice_fragment(notice),
                    }],
                }));
            }
            ConversationItem::AgentMessage(msg) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": super::notice::agent_message_fragment(msg),
                    }],
                }));
            }
            ConversationItem::TurnAborted(aborted) => {
                can_replay_tool_item_ids = false;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": super::notice::turn_aborted_fragment(aborted),
                    }],
                }));
            }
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
        if req.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!("none");
        } else if let Some(parallel) = req.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(parallel);
        }
    }
    if let Some(max_tokens) = max_completion_tokens {
        body["max_output_tokens"] = json!(max_tokens);
    }
    if req.provider_scope.backend.forwards_prompt_cache_key() {
        if let Some(key) = req
            .prompt_cache_key
            .as_deref()
            .filter(|key| !key.is_empty())
        {
            body["prompt_cache_key"] = json!(key);
        }
    }
    if let ReasoningRequest::Effort(effort) = &req.reasoning {
        body["reasoning"]["effort"] = json!(effort);
    }
    Ok(body)
}

fn responses_user_content(user: &UserItem) -> Result<Vec<Value>, ProviderStateError> {
    if user.images.is_empty() {
        return Ok(vec![json!({"type": "input_text", "text": user.content})]);
    }
    let mut parts = Vec::new();
    if !user.content.is_empty() {
        parts.push(json!({"type": "input_text", "text": user.content}));
    }
    for (index, image) in user.images.iter().enumerate() {
        parts.push(json!({
            "type": "input_text",
            "text": crate::attached_image_label(index + 1),
        }));
        parts.push(responses_image_part(image)?);
    }
    Ok(parts)
}

fn responses_tool_output(tool: &ToolResultItem) -> Result<Value, ProviderStateError> {
    let call_id = unpack_responses_tool_id(&tool.tool_call_id).call_id;
    if tool.images.is_empty() {
        return Ok(json!(tool.content));
    }
    let mut parts = vec![json!({"type": "input_text", "text": tool.content})];
    for (index, image) in tool.images.iter().enumerate() {
        parts.push(json!({
            "type": "input_text",
            "text": crate::tool_image_label(index + 1, call_id),
        }));
        parts.push(responses_image_part(image)?);
    }
    Ok(json!(parts))
}

fn responses_image_part(image: &crate::ImageRef) -> Result<Value, ProviderStateError> {
    let url = require_image_url(image)?;
    Ok(json!({
        "type": "input_image",
        "image_url": url,
        "detail": "auto",
    }))
}

fn strip_responses_output_only_fields(wire: &mut Value) {
    if let Some(obj) = wire.as_object_mut() {
        obj.remove("status");
        obj.remove("incomplete_details");
    }
}
