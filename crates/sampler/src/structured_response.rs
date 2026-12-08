//! Protocol evidence for a single forced tool call, before stream normalization.

use std::fmt;

use protocol::ApiBackend;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::stream::ParsedSseEvent;

/// Safe, bounded reasons for rejecting a forced tool response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StructuredResponseFailure {
    #[error("endpoint explicitly rejected forced tools")]
    ExplicitUnsupported,
    #[error("response violated the named tool contract")]
    ContractViolation,
    #[error("response lacks complete protocol termination")]
    IncompleteTermination,
}

use StructuredResponseFailure::{ContractViolation, IncompleteTermination};
type Evidence = Result<(), StructuredResponseFailure>;
type Fingerprint = [u8; 32];

fn digest(s: &str) -> Fingerprint {
    Sha256::digest(s.as_bytes()).into()
}

fn require(ok: bool) -> Evidence {
    ok.then_some(()).ok_or(ContractViolation)
}

fn complete(ok: bool) -> Evidence {
    ok.then_some(()).ok_or(IncompleteTermination)
}

fn index(v: &Value) -> Result<u32, StructuredResponseFailure> {
    v.as_u64()
        .and_then(|n| n.try_into().ok())
        .ok_or(ContractViolation)
}

fn string(v: &Value) -> Result<&str, StructuredResponseFailure> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .ok_or(ContractViolation)
}

fn bind(slot: &mut Option<Fingerprint>, value: &Value) -> Evidence {
    if !value.is_null() {
        let id = digest(string(value)?);
        require(slot.is_none_or(|old| old == id))?;
        *slot = Some(id);
    }
    Ok(())
}

pub(crate) fn explicit_tool_rejection(error: &Value) -> bool {
    match error["code"].as_str() {
        Some(
            "tools_not_supported"
            | "tool_choice_not_supported"
            | "unsupported_tool_choice"
            | "unsupported_tools",
        ) => true,
        Some("unsupported_parameter" | "unsupported_value" | "not_supported") => {
            matches!(error["param"].as_str(), Some("tool_choice" | "tools"))
        }
        _ => false,
    }
}

fn whitespace(v: &Value) -> bool {
    v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty())
}

