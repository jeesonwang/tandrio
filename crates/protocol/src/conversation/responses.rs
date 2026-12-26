use serde_json::{json, Value};

use super::{
    require_image_url, sanitize_tool_arguments, unpack_responses_tool_id, wrap_system_reminder,
    ConversationItem, ConversationRequest, ProviderStateError, ReasoningRequest, ToolChoice,
    ToolResultItem, UserItem,
};
use crate::ApiBackend;

/// Extract the display text of a Responses reasoning output item.
pub fn reasoning_display_text(item: &Value) -> Option<String> {
    if item["type"] != "reasoning" {
        return None;
    }
    let summary: String = item["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect();
    if !summary.is_empty() {
        return Some(summary);
    }

    let content: String = item["content"]
        .as_array()?
        .iter()
        .filter(|part| part["type"] == "reasoning_text")
        .filter_map(|part| part["text"].as_str())
        .collect();
    (!content.is_empty()).then_some(content)
}

pub fn encode_responses(req: &ConversationRequest) -> Result<Value, ProviderStateError> {
    encode_responses_with_options(req, None)
}

fn schema_is_responses_strict(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    let is_object = obj.get("properties").is_some()
        || match obj.get("type") {
            Some(Value::String(kind)) => kind == "object",
            Some(Value::Array(kinds)) => kinds.iter().any(|k| k.as_str() == Some("object")),
            _ => false,
        };
    if is_object {
        if obj.get("additionalProperties") != Some(&Value::Bool(false)) {
            return false;
        }
        let Some(props) = obj.get("properties").and_then(Value::as_object) else {
            return false;
        };
        let required = obj.get("required").and_then(Value::as_array);
        if !props.keys().all(|key| {
            required.is_some_and(|req| req.iter().any(|r| r.as_str() == Some(key.as_str())))
        }) {
            return false;
        }
        if !props.values().all(schema_is_responses_strict) {
            return false;
        }
    }
    if let Some(items) = obj.get("items") {
        if items.is_object() && !schema_is_responses_strict(items) {
            return false;
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(variants) = obj.get(key).and_then(Value::as_array) {
            if !variants.iter().all(schema_is_responses_strict) {
                return false;
            }
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(defs) = obj.get(key).and_then(Value::as_object) {
            if !defs.values().all(schema_is_responses_strict) {
                return false;
            }
        }
    }
    true
}

pub fn encode_responses_with_options(
    req: &ConversationRequest,
    max_completion_tokens: Option<u32>,
) -> Result<Value, ProviderStateError> {
    req.validate_tool_choice()?;
    let mut body = json!({"model": req.model, "stream": true});
    let mark_breakpoints = super::apply_openai_prompt_cache(req, ApiBackend::Responses, &mut body)?;
    let normalized = super::normalize_notices(&req.items)?;
    let items = normalized.as_ref();
    let mut instructions = String::new();
    let mut input = Vec::new();
    // A recorded pairing is usable only while the corresponding scoped reasoning
    // is still in the wire input. Older histories have no sample boundaries.
    let mut reasoning_index: Option<usize> = None;
    let last_route = items.iter().rev().find_map(|item| match item {
        ConversationItem::Route(route) => Some((route.provider.as_str(), route.model.as_str())),
        _ => None,
    });
    let current_route_matches_request =
        last_route.is_none_or(|(_, model)| model == req.provider_scope.model);
    let mut active_route: Option<(&str, &str)> = None;

    for (index, item) in items.iter().enumerate() {
        match item {
            ConversationItem::System(s) => {
                reasoning_index = None;
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(&s.content);
            }
            ConversationItem::User(u) => {
                reasoning_index = None;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": responses_user_content(u)?,
                }));
            }
            ConversationItem::SystemReminder(s) => {
                reasoning_index = None;
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": wrap_system_reminder(&s.content) }],
                }));
            }
            ConversationItem::Assistant(a) => {
                let can_replay_phase = req.provider_scope.backend == ApiBackend::Responses
                    && current_route_matches_request
                    && match last_route {
                        Some(target) => active_route == Some(target),
                        None => true,
                    };
                if !a.content.is_empty() {
                    let mut msg = json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": a.content }],
                    });
                    if can_replay_phase {
                        // PartialAnswer is a local transcript state, not a Responses wire phase.
                        if let Some(
                            phase @ (super::AssistantPhase::Commentary
                            | super::AssistantPhase::FinalAnswer),
                        ) = &a.phase
                        {
                            msg["phase"] = json!(phase);
                        }
                    }
                    input.push(msg);
                }
                let can_replay_tool_item_ids = reasoning_index.is_some_and(|reasoning| {
                    a.responses_tool_ids_paired.unwrap_or_else(|| {
                        items[reasoning + 1..index]
                            .iter()
                            .all(|item| matches!(item, ConversationItem::SessionMeta(_)))
                    })
                });
                for tc in &a.tool_calls {
                    let ids = unpack_responses_tool_id(&tc.id);
                    let mut call = json!({
                        "type": "function_call",
                        // Provider call id, not a display id.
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
                reasoning_index = None;
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": unpack_responses_tool_id(&t.tool_call_id).call_id,
                    "output": responses_tool_output(t)?,
                }));
            }
            ConversationItem::Reasoning(r) => {
                reasoning_index = None;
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
                reasoning_index = wire
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(|_| index);
                input.push(wire);
            }
            ConversationItem::BackendToolCall(b) => {
                if b.scope != req.provider_scope || b.scope.backend != ApiBackend::Responses {
                    reasoning_index = None;
                    continue;
                }
                let mut wire = b.raw.parse_wire_copy()?;
                strip_responses_output_only_fields(&mut wire);
                input.push(wire);
            }
            ConversationItem::Route(route) => {
                reasoning_index = None;
                active_route = Some((route.provider.as_str(), route.model.as_str()));
            }
            ConversationItem::SessionMeta(_) => continue,
            ConversationItem::BackgroundTaskNotice(notice) => {
                reasoning_index = None;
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
                reasoning_index = None;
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
                reasoning_index = None;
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

    if mark_breakpoints {
        apply_prompt_cache_breakpoints(&mut input);
    }
    body["instructions"] = Value::String(instructions);
    body["input"] = Value::Array(input);
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| {
                let mut tool = json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                });
                // OpenAI Responses defaults omitted strictness to true, which requires
                // additionalProperties: false and all properties required at every object level.
                if !schema_is_responses_strict(&t.parameters) {
                    tool["strict"] = Value::Bool(false);
                }
                tool
            })
            .collect::<Vec<_>>());
        match &req.tool_choice {
            ToolChoice::None => body["tool_choice"] = json!("none"),
            ToolChoice::Named(name) => {
                body["tool_choice"] = json!({"type": "function", "name": name});
                body["parallel_tool_calls"] = json!(false);
            }
            ToolChoice::Auto => {
                if let Some(parallel) = req.parallel_tool_calls {
                    body["parallel_tool_calls"] = json!(parallel);
                }
            }
        }
    }
    if let Some(max_tokens) = max_completion_tokens {
        body["max_output_tokens"] = json!(max_tokens);
    }
    let reasoning_active = matches!(&req.reasoning, ReasoningRequest::Effort(effort) if !effort.eq_ignore_ascii_case("none"));
    if let ReasoningRequest::Effort(effort) = &req.reasoning {
        body["reasoning"]["effort"] = json!(effort);
    }
    if let Some(temperature) = req.temperature {
        if !reasoning_active {
            body["temperature"] = json!(temperature.as_f32());
        }
    }
    super::charge_encoded_value(&body)?;
    Ok(body)
}

fn apply_prompt_cache_breakpoints(input: &mut [Value]) {
    const CACHEABLE_TYPES: &[&str] = &["input_text", "input_image", "input_file"];
    for index in 0..input.len() {
        let (field, text_type) = match input[index]["type"].as_str() {
            Some("message")
                if matches!(input[index]["role"].as_str(), Some("user" | "developer")) =>
            {
                ("content", None)
            }
            Some("function_call_output")
                if !input
                    .get(index + 1)
                    .is_some_and(|next| next["type"] == "function_call_output") =>
            {
                ("output", Some("input_text"))
            }
            _ => continue,
        };
        if let Some(content) = input[index].get_mut(field) {
            super::mark_prompt_cache_breakpoint(content, text_type, CACHEABLE_TYPES);
        }
    }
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