// serde_json::Value accepts duplicate object members. Decode into a checked
// tree for this event only; serde_json retains its normal recursion limit.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = Unique;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON with unique object members")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
                let mut object = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if object.contains_key(&key) {
                        return Err(de::Error::custom("duplicate object member"));
                    }
                    object.insert(key, map.next_value::<Unique>()?.0);
                }
                Ok(Unique(Value::Object(object)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<Unique>()? {
                    values.push(value.0);
                }
                Ok(Unique(Value::Array(values)))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Unique, E> {
                Ok(Unique(s.into()))
            }
            fn visit_string<E: de::Error>(self, s: String) -> Result<Unique, E> {
                Ok(Unique(s.into()))
            }
            fn visit_bool<E: de::Error>(self, b: bool) -> Result<Unique, E> {
                Ok(Unique(b.into()))
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Unique, E> {
                Ok(Unique(n.into()))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Unique, E> {
                Ok(Unique(n.into()))
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<Unique, E> {
                Ok(Unique(n.into()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
        }
        d.deserialize_any(UniqueVisitor)
    }
}

#[derive(Default)]
struct ChatEvidence {
    response_id: Option<Fingerprint>,
    call_id: Option<Fingerprint>,
    saw_name: bool,
    tool_finish: bool,
    done: bool,
}

impl ChatEvidence {
    fn observe(&mut self, data: &Value, name: &str) -> Evidence {
        bind(&mut self.response_id, &data["id"])?;
        if !data["error"].is_null() {
            return Ok(());
        } // classified by StreamSession
        let choices = data["choices"].as_array().ok_or(ContractViolation)?;
        if choices.is_empty() {
            return Ok(());
        } // usage chunk
        require(choices.len() == 1 && !self.tool_finish)?;
        let choice = &choices[0];
        require(choice["index"].is_null() || index(&choice["index"])? == 0)?;
        let delta = &choice["delta"];
        require(
            whitespace(&delta["content"])
                && delta["refusal"].is_null()
                && delta["function_call"].is_null(),
        )?;
        if !delta["tool_calls"].is_null() {
            let calls = delta["tool_calls"].as_array().ok_or(ContractViolation)?;
            require(calls.len() <= 1)?;
            if let Some(call) = calls.first() {
                require(
                    index(&call["index"])? == 0
                        && (call["type"].is_null() || call["type"] == "function"),
                )?;
                bind(&mut self.call_id, &call["id"])?;
                if !call["function"]["name"].is_null() {
                    require(call["function"]["name"] == name)?;
                    self.saw_name = true;
                }
                require(
                    call["function"]["arguments"].is_null()
                        || call["function"]["arguments"].is_string(),
                )?;
            }
        }
        if !choice["finish_reason"].is_null() {
            complete(choice["finish_reason"] == "tool_calls")?;
            self.tool_finish = true;
        }
        Ok(())
    }
}

#[derive(Default)]
struct MessagesEvidence {
    started: bool,
    last: Option<u32>,
    open: Option<u32>,
    tool: Option<u32>,
    initial_input: bool,
    reason: bool,
    stopped: bool,
}

impl MessagesEvidence {
    fn observe(&mut self, event: &str, data: &Value, name: &str) -> Evidence {
        match event {
            "message_start" => {
                require(!self.started && self.last.is_none())?;
                self.started = true;
                require(
                    data["message"]["content"].is_null()
                        || data["message"]["content"]
                            .as_array()
                            .is_some_and(Vec::is_empty),
                )?;
            }
            "content_block_start" => {
                let i = index(&data["index"])?;
                require(
                    !self.reason && self.open.is_none() && self.last.is_none_or(|last| last < i),
                )?;
                self.last = Some(i);
                self.open = Some(i);
                let block = &data["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        require(
                            self.tool.is_none()
                                && block["name"] == name
                                && string(&block["id"]).is_ok(),
                        )?;
                        self.tool = Some(i);
                        let input = block["input"].as_object().ok_or(ContractViolation)?;
                        self.initial_input = !input.is_empty();
                    }
                    Some("thinking" | "redacted_thinking") => {}
                    Some("text") => require(whitespace(&block["text"]))?,
                    _ => return Err(ContractViolation),
                }
            }
            "content_block_delta" => {
                let i = index(&data["index"])?;
                require(self.open == Some(i))?;
                let d = &data["delta"];
                match d["type"].as_str() {
                    Some("input_json_delta") => require(
                        self.tool == Some(i)
                            && !self.initial_input
                            && d["partial_json"].is_string(),
                    )?,
                    Some("text_delta") => require(self.tool != Some(i) && whitespace(&d["text"]))?,
                    Some("thinking_delta" | "signature_delta") => require(self.tool != Some(i))?,
                    _ => return Err(ContractViolation),
                }
            }
            "content_block_stop" => {
                require(self.open.take() == Some(index(&data["index"])?))?;
            }
            "message_delta" if data["delta"]["stop_reason"] == "model_context_window_exceeded" => {}
            "message_delta" if !data["delta"]["stop_reason"].is_null() => {
                complete(
                    !self.reason
                        && self.open.is_none()
                        && data["delta"]["stop_reason"] == "tool_use",
                )?;
                self.reason = true;
            }
            "message_stop" => self.stopped = true,
            "message_delta" | "ping" | "error" => {}
            _ => return Err(ContractViolation),
        }
        Ok(())
    }
}

#[derive(Default)]
struct ResponsesEvidence {
    response_id: Option<Fingerprint>,
    last_added: Option<u32>,
    tool_bound_to_response: bool,
    item_id: Option<Fingerprint>,
    call_id: Option<Fingerprint>,
    tool: Option<u32>,
    args: Sha256,
    has_delta: bool,
    args_done: Option<Fingerprint>,
    item_done: bool,
    completed: bool,
}

impl ResponsesEvidence {
    fn item(&mut self, i: u32, item: &Value, name: &str, added: bool) -> Evidence {
        match item["type"].as_str() {
            Some("function_call") => {
                if added {
                    require(self.tool.is_none())?;
                    self.tool = Some(i);
                }
                require(self.tool == Some(i) && item["name"] == name)?;
                string(&item["id"])?;
                string(&item["call_id"])?;
                bind(&mut self.item_id, &item["id"])?;
                bind(&mut self.call_id, &item["call_id"])?;
                if added {
                    require(item["arguments"].is_null() || item["arguments"] == "")?;
                } else {
                    complete(self.args_done == Some(digest(string(&item["arguments"])?)))?;
                    require(item["status"].is_null() || item["status"] == "completed")?;
                }
            }
            Some("reasoning") => require(self.tool != Some(i))?,
            Some("message") => {
                require(self.tool != Some(i))?;
                let parts = item["content"].as_array().ok_or(ContractViolation)?;
                require(
                    parts
                        .iter()
                        .all(|p| p["type"] == "output_text" && whitespace(&p["text"])),
                )?;
            }
            _ => return Err(ContractViolation),
        }
        Ok(())
    }

    fn observe(&mut self, event: &str, data: &Value, name: &str) -> Evidence {
        bind(&mut self.response_id, &data["response_id"])?;
        bind(&mut self.response_id, &data["response"]["id"])?;
        match event {
            "response.output_item.added" | "response.output_item.done" => {
                let added = event == "response.output_item.added";
                let i = index(&data["output_index"])?;
                if added {
                    require(self.last_added.is_none_or(|prior| i > prior))?;
                    self.last_added = Some(i);
                } else {
                    require(self.last_added.is_some_and(|prior| i <= prior))?;
                }
                self.item(i, &data["item"], name, added)?;
                if data["item"]["type"] == "function_call" {
                    self.tool_bound_to_response |= self.response_id.is_some();
                    if !added {
                        require(!self.item_done)?;
                        self.item_done = true;
                    }
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                require(
                    self.tool == Some(index(&data["output_index"])?)
                        && self.item_id == Some(digest(string(&data["item_id"])?))
                        && self.args_done.is_none()
                        && (data["name"].is_null() || data["name"] == name)
                        && (data["call_id"].is_null()
                            || self.call_id == Some(digest(string(&data["call_id"])?))),
                )?;
                self.tool_bound_to_response |= self.response_id.is_some();
                if event.ends_with(".delta") {
                    self.args
                        .update(data["delta"].as_str().ok_or(ContractViolation)?.as_bytes());
                    self.has_delta = true;
                } else {
                    let finished = digest(string(&data["arguments"])?);
                    require(
                        !self.has_delta
                            || Fingerprint::from(self.args.clone().finalize()) == finished,
                    )?;
                    self.args_done = Some(finished);
                }
            }
            "response.completed" => {
                let r = &data["response"];
                complete(r["status"] == "completed" && self.item_done)?;
                require(
                    string(&r["id"]).is_ok()
                        && r["error"].is_null()
                        && r["incomplete_details"].is_null(),
                )?;
                // With no earlier response identity, the completed packet itself
                // must bind this response to the exact function item and call.
                complete(self.tool_bound_to_response || !r["output"].is_null())?;
                if !r["output"].is_null() {
                    let output = r["output"].as_array().ok_or(ContractViolation)?;
                    let target = self.tool.ok_or(ContractViolation)? as usize;
                    require(
                        output
                            .get(target)
                            .is_some_and(|item| item["type"] == "function_call"),
                    )?;
                    for (i, item) in output.iter().enumerate() {
                        self.item(
                            u32::try_from(i).map_err(|_| ContractViolation)?,
                            item,
                            name,
                            false,
                        )?;
                    }
                }
                self.completed = true;
            }
            "response.output_text.delta" => require(whitespace(&data["delta"]))?,
            "response.output_text.done" => require(whitespace(&data["text"]))?,
            "response.content_part.added" | "response.content_part.done" => {
                require(
                    data["part"]["type"] == "output_text" && whitespace(&data["part"]["text"]),
                )?;
            }
            "response.refusal.delta" | "response.refusal.done" => return Err(ContractViolation),
            // Provider failures and explicit context overflow are classified by the accumulator.
            "response.failed" | "error" | "response.incomplete" | "response.done" => {}
            "response.created" | "response.in_progress" | "response.queued" => {
                require(
                    data["response"]["output"].is_null()
                        || data["response"]["output"]
                            .as_array()
                            .is_some_and(Vec::is_empty),
                )?;
            }
            t if t.starts_with("response.reasoning_") => {}
            _ => return Err(ContractViolation),
        }
        Ok(())
    }
}

enum ProtocolEvidence {
    Chat(ChatEvidence),
    Messages(MessagesEvidence),
    Responses(ResponsesEvidence),
}

pub(crate) struct StructuredResponseGuard<'a> {
    name: &'a str,
    protocol: ProtocolEvidence,
}

impl<'a> StructuredResponseGuard<'a> {
    pub(crate) fn new(backend: ApiBackend, name: &'a str) -> Self {
        let protocol = match backend {
            ApiBackend::ChatCompletions => ProtocolEvidence::Chat(Default::default()),
            ApiBackend::Messages => ProtocolEvidence::Messages(Default::default()),
            ApiBackend::Responses => ProtocolEvidence::Responses(Default::default()),
        };
        Self { name, protocol }
    }

    pub(crate) fn observe(&mut self, event: &ParsedSseEvent) -> Evidence {
        if event.raw_data.trim() == "[DONE]" {
            if let ProtocolEvidence::Chat(chat) = &mut self.protocol {
                chat.done = true;
                return Ok(());
            }
            return Err(IncompleteTermination);
        }
        let Unique(data) = serde_json::from_str(&event.raw_data).map_err(|_| ContractViolation)?;
        require(data.is_object())?;
        let ty = data["type"].as_str();
        let kind = if event.event == "message" {
            ty.unwrap_or(&event.event)
        } else {
            require(ty.is_none_or(|t| t == event.event))?;
            &event.event
        };
        if (kind == "error"
            && matches!(self.protocol, ProtocolEvidence::Responses(_))
            && explicit_tool_rejection(&data))
            || explicit_tool_rejection(&data["error"])
            || explicit_tool_rejection(&data["response"]["error"])
        {
            return Err(StructuredResponseFailure::ExplicitUnsupported);
        }
        match &mut self.protocol {
            ProtocolEvidence::Chat(s) => s.observe(&data, self.name),
            ProtocolEvidence::Messages(s) => s.observe(kind, &data, self.name),
            ProtocolEvidence::Responses(s) => s.observe(kind, &data, self.name),
        }
    }

    pub(crate) fn finish(self) -> Evidence {
        match self.protocol {
            ProtocolEvidence::Chat(s) => {
                complete(s.tool_finish && s.done)?;
                require(s.call_id.is_some() && s.saw_name)
            }
            ProtocolEvidence::Messages(s) => {
                complete(s.reason && s.stopped && s.open.is_none())?;
                require(s.tool.is_some())
            }
            ProtocolEvidence::Responses(s) => {
                complete(s.completed && s.item_done && s.args_done.is_some())
            }
        }
    }
}
