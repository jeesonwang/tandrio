//! Observation and completeness checks for the method executor.
//!
//! This module validates captures; it does not execute ACP methods. In particular,
//! a valid ledger does not establish a notification effect/IO barrier, and case
//! registration never promotes fixture booleans to execution evidence.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use agent_client_protocol::{JsonRpcMessage, RawJsonRpcMessage};
use agent_client_protocol_schema::{v1, v2};
use serde_json::{json, Value};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct MethodKey {
    pub version: u32,
    pub side: String,
    pub method: String,
    pub message: String,
}

impl MethodKey {
    pub fn new(version: u32, side: &str, method: &str, message: &str) -> Self {
        Self {
            version,
            side: side.to_owned(),
            method: method.to_owned(),
            message: message.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegistryError {
    InvalidManifest(&'static str),
    InvalidSdkRegistry,
    UnclassifiedSdkMethod {
        version: u32,
        side: String,
        method: String,
    },
    Mismatch {
        missing: Vec<MethodKey>,
        unexpected: Vec<MethodKey>,
        duplicates: Vec<MethodKey>,
    },
}

pub struct LockedMethodSet;

impl LockedMethodSet {
    pub fn keys(&self) -> Result<BTreeSet<MethodKey>, RegistryError> {
        let registries = [
            (1, "agent", json!(v1::AGENT_METHOD_NAMES)),
            (1, "client", json!(v1::CLIENT_METHOD_NAMES)),
            (1, "both", json!(v1::PROTOCOL_LEVEL_METHOD_NAMES)),
            (2, "agent", json!(v2::AGENT_METHOD_NAMES)),
            (2, "client", json!(v2::CLIENT_METHOD_NAMES)),
            (2, "both", json!(v2::PROTOCOL_LEVEL_METHOD_NAMES)),
        ];
        let mut keys = BTreeSet::new();
        for (version, side, registry) in registries {
            let methods = registry
                .as_object()
                .ok_or(RegistryError::InvalidSdkRegistry)?;
            for method in methods.values() {
                let method = method.as_str().ok_or(RegistryError::InvalidSdkRegistry)?;
                let (request, notification) = sdk_message_kinds(version, side, method);
                let message = match (request, notification) {
                    (true, false) => "request",
                    (false, true) => "notification",
                    _ => {
                        return Err(RegistryError::UnclassifiedSdkMethod {
                            version,
                            side: side.to_owned(),
                            method: method.to_owned(),
                        });
                    }
                };
                keys.insert(MethodKey::new(version, side, method, message));
            }
        }
        // These are deliberately local declarations, outside official registries.
        for version in [1, 2] {
            for method in ["_tandrio/queue", "_tandrio/steer", "_tandrio/tasks/kill"] {
                keys.insert(MethodKey::new(version, "agent", method, "request"));
            }
        }
        keys.insert(MethodKey::new(1, "agent", "session/set_model", "request"));
        Ok(keys)
    }

    pub fn check_manifest(&self, manifest: &Value) -> Result<(), RegistryError> {
        let expected = self.keys()?;
        let entries = manifest_keys(manifest)?;
        let mut actual = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for entry in entries {
            if !actual.insert(entry.clone()) {
                duplicates.insert(entry);
            }
        }
        let missing = expected.difference(&actual).cloned().collect::<Vec<_>>();
        let unexpected = actual.difference(&expected).cloned().collect::<Vec<_>>();
        if missing.is_empty() && unexpected.is_empty() && duplicates.is_empty() {
            Ok(())
        } else {
            Err(RegistryError::Mismatch {
                missing,
                unexpected,
                duplicates: duplicates.into_iter().collect(),
            })
        }
    }
}

/// Enum-level matches_method accepts every name for extension routing. Use actual
/// typed parsing instead: bad parameters still identify a known method; -32601
/// identifies the wrong request/notification enum. No name-based kind fallback.
fn recognizes<M: JsonRpcMessage>(method: &str) -> bool {
    match M::parse_message(method, &json!({})) {
        Ok(_) => true,
        Err(error) => error.code != v1::ErrorCode::MethodNotFound,
    }
}

fn sdk_message_kinds(version: u32, side: &str, method: &str) -> (bool, bool) {
    match (version, side) {
        (1, "agent") => (
            recognizes::<v1::ClientRequest>(method),
            recognizes::<v1::ClientNotification>(method),
        ),
        (1, "client") => (
            recognizes::<v1::AgentRequest>(method),
            recognizes::<v1::AgentNotification>(method),
        ),
        (1, "both") => (false, recognizes::<v1::ProtocolLevelNotification>(method)),
        (2, "agent") => (
            recognizes::<v2::ClientRequest>(method),
            recognizes::<v2::ClientNotification>(method),
        ),
        (2, "client") => (
            recognizes::<v2::AgentRequest>(method),
            recognizes::<v2::AgentNotification>(method),
        ),
        (2, "both") => (false, recognizes::<v2::ProtocolLevelNotification>(method)),
        _ => (false, false),
    }
}

fn manifest_keys(manifest: &Value) -> Result<Vec<MethodKey>, RegistryError> {
    let rows = manifest
        .get("methods")
        .and_then(Value::as_array)
        .ok_or(RegistryError::InvalidManifest("methods must be an array"))?;
    rows.iter()
        .map(|row| {
            let version = row
                .get("version")
                .and_then(Value::as_u64)
                .and_then(|version| u32::try_from(version).ok())
                .ok_or(RegistryError::InvalidManifest("invalid version"))?;
            let side = row
                .get("side")
                .and_then(Value::as_str)
                .filter(|side| matches!(*side, "agent" | "client" | "both"))
                .ok_or(RegistryError::InvalidManifest("invalid side"))?;
            let method = row
                .get("method")
                .and_then(Value::as_str)
                .filter(|method| !method.is_empty())
                .ok_or(RegistryError::InvalidManifest("invalid method"))?;
            let message = row
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| matches!(*message, "request" | "notification"))
                .ok_or(RegistryError::InvalidManifest("invalid message kind"))?;
            Ok(MethodKey::new(version, side, method, message))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Direction {
    ClientToAgent,
    AgentToClient,
}

impl Direction {
    fn reverse(self) -> Self {
        match self {
            Self::ClientToAgent => Self::AgentToClient,
            Self::AgentToClient => Self::ClientToAgent,
        }
    }
}

/// Match the locked schema: strings, i64 numbers, and null are request IDs.
/// Only an absent id identifies a notification. Automatic null errors require
/// their own recorded malformed-input provenance, not notification ownership.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RpcId {
    String(String),
    Number(i64),
    Null,
}

fn rpc_id(value: &Value) -> Option<RpcId> {
    match serde_json::from_value::<v1::RequestId>(value.clone()).ok()? {
        v1::RequestId::Null => Some(RpcId::Null),
        v1::RequestId::Number(value) => Some(RpcId::Number(value)),
        v1::RequestId::Str(value) => Some(RpcId::String(value)),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvelopeFault {
    EmptyBatch,
    NestedBatch,
    MixedRequestResponse,
    BothResultAndError,
    InvalidRequestId,
    InvalidResponseId,
    InvalidShape,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LedgerError {
    UnsolicitedResponse {
        direction: Direction,
        id: RpcId,
    },
    DuplicateRequest {
        direction: Direction,
        id: RpcId,
    },
    DuplicateResponse {
        direction: Direction,
        id: RpcId,
    },
    UnansweredRequest {
        direction: Direction,
        id: RpcId,
    },
    UnansweredAutomaticError {
        direction: Direction,
        source: FramePosition,
        code: i32,
    },
    InvalidEnvelope {
        at: usize,
        fault: EnvelopeFault,
    },
    AutomaticErrorMismatch {
        source: FramePosition,
        response: FramePosition,
        expected_code: i32,
        actual_code: i32,
    },
    AmbiguousNullResponse {
        direction: Direction,
    },
    AmbiguousAutomaticSources {
        direction: Direction,
        response: FramePosition,
        sources: Vec<FramePosition>,
    },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FramePosition {
    pub frame: usize,
    pub entry: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutomaticErrorMatch {
    pub source: FramePosition,
    pub response: FramePosition,
    pub code: i32,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LedgerSummary {
    pub requests: usize,
    pub responses: usize,
    pub notifications: usize,
    pub automatic_errors: Vec<AutomaticErrorMatch>,
}

#[derive(Clone)]
enum Capture {
    Parsed(Value),
    Raw(Vec<u8>),
}

#[derive(Clone, Default)]
pub struct RpcLedger {
    frames: Vec<(Direction, Capture)>,
}

impl RpcLedger {
    pub fn prefix_is_settled(&self, sent: usize, received: usize) -> bool {
        fn contains_notification(value: &Value) -> bool {
            if let Some(batch) = value.as_array() {
                return batch.iter().any(contains_notification);
            }
            let Some(object) = value.as_object() else {
                return true;
            };
            object.contains_key("method") && !object.contains_key("id")
        }
        let mut prefix = Self::default();
        let (mut sent_seen, mut received_seen) = (0, 0);
        for (direction, capture) in &self.frames {
            let include = match direction {
                Direction::ClientToAgent if sent_seen < sent => {
                    sent_seen += 1;
                    true
                }
                Direction::AgentToClient if received_seen < received => {
                    received_seen += 1;
                    true
                }
                _ => false,
            };
            if include {
                if *direction == Direction::ClientToAgent {
                    let unacknowledged = match capture {
                        Capture::Parsed(value) => contains_notification(value),
                        Capture::Raw(bytes) => serde_json::from_slice::<Value>(bytes)
                            .map_or(true, |value| contains_notification(&value)),
                    };
                    if unacknowledged {
                        return false;
                    }
                }
                match capture {
                    Capture::Parsed(value) => prefix.observe(*direction, value.clone()),
                    Capture::Raw(bytes) => prefix.observe_raw(*direction, bytes),
                }
            }
        }
        sent_seen == sent && received_seen == received && prefix.validate().is_ok()
    }

    /// Record the actual direction and raw parsed frame, including whole batches.
    /// Contract tests supply parser inputs; production scenarios must capture IO.
    pub fn observe(&mut self, direction: Direction, frame: Value) {
        self.frames.push((direction, Capture::Parsed(frame)));
    }

    /// Record raw input actually sent to the peer, including deliberately
    /// malformed JSON/envelopes. Only these sources may explain automatic
    /// null-ID parse/invalid-request errors. Multiple unresolved sources are
    /// ambiguous; wire order and error codes do not establish their ownership.
    pub fn observe_raw(&mut self, direction: Direction, raw: &[u8]) {
        self.frames.push((direction, Capture::Raw(raw.to_vec())));
    }

    /// Validates a finite capture. This alone cannot prove a production
    /// notification's effects or its IO/close barrier.
    pub fn validate(&self) -> Result<LedgerSummary, LedgerError> {
        let mut state = LedgerState::default();
        for (frame, (direction, capture)) in self.frames.iter().enumerate() {
            let position = FramePosition { frame, entry: None };
            match capture {
                Capture::Parsed(value) => state.frame(*direction, value, position, false)?,
                Capture::Raw(raw) => match serde_json::from_slice::<Value>(raw) {
                    Ok(value) => state.frame(*direction, &value, position, true)?,
                    Err(_) => state.automatic_source(*direction, position, -32700),
                },
            }
        }
        state.finish()
    }
}

struct AutomaticSource {
    position: FramePosition,
    code: i32,
}

#[derive(Default)]
struct LedgerState {
    pending: BTreeMap<(Direction, RpcId), FramePosition>,
    completed: BTreeSet<(Direction, RpcId)>,
    automatic: BTreeMap<Direction, VecDeque<AutomaticSource>>,
    summary: LedgerSummary,
}

impl LedgerState {
    fn automatic_source(&mut self, direction: Direction, position: FramePosition, code: i32) {
        self.automatic
            .entry(direction)
            .or_default()
            .push_back(AutomaticSource { position, code });
    }

    fn frame(
        &mut self,
        direction: Direction,
        value: &Value,
        position: FramePosition,
        raw_input: bool,
    ) -> Result<(), LedgerError> {
        if let Some(entries) = value.as_array() {
            if entries.is_empty() {
                return self.malformed(
                    direction,
                    value,
                    position,
                    raw_input,
                    EnvelopeFault::EmptyBatch,
                );
            }
            for (entry, value) in entries.iter().enumerate() {
                let position = FramePosition {
                    frame: position.frame,
                    entry: Some(entry),
                };
                if value.is_array() {
                    self.malformed(
                        direction,
                        value,
                        position,
                        raw_input,
                        EnvelopeFault::NestedBatch,
                    )?;
                } else {
                    self.message(direction, value, position, raw_input)?;
                }
            }
            Ok(())
        } else {
            self.message(direction, value, position, raw_input)
        }
    }

    fn malformed(
        &mut self,
        direction: Direction,
        value: &Value,
        position: FramePosition,
        raw_input: bool,
        fault: EnvelopeFault,
    ) -> Result<(), LedgerError> {
        if !raw_input {
            return Err(LedgerError::InvalidEnvelope {
                at: position.frame,
                fault,
            });
        }
        // Mirrors vendor is_response_only_shape: malformed responses do not
        // themselves solicit an automatic response. They never create credit.
        let response_only = value.as_object().is_some_and(|object| {
            !object.contains_key("method")
                && (object.contains_key("result") || object.contains_key("error"))
        });
        if !response_only {
            self.automatic_source(direction, position, -32600);
        }
        Ok(())
    }

    fn message(
        &mut self,
        direction: Direction,
        value: &Value,
        position: FramePosition,
        raw_input: bool,
    ) -> Result<(), LedgerError> {
        let fault = envelope_fault(value);
        if let Some(fault) = fault {
            return self.malformed(direction, value, position, raw_input, fault);
        }
        // Use the locked SDK deserializer for version, params and error shape.
        let decoded = serde_json::from_value::<RawJsonRpcMessage>(value.clone());
        let decoded = match decoded {
            Ok(decoded) => decoded,
            Err(_) => {
                return self.malformed(
                    direction,
                    value,
                    position,
                    raw_input,
                    EnvelopeFault::InvalidShape,
                );
            }
        };
        match decoded {
            RawJsonRpcMessage::Request(_) => {
                let id = rpc_id(&value["id"]).expect("SDK-validated request ID");
                let key = (direction, id.clone());
                if self.pending.contains_key(&key) {
                    return Err(LedgerError::DuplicateRequest { direction, id });
                }
                self.completed.remove(&key);
                self.pending.insert(key, position);
                self.summary.requests += 1;
            }
            RawJsonRpcMessage::Notification(_) => self.summary.notifications += 1,
            RawJsonRpcMessage::Response(_) => {
                let id = rpc_id(&value["id"]).expect("SDK-validated response ID");
                let code = value
                    .get("error")
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_i64)
                    .and_then(|code| i32::try_from(code).ok());
                self.response(direction, id, code, position)?;
            }
        }
        Ok(())
    }

    fn response(
        &mut self,
        direction: Direction,
        id: RpcId,
        code: Option<i32>,
        position: FramePosition,
    ) -> Result<(), LedgerError> {
        let request_direction = direction.reverse();
        let key = (request_direction, id.clone());
        let automatic_code = self
            .automatic
            .get(&request_direction)
            .and_then(|sources| sources.front())
            .map(|source| source.code);
        let pending = self.pending.contains_key(&key);
        // Any null error can belong to either owner, even when its code is
        // wrong for the recorded automatic source. Codes do not prove ownership.
        // A result is unambiguous because an automatic error cannot produce it.
        if id == RpcId::Null && pending && automatic_code.is_some() && code.is_some() {
            return Err(LedgerError::AmbiguousNullResponse { direction });
        }
        if id == RpcId::Null && code.is_some() {
            if let Some(sources) = self.automatic.get(&request_direction) {
                if sources.len() > 1 {
                    // Queue order is diagnostic only. A generic wire capture
                    // carries no SDK slot identity or source-order barrier.
                    return Err(LedgerError::AmbiguousAutomaticSources {
                        direction,
                        response: position,
                        sources: sources.iter().map(|source| source.position).collect(),
                    });
                }
            }
        }
        if self.pending.remove(&key).is_some() {
            self.completed.insert(key);
        } else if let (RpcId::Null, Some(_), Some(actual_code)) = (&id, automatic_code, code) {
            let source = self
                .automatic
                .get_mut(&request_direction)
                .and_then(VecDeque::pop_front)
                .expect("observed automatic source");
            if actual_code != source.code {
                return Err(LedgerError::AutomaticErrorMismatch {
                    source: source.position,
                    response: position,
                    expected_code: source.code,
                    actual_code,
                });
            }
            self.summary.automatic_errors.push(AutomaticErrorMatch {
                source: source.position,
                response: position,
                code: actual_code,
            });
        } else if self.completed.contains(&key) {
            return Err(LedgerError::DuplicateResponse { direction, id });
        } else {
            return Err(LedgerError::UnsolicitedResponse { direction, id });
        }
        self.summary.responses += 1;
        Ok(())
    }

    fn finish(self) -> Result<LedgerSummary, LedgerError> {
        if let Some(((direction, id), _)) =
            self.pending.iter().min_by_key(|(_, position)| **position)
        {
            return Err(LedgerError::UnansweredRequest {
                direction: *direction,
                id: id.clone(),
            });
        }
        if let Some((direction, source)) = self
            .automatic
            .iter()
            .filter_map(|(direction, sources)| sources.front().map(|source| (*direction, source)))
            .min_by_key(|(_, source)| source.position)
        {
            return Err(LedgerError::UnansweredAutomaticError {
                direction,
                source: source.position,
                code: source.code,
            });
        }
        Ok(self.summary)
    }
}

fn envelope_fault(value: &Value) -> Option<EnvelopeFault> {
    let object = value.as_object()?;
    let has_method = object.contains_key("method");
    let has_id = object.contains_key("id");
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");
    if has_method && (has_result || has_error) {
        Some(EnvelopeFault::MixedRequestResponse)
    } else if has_result && has_error {
        Some(EnvelopeFault::BothResultAndError)
    } else if has_id && rpc_id(&object["id"]).is_none() {
        Some(if has_method {
            EnvelopeFault::InvalidRequestId
        } else {
            EnvelopeFault::InvalidResponseId
        })
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Dimension {
    Success,
    InvalidParams,
    IllegalState,
    UnknownResource,
    Cancel,
    Capability,
    Security,
    ZeroResponse,
}

impl Dimension {
    fn unresolved() -> Vec<Self> {
        vec![
            Self::Success,
            Self::InvalidParams,
            Self::IllegalState,
            Self::UnknownResource,
            Self::Cancel,
            Self::Capability,
            Self::Security,
            Self::ZeroResponse,
        ]
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CoverageError {
    EvidenceForUnregisteredMethod(MethodKey),
    UnnegotiatedProtocol(MethodKey),
    PromptCancelPairRequired,
    PromptCancelPairIncomplete,
    PromptCancelPairAlreadyRecorded,
    PromptCancelPairInvalidId,
    PromptCancelPairSharedConnection,
    PromptCancelPairInvalidReceipt,
    InvalidManifest(RegistryError),
    DuplicateDeclaredMethod(MethodKey),
    MissingRegisteredMethods(Vec<MethodKey>),
    UndeclaredRegisteredMethod(MethodKey),
    MissingDimensions {
        method: MethodKey,
        dimensions: Vec<Dimension>,
    },
}

pub struct ExecutionCoverage {
    manifest: Value,
    registered: BTreeSet<MethodKey>,
    evidence: BTreeMap<(MethodKey, Dimension), Vec<DimensionEvidence>>,
}

impl ExecutionCoverage {
    /// Only declaration metadata belongs here, never success/cancel/etc flags.
    pub fn from_manifest(manifest: &Value) -> Self {
        Self {
            manifest: manifest.clone(),
            registered: BTreeSet::new(),
            evidence: BTreeMap::new(),
        }
    }

    /// Registration names a case the runner must execute. It supplies no evidence.
    pub fn register(&mut self, method: MethodKey) {
        self.registered.insert(method);
    }

    pub fn validate(&self) -> Result<(), CoverageError> {
        let entries = manifest_keys(&self.manifest).map_err(CoverageError::InvalidManifest)?;
        let mut declared = BTreeSet::new();
        for entry in entries {
            if !declared.insert(entry.clone()) {
                return Err(CoverageError::DuplicateDeclaredMethod(entry));
            }
        }
        if let Some(unexpected) = self.registered.difference(&declared).next() {
            return Err(CoverageError::UndeclaredRegisteredMethod(
                unexpected.clone(),
            ));
        }
        let missing = declared
            .difference(&self.registered)
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(CoverageError::MissingRegisteredMethods(missing));
        }
        for method in declared {
            let dimensions = Dimension::unresolved()
                .into_iter()
                .filter(|dimension| !self.has_dimension(&method, *dimension))
                .collect::<Vec<_>>();
            if !dimensions.is_empty() {
                return Err(CoverageError::MissingDimensions { method, dimensions });
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseExpectation {
    Success,
    Error(i32),
}

#[derive(Clone, Debug, PartialEq)]
struct NegotiatedState {
    generation: u64,
    capabilities: Value,
    reverse: usize,
    prompt_leases: usize,
}

impl NegotiatedState {
    fn capture(gateway: &acp::Gateway) -> Self {
        Self {
            generation: gateway.generation(),
            capabilities: gateway.observed_capabilities(),
            reverse: gateway.pending_reverse_requests(),
            prompt_leases: gateway.pending_prompt_leases(),
        }
    }
}

/// Captured from the actual gateway and its isolated history directory. Private
/// fields prevent a caller from supplying "effects_passed" as evidence.
#[derive(Clone, Debug, PartialEq)]
pub struct LifecycleSnapshot {
    connection: acp::ConnectionId,
    sent_frames: usize,
    received_frames: usize,
    sessions: usize,
    targets: BTreeMap<String, Option<String>>,
    histories: BTreeMap<std::path::PathBuf, Vec<Value>>,
    history_scope_empty: bool,
    negotiated: NegotiatedState,
}

impl LifecycleSnapshot {
    pub fn capture(
        rig: &crate::common::runtime::AcpTestRig,
        targets: &[String],
    ) -> std::io::Result<Self> {
        let root = rig
            .startup_history_root()
            .ok_or_else(|| std::io::Error::other("history root is not bound to the rig factory"))?;
        Self::capture_bound_root(rig, targets, root)
    }

    fn capture_bound_root(
        rig: &crate::common::runtime::AcpTestRig,
        targets: &[String],
        root: &std::path::Path,
    ) -> std::io::Result<Self> {
        let gateway = rig.gateway();
        let sent_frames = rig.sent_frame_count();
        let received_frames = rig.trace().frames.len();
        let lifecycle = gateway.lifecycle();
        let targets = targets
            .iter()
            .map(|id| {
                let native = lifecycle.session(id).map(|cell| cell.handle().session_id());
                (id.clone(), native)
            })
            .collect();
        let mut histories = BTreeMap::new();
        let directories = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    connection: gateway.connection_id(),
                    sent_frames,
                    received_frames,
                    sessions: lifecycle.session_count(),
                    targets,
                    histories,
                    history_scope_empty: true,
                    negotiated: NegotiatedState::capture(&gateway),
                });
            }
            Err(error) => return Err(error),
        };
        let mut history_scope_empty = true;
        for directory in directories {
            let directory = directory?;
            history_scope_empty = false;
            if !directory.file_type()?.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(directory.path())? {
                let entry = entry?;
                if entry.path().extension().and_then(|ext| ext.to_str()) != Some("jsonl")
                    || !entry.file_type()?.is_file()
                {
                    continue;
                }
                let text = std::fs::read_to_string(entry.path())?;
                let rows = text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(serde_json::from_str::<Value>)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                if rows.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "empty live history",
                    ));
                }
                histories.insert(entry.path(), rows);
            }
        }
        Ok(Self {
            connection: gateway.connection_id(),
            sent_frames,
            received_frames,
            sessions: lifecycle.session_count(),
            targets,
            histories,
            history_scope_empty,
            negotiated: NegotiatedState::capture(&gateway),
        })
    }

    fn native(&self, id: &str) -> Option<&str> {
        self.targets.get(id).and_then(Option::as_deref)
    }

    pub fn absent_session(&self, id: &str) -> bool {
        self.targets.get(id) == Some(&None)
    }

    pub fn absent_resource(&self, method: &str, id: &str) -> bool {
        if !self.absent_session(id) {
            return false;
        }
        match method {
            // These can resolve a closed session from disk. Without a bound
            // catalog-to-id proof, only an empty history scope proves absence.
            "session/resume" | "session/load" | "session/fork" | "session/delete" => {
                self.history_scope_empty
            }
            "session/close"
            | "session/set_config_option"
            | "session/set_mode"
            | "session/set_model" => true,
            _ => false,
        }
    }

    pub fn same_state(&self, other: &Self) -> bool {
        self.connection == other.connection
            && self.sessions == other.sessions
            && self.targets == other.targets
            && self.histories == other.histories
            && self.history_scope_empty == other.history_scope_empty
    }

    fn history_for(&self, native: &str) -> Option<&std::path::PathBuf> {
        self.histories
            .keys()
            .find(|path| path.file_stem().and_then(|stem| stem.to_str()) == Some(native))
    }
}

#[derive(Clone, Debug)]
pub enum LifecycleEffect {
    Unchanged,
    Created {
        session_id: String,
    },
    Closed {
        session_id: String,
    },
    Resumed {
        session_id: String,
    },
    Deleted {
        session_id: String,
    },
    RouteChanged {
        session_id: String,
        provider: String,
        model: String,
        thinking: Option<protocol::ThinkingLevel>,
    },
}

impl LifecycleEffect {
    fn verify(&self, before: &LifecycleSnapshot, after: &LifecycleSnapshot) -> bool {
        match self {
            Self::Unchanged => before.same_state(after),
            Self::Created { session_id } => {
                let Some(native) = after.native(session_id) else {
                    return false;
                };
                let Some(path) = after.history_for(native) else {
                    return false;
                };
                before.native(session_id).is_none()
                    && after.sessions == before.sessions + 1
                    && after.histories.len() == before.histories.len() + 1
                    && !before.histories.contains_key(path)
                    && before
                        .histories
                        .iter()
                        .all(|(path, rows)| after.histories.get(path) == Some(rows))
            }
            Self::Closed { session_id } => {
                before.native(session_id).is_some()
                    && after.native(session_id).is_none()
                    && before.sessions == after.sessions + 1
                    && before.histories == after.histories
            }
            Self::Resumed { session_id } => {
                let Some(native) = after.native(session_id) else {
                    return false;
                };
                before.native(session_id).is_none()
                    && before.history_for(native).is_some()
                    && after.sessions == before.sessions + 1
                    && before.histories.len() == after.histories.len()
                    && before.histories.iter().all(|(path, rows)| {
                        after
                            .histories
                            .get(path)
                            .is_some_and(|after| after.starts_with(rows))
                    })
            }
            Self::Deleted { session_id } => {
                let Some(native) = before.native(session_id) else {
                    return false;
                };
                let Some(path) = before.history_for(native) else {
                    return false;
                };
                after.native(session_id).is_none()
                    && before.sessions == after.sessions + 1
                    && before.histories.len() == after.histories.len() + 1
                    && !after.histories.contains_key(path)
                    && after
                        .histories
                        .iter()
                        .all(|(path, rows)| before.histories.get(path) == Some(rows))
            }
            Self::RouteChanged {
                session_id,
                provider,
                model,
                thinking,
            } => {
                let Some(native) = before.native(session_id) else {
                    return false;
                };
                let Some(path) = before.history_for(native) else {
                    return false;
                };
                let Some(old_rows) = before.histories.get(path) else {
                    return false;
                };
                let Some(new_rows) = after.histories.get(path) else {
                    return false;
                };
                before.sessions == after.sessions
                    && before.targets == after.targets
                    && before.history_scope_empty == after.history_scope_empty
                    && before.histories.len() == after.histories.len()
                    && latest_appended_route_matches(old_rows, new_rows, provider, model, *thinking)
                    && before.histories.iter().all(|(other, rows)| {
                        other == path || after.histories.get(other) == Some(rows)
                    })
            }
        }
    }
}

pub fn latest_appended_route_matches(
    old: &[Value],
    new: &[Value],
    provider: &str,
    model: &str,
    thinking: Option<protocol::ThinkingLevel>,
) -> bool {
    // This fixture starts with a route and therefore uses the current route
    // journal format. Reject other headers rather than guessing loader support.
    if old.first() != Some(&json!({"schema_version":3})) || !new.starts_with(old) {
        return false;
    }
    let Some(last_route) = new[old.len()..]
        .iter()
        .rev()
        .find(|row| row["type"] == "route")
    else {
        return false;
    };
    matches!(
        serde_json::from_value::<protocol::ConversationItem>(last_route.clone()),
        Ok(protocol::ConversationItem::Route(route))
            if route.provider == provider && route.model == model && route.thinking == thinking
    )
}

pub fn legacy_extension_negotiated(sent: &[Value], received: &[Value]) -> bool {
    if negotiated_protocol(sent, received) != Some(1) {
        return false;
    }
    let client = &sent[0]["params"]["clientCapabilities"]["_meta"]["tandrio"];
    let Some(response) = received
        .iter()
        .find(|frame| frame.get("id") == sent[0].get("id") && frame.get("result").is_some())
    else {
        return false;
    };
    let agent = &response["result"]["agentCapabilities"]["_meta"]["tandrio"];
    client["version"] == 1
        && client["legacyModelSelection"].is_object()
        && agent["version"] == 1
        && agent["legacyModelSelection"].is_object()
}

pub fn legacy_models_match_route(
    metadata: &Value,
    selected_id: &str,
    current_provider: &str,
    current_model: &str,
) -> bool {
    use base64::Engine;

    if metadata["version"].as_u64() != Some(1) {
        return false;
    }
    let Ok(state) = serde_json::from_value::<acp::LegacyModelState>(metadata["models"].clone())
    else {
        return false;
    };
    let current = state.current_model_id.as_str();
    let decoded = current
        .strip_prefix("nb1:")
        .and_then(|encoded| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(encoded)
                .ok()
        })
        .and_then(|bytes| serde_json::from_slice::<(String, String)>(&bytes).ok());
    decoded
        .as_ref()
        .is_some_and(|(provider, model)| provider == current_provider && model == current_model)
        && current != selected_id
        && state
            .available_models
            .iter()
            .filter(|item| item.model_id == current)
            .count()
            == 1
        && state
            .available_models
            .iter()
            .filter(|item| item.model_id == selected_id)
            .count()
            == 1
}

pub struct RequestCase {
    pub case_id: String,
    pub method: MethodKey,
    pub dimension: Dimension,
    pub id: RpcId,
    pub expectation: ResponseExpectation,
    pub before: LifecycleSnapshot,
    pub after: LifecycleSnapshot,
    pub effect: LifecycleEffect,
}

#[derive(Clone, Debug)]
pub struct ConfigModeSnapshot {
    lifecycle: LifecycleSnapshot,
    session_id: String,
    config: shell::CommittedConfig,
    sidecar: Option<Vec<u8>>,
}

fn read_config_sidecar(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(serde::Deserialize)]
struct ConfigSidecarProof {
    mode: shell::PermissionMode,
    compact_threshold: u8,
}

fn sidecar_matches_config(snapshot: &ConfigModeSnapshot) -> bool {
    let Some(stored) = snapshot
        .sidecar
        .as_ref()
        .and_then(|bytes| serde_json::from_slice::<ConfigSidecarProof>(bytes).ok())
    else {
        return false;
    };
    stored.mode == snapshot.config.mode
        && stored.compact_threshold == snapshot.config.compact_threshold
}

fn same_route(a: &shell::RouteSnapshot, b: &shell::RouteSnapshot) -> bool {
    a.route_name == b.route_name
        && a.model_id == b.model_id
        && a.endpoint == b.endpoint
        && a.reasoning == b.reasoning
        && a.startup_thinking == b.startup_thinking
        && a.thinking_map == b.thinking_map
}

fn same_config_except_mode_and_revision(
    a: &shell::CommittedConfig,
    b: &shell::CommittedConfig,
) -> bool {
    a.active_turn == b.active_turn
        && same_route(&a.route, &b.route)
        && a.routes.len() == b.routes.len()
        && a.routes
            .iter()
            .zip(&b.routes)
            .all(|(left, right)| same_route(left, right))
        && a.effort == b.effort
        && a.context_window == b.context_window
        && a.max_output == b.max_output
        && a.compact_threshold == b.compact_threshold
        && a.unavailable_providers == b.unavailable_providers
}

impl ConfigModeSnapshot {
    pub async fn capture(
        rig: &crate::common::runtime::AcpTestRig,
        session_id: &str,
    ) -> std::io::Result<Self> {
        Self::capture_targets(rig, session_id, vec![session_id.to_owned()]).await
    }

    pub async fn capture_with_missing(
        rig: &crate::common::runtime::AcpTestRig,
        session_id: &str,
        missing: &str,
    ) -> std::io::Result<Self> {
        if session_id == missing {
            return Err(std::io::Error::other("missing session equals live session"));
        }
        let snapshot = Self::capture_targets(
            rig,
            session_id,
            vec![session_id.to_owned(), missing.to_owned()],
        )
        .await?;
        if snapshot.lifecycle.targets.get(missing) != Some(&None) {
            return Err(std::io::Error::other("requested session is not absent"));
        }
        Ok(snapshot)
    }

    async fn capture_targets(
        rig: &crate::common::runtime::AcpTestRig,
        session_id: &str,
        targets: Vec<String>,
    ) -> std::io::Result<Self> {
        let lifecycle = LifecycleSnapshot::capture(rig, &targets)?;
        let cell = rig
            .gateway()
            .lifecycle()
            .session(session_id)
            .ok_or_else(|| std::io::Error::other("session is not live"))?;
        let sidecar_path = cell.handle().session_path().with_extension("config.json");
        let sidecar = read_config_sidecar(&sidecar_path)?;
        let config = cell
            .handle()
            .config_snapshot()
            .await
            .map_err(std::io::Error::other)?;
        if lifecycle != LifecycleSnapshot::capture(rig, &targets)?
            || sidecar != read_config_sidecar(&sidecar_path)?
        {
            return Err(std::io::Error::other(
                "state changed while capturing config",
            ));
        }
        Ok(Self {
            lifecycle,
            session_id: session_id.to_owned(),
            config,
            sidecar,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConfigMethod {
    ConfigOption,
    LegacyMode,
    LegacyModel,
}

impl ConfigMethod {
    fn key(self, version: u32) -> Result<MethodKey, EvidenceError> {
        let method = match (self, version) {
            (Self::ConfigOption, 1 | 2) => "session/set_config_option",
            (Self::LegacyMode, 1) => "session/set_mode",
            (Self::LegacyModel, 1) => "session/set_model",
            _ => return Err(EvidenceError::UnsupportedEffectProof),
        };
        Ok(MethodKey::new(version, "agent", method, "request"))
    }
}

pub struct ConfigModeCase {
    pub method: ConfigMethod,
    pub case_id: String,
    pub id: RpcId,
    pub before: ConfigModeSnapshot,
    pub after: ConfigModeSnapshot,
}

pub struct ConfigInvalidCase {
    pub method: ConfigMethod,
    pub case_id: String,
    pub id: RpcId,
    pub before: ConfigModeSnapshot,
    pub after: ConfigModeSnapshot,
}

pub struct ConfigUnknownCase {
    pub method: ConfigMethod,
    pub case_id: String,
    pub id: RpcId,
    pub missing_session: String,
    pub before: ConfigModeSnapshot,
    pub after: ConfigModeSnapshot,
    pub model_control: Option<Observed>,
}

#[derive(Clone, Copy, Debug)]
pub enum LegacyRejectKind {
    Missing,
    WrongVersion,
    NonObject,
    RawModel,
}

#[derive(Clone, Debug)]
pub struct LegacyRejectCase {
    pub kind: LegacyRejectKind,
    pub id: RpcId,
    pub open_id: RpcId,
    pub before: ConfigModeSnapshot,
    pub after: ConfigModeSnapshot,
}

pub struct ConfigModelCase {
    pub case_id: String,
    pub id: RpcId,
    pub open_id: RpcId,
    pub before: ConfigModeSnapshot,
    pub after: ConfigModeSnapshot,
}

/// Captured from the rig itself so a startup case cannot substitute a later
/// snapshot for the state before its first client frame.
#[derive(Clone, Debug)]
pub struct StartupSnapshot {
    lifecycle: LifecycleSnapshot,
    sent_frames: usize,
    received: Vec<Value>,
    peer_closed: bool,
    termination: Option<agent_client_protocol::TransportTermination>,
}

impl StartupSnapshot {
    pub fn capture(rig: &crate::common::runtime::AcpTestRig) -> std::io::Result<Self> {
        let gateway = rig.gateway();
        Ok(Self {
            lifecycle: LifecycleSnapshot::capture(rig, &[])?,
            sent_frames: rig.sent_frame_count(),
            received: rig.trace().frames.clone(),
            peer_closed: rig.trace().closed,
            termination: gateway.control().termination(),
        })
    }
}

pub struct StartupCase {
    pub case_id: String,
    pub method: MethodKey,
    pub dimension: Dimension,
    pub id: RpcId,
    pub expectation: ResponseExpectation,
    pub before: StartupSnapshot,
    pub after: StartupSnapshot,
}

#[derive(Debug)]
pub enum EvidenceError {
    InvalidMethod(RegistryError),
    UndeclaredMethod,
    UnsupportedDirection,
    InvalidDimension,
    InvalidCaseId,
    InvalidCapture(LedgerError),
    MissingOrRepeatedRequest,
    MissingOrRepeatedResponse,
    WrongOutcome,
    WrongConnection,
    WrongEffect {
        effect: String,
        sessions_before: usize,
        sessions_after: usize,
        histories_before: usize,
        histories_after: usize,
    },
    MissingTicket,
    WrittenNotConfirmed,
    WrongProtocolFlavor,
    LiveInputNotProven,
    LivePeerResponseNotProven,
    LiveSequenceNotProven,
    UnsettledBoundary,
    UnsupportedEffectProof,
    ResourceAbsenceNotProven,
    UnnegotiatedProtocol,
    InvalidStartupMethod,
    StartupInputNotProven,
    StartupPeerResponseNotProven,
    StartupPeerEofNotProven,
    StartupTerminationNotClosed,
    StartupSequenceNotProven,
    StartupSnapshotUnavailable,
    LifecycleSnapshotUnavailable,
    AuthMethodNotAdvertised,
}

#[derive(Clone, Debug)]
pub struct WrittenProof {
    connection: acp::ConnectionId,
    ticket: acp::WriteTicket,
    flush: u64,
}

#[derive(Clone, Debug)]
enum ResponseProof {
    Written(WrittenProof),
    StartupPeerEof { connection: acp::ConnectionId },
}

#[derive(Clone, Debug)]
enum ObservedEffect {
    ProviderUnchanged {
        generation: u64,
        permit_issued: bool,
    },
    ProviderDisabled {
        generation_before: u64,
        generation_after: u64,
        followup_written: WrittenProof,
    },
    AuthUnchanged {
        generation: u64,
    },
    AuthGrantPreserved {
        generation: u64,
    },
    AuthGranted {
        generation_before: u64,
        generation_after: u64,
    },
    AuthRevoked {
        generation_before: u64,
        generation_after: u64,
    },
    BusyForkRejected {
        admission_written: WrittenProof,
        followup_written: WrittenProof,
        close_written: WrittenProof,
        submits: [u32; 3],
    },
    BusyV1ForkRejected {
        completion_written: WrittenProof,
        followup_written: WrittenProof,
        close_written: WrittenProof,
        submits: [u32; 3],
    },
    PromptSucceeded {
        followup: RpcId,
        followup_written: WrittenProof,
        close_written: WrittenProof,
        content_bytes: [usize; 5],
    },
    PromptRejected {
        followup: RpcId,
        followup_written: WrittenProof,
        prior_submits: u32,
    },
    PromptCancelBeforeInsert {
        submits: [u32; 3],
    },
    PromptCancelAfterCommit {
        submits: [u32; 4],
    },
    Lifecycle(LifecycleEffect),
    NegotiatedInitializeUnchanged {
        followup: RpcId,
        followup_written: WrittenProof,
    },
    ConfigMode {
        session_id: String,
        before: shell::PermissionMode,
        after: shell::PermissionMode,
        before_revision: u64,
        after_revision: u64,
    },
    ConfigUnchanged {
        session_id: String,
        revision: u64,
    },
    ConfigResourceAbsent {
        missing_session: String,
        existing_session: String,
        revision: u64,
        model_control: Option<(RpcId, WrittenProof)>,
    },
    ConfigModel {
        session_id: String,
        provider: String,
        model: String,
        before_revision: u64,
        after_revision: u64,
    },
}

impl ObservedEffect {
    fn describe(&self) -> String {
        match self {
            Self::ProviderUnchanged { generation, permit_issued } => format!(
                "ProviderUnchanged {{ generation: {generation}, target_grant: true, permit_issued: {permit_issued}, catalog_and_history_unchanged: true }}"
            ),
            Self::ProviderDisabled { generation_before, generation_after, followup_written } => format!(
                "ProviderDisabled {{ generation_before: {generation_before}, generation_after: {generation_after}, target_grant: true, permit: auth_required, followup_ticket: {:?}, followup_flush: {} }}",
                followup_written.ticket, followup_written.flush
            ),
            Self::AuthUnchanged { generation } => format!(
                "AuthUnchanged {{ generation: {generation}, target_grant: false, any_grant: false, permit: auth_required }}"
            ),
            Self::AuthGrantPreserved { generation } => format!(
                "AuthGrantPreserved {{ generation: {generation}, target_grant: true, any_grant: true, permit: issued }}"
            ),
            Self::AuthGranted { generation_before, generation_after } => format!(
                "AuthGranted {{ generation_before: {generation_before}, generation_after: {generation_after}, permit: issued }}"
            ),
            Self::AuthRevoked { generation_before, generation_after } => format!(
                "AuthRevoked {{ generation_before: {generation_before}, generation_after: {generation_after}, permit: auth_required }}"
            ),
            Self::BusyForkRejected { admission_written, followup_written, close_written, submits } => format!(
                "BusyForkRejected {{ admission_ticket: {:?}, admission_flush: {}, followup_ticket: {:?}, followup_flush: {}, close_ticket: {:?}, close_flush: {}, sampler_submits: {submits:?}, same_running_owner: true, private_observer_dropped_after_close: true }}",
                admission_written.ticket, admission_written.flush, followup_written.ticket, followup_written.flush, close_written.ticket, close_written.flush
            ),
            Self::BusyV1ForkRejected { completion_written, followup_written, close_written, submits } => format!(
                "BusyV1ForkRejected {{ completion_ticket: {:?}, completion_flush: {}, followup_ticket: {:?}, followup_flush: {}, close_ticket: {:?}, close_flush: {}, sampler_submits: {submits:?}, same_running_owner: true, private_observer_dropped_after_close: true }}",
                completion_written.ticket, completion_written.flush, followup_written.ticket, followup_written.flush, close_written.ticket, close_written.flush
            ),
            Self::PromptSucceeded {
                followup,
                followup_written,
                close_written,
                content_bytes,
            } => format!(
                "PromptSucceeded {{ followup: {followup:?}, followup_ticket: {:?}, close_ticket: {:?}, sampler_submits: [0, 1, 2], content_bytes: {content_bytes:?}, private_observer_dropped_after_close: true }}",
                followup_written.ticket, close_written.ticket
            ),
            Self::PromptRejected { followup, followup_written, prior_submits } => format!("PromptRejected {{ followup: {followup:?}, ticket: {:?}, prior_submits: {prior_submits} }}", followup_written.ticket),
            Self::PromptCancelBeforeInsert { submits } => format!(
                "PromptCancelBeforeInsert {{ sampler_submits: {submits:?}, history_unchanged_before_followup: true, followup_and_close_written: true, observable_owners_retired: true }}"
            ),
            Self::PromptCancelAfterCommit { submits } => format!(
                "PromptCancelAfterCommit {{ sampler_submits: {submits:?}, durable_message_matches_reply: true, explicit_turn_cancel_and_idle_observed: true, followup_and_close_written: true, observable_owners_retired: true }}"
            ),
            Self::Lifecycle(effect) => format!("{effect:?}"),
            Self::NegotiatedInitializeUnchanged { followup, followup_written } => format!(
                "NegotiatedInitializeUnchanged {{ followup: {followup:?}, connection: {:?}, ticket: {:?}, flush: {} }}",
                followup_written.connection, followup_written.ticket, followup_written.flush
            ),
            Self::ConfigMode {
                session_id,
                before,
                after,
                before_revision,
                after_revision,
            } => format!(
                "ConfigMode {{ session_id: {session_id:?}, before: {before:?}, after: {after:?}, revision: {before_revision} -> {after_revision}, sidecar_matches: true }}"
            ),
            Self::ConfigUnchanged { session_id, revision } => {
                format!("ConfigUnchanged {{ session_id: {session_id:?}, revision: {revision} }}")
            }
            Self::ConfigResourceAbsent { missing_session, existing_session, revision, model_control } => {
                let control = model_control.as_ref().map(|(id, proof)| format!(
                    ", model_control: {{ id: {id:?}, connection: {:?}, ticket: {:?}, flush: {} }}",
                    proof.connection, proof.ticket, proof.flush
                )).unwrap_or_default();
                format!("ConfigResourceAbsent {{ missing_session: {missing_session:?}, existing_session: {existing_session:?}, revision: {revision}{control} }}")
            },
            Self::ConfigModel { session_id, provider, model, before_revision, after_revision } => format!(
                "ConfigModel {{ session_id: {session_id:?}, provider: {provider:?}, model: {model:?}, revision: {before_revision} -> {after_revision} }}"
            ),
        }
    }
}

fn valid_select_item(item: &Value, version: u32) -> bool {
    match version {
        1 => serde_json::from_value::<v1::SessionConfigSelectOption>(item.clone()).is_ok(),
        2 => serde_json::from_value::<v2::SessionConfigSelectOption>(item.clone()).is_ok(),
        _ => false,
    }
}

fn valid_select_group(group: &Value, version: u32) -> bool {
    let valid_group = match version {
        1 => serde_json::from_value::<v1::SessionConfigSelectGroup>(group.clone()).is_ok(),
        2 => serde_json::from_value::<v2::SessionConfigSelectGroup>(group.clone()).is_ok(),
        _ => false,
    };
    valid_group
        && group["options"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| valid_select_item(item, version)))
}

fn valid_select_contents(option: &Value, version: u32) -> bool {
    if option["type"] != "select" {
        return true;
    }
    option["options"].as_array().is_some_and(|items| {
        items.iter().all(|item| valid_select_item(item, version))
            || items.iter().all(|group| valid_select_group(group, version))
    })
}

pub fn config_mode_response_matches(response: &Value, version: u32, value: &str) -> bool {
    let option_key = match version {
        1 => "id",
        2 => "configId",
        _ => return false,
    };
    let Some(options) = response["result"]["configOptions"].as_array() else {
        return false;
    };
    let valid = options.iter().all(|option| {
        let schema_valid = match version {
            1 => serde_json::from_value::<v1::SessionConfigOption>(option.clone()).is_ok(),
            2 => serde_json::from_value::<v2::SessionConfigOption>(option.clone()).is_ok(),
            _ => false,
        };
        schema_valid && valid_select_contents(option, version)
    });
    if !valid {
        return false;
    }
    let mut modes = options.iter().filter(|option| option[option_key] == "mode");
    let Some(mode) = modes.next() else {
        return false;
    };
    let advertised = mode["options"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["value"] == value
                || item["options"]
                    .as_array()
                    .is_some_and(|children| children.iter().any(|child| child["value"] == value))
        })
    });
    modes.next().is_none()
        && mode["type"] == "select"
        && mode["currentValue"] == value
        && advertised
}

pub fn negotiated_protocol(sent: &[Value], received: &[Value]) -> Option<u32> {
    let request = sent.first()?;
    if request.get("method").and_then(Value::as_str) != Some("initialize") {
        return None;
    }
    let id = request.get("id")?;
    rpc_id(id)?;
    let version = request["params"]["protocolVersion"]
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())?;
    if !matches!(version, 1 | 2) {
        return None;
    }
    let mut responses = received.iter().filter(|frame| {
        frame.get("id") == Some(id)
            && (frame.get("result").is_some() || frame.get("error").is_some())
    });
    let response = responses.next()?;
    if responses.next().is_some()
        || response["result"]["protocolVersion"].as_u64() != Some(u64::from(version))
    {
        return None;
    }
    Some(version)
}

/// Only constructed from a matching physical Written ticket, or from a
/// startup peer's actual response, EOF, and Closed writer termination. There is
/// intentionally no "mark passed" or bool constructor.
#[derive(Clone, Debug)]
pub struct Observed {
    method: MethodKey,
    dimension: Dimension,
    case_id: String,
    id: RpcId,
    outcome: ResponseExpectation,
    proof: ResponseProof,
    effect: ObservedEffect,
    sessions_before: usize,
    sessions_after: usize,
    histories_before: usize,
    histories_after: usize,
}

fn model_control_matches(
    rig: &crate::common::runtime::AcpTestRig,
    ledger: &RpcLedger,
    case: &ConfigUnknownCase,
    method: &MethodKey,
    unknown_params: &Value,
) -> bool {
    let Some(control) = case.model_control.as_ref() else {
        return false;
    };
    let ObservedEffect::ConfigModel {
        session_id,
        provider,
        model,
        after_revision,
        ..
    } = &control.effect
    else {
        return false;
    };
    let ResponseProof::Written(written) = &control.proof else {
        return false;
    };
    let gateway = rig.gateway();
    if control.method != *method
        || control.dimension != Dimension::Success
        || control.outcome != ResponseExpectation::Success
        || written.connection != gateway.connection_id()
        || gateway.control().ticket_flush(written.ticket) != Some(written.flush)
        || session_id != &case.before.session_id
        || provider != &case.before.config.route.route_name
        || model != &case.before.config.route.model_id
        || *after_revision != case.before.config.revision
    {
        return false;
    }
    let Ok((request, response)) = ledger.selected_exchange(method, &control.id) else {
        return false;
    };
    let Some(sent) = rig.captured_sent_frames() else {
        return false;
    };
    let Some(sent_index) = sent.iter().position(|frame| frame == &request) else {
        return false;
    };
    let Some(response_index) = rig
        .trace()
        .frames
        .iter()
        .position(|frame| frame == &response)
    else {
        return false;
    };
    request["params"]["sessionId"].as_str() == Some(session_id.as_str())
        && request["params"]["modelId"] == unknown_params["modelId"]
        && response.get("result").is_some()
        && sent_index < case.before.lifecycle.sent_frames
        && response_index < case.before.lifecycle.received_frames
}

/// A sampler and rig created together; callers cannot pair an unrelated probe
/// with a connection to claim prompt effects.
pub struct PromptRig {
    rig: crate::common::runtime::AcpTestRig,
    probes: std::sync::Arc<std::sync::Mutex<Vec<sampler::ScriptedProbe>>>,
    history_root: std::path::PathBuf,
    retired_counts: Option<PromptSamplerCounts>,
    observer_retirement: Option<PromptObserverRetirement>,
}

#[derive(Clone, Copy)]
struct PromptObserverRetirement {
    connection: acp::ConnectionId,
    counts: PromptSamplerCounts,
    content_before_drop: usize,
    content_after_drop: usize,
}
impl std::ops::Deref for PromptRig {
    type Target = crate::common::runtime::AcpTestRig;
    fn deref(&self) -> &Self::Target {
        &self.rig
    }
}
impl PromptRig {
    // Keep the rig paired with its installed sampler; no mutable Deref that
    // would allow replacing just the connection while retaining its probe.
    pub async fn send_value(&mut self, value: Value) {
        self.rig.send_value(value).await;
    }
    pub async fn collect(&mut self) -> Vec<Value> {
        self.rig.collect().await
    }
    pub async fn receive_frames(&mut self) {
        self.rig.receive_frames().await;
    }
    pub async fn close_client(&mut self) {
        self.rig.close_client().await;
    }

    pub async fn start(
        flavor: acp::ProtocolFlavor,
        script: Vec<sampler::ScriptedResponse>,
        route: shell::RouteSnapshot,
    ) -> Self {
        Self::start_inner(flavor, script, route, false).await
    }

    pub async fn start_isolated_v1(
        script: Vec<sampler::ScriptedResponse>,
        route: shell::RouteSnapshot,
    ) -> Self {
        Self::start_inner(acp::ProtocolFlavor::V1, script, route, true).await
    }

    async fn start_inner(
        flavor: acp::ProtocolFlavor,
        script: Vec<sampler::ScriptedResponse>,
        route: shell::RouteSnapshot,
        isolated: bool,
    ) -> Self {
        use std::sync::{Arc, Mutex};
        let home = tempfile::tempdir().unwrap();
        if isolated {
            let root = std::fs::canonicalize(
                std::env::var_os("TMPDIR")
                    .filter(|value| !value.is_empty())
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir),
            )
            .unwrap();
            assert!(std::fs::canonicalize(home.path())
                .unwrap()
                .starts_with(root));
            let workspace = home.path().join("workspace");
            std::fs::create_dir_all(workspace.join(".git")).unwrap();
        }
        let history_root = home.path().join(".tandrio/sessions");
        let pending = Arc::new(Mutex::new(Some(script)));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let observed = probes.clone();
        let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route)
        .with_sampler_factory(move || {
            let (sampler, probe) = sampler::scripted_handle(
                pending.lock().unwrap().take().expect("one actual session"),
            );
            observed.lock().unwrap().push(probe);
            sampler
        });
        let mut rig = crate::common::runtime::AcpTestRig::start_with_factory(
            flavor,
            acp::ServerLimits::default(),
            Arc::new(factory),
            home,
        )
        .await;
        rig.capture_sent_frames();
        Self {
            rig,
            probes,
            history_root,
            retired_counts: None,
            observer_retirement: None,
        }
    }
    fn sampler_probe(&self) -> sampler::ScriptedProbe {
        let probes = self.probes.lock().unwrap();
        assert_eq!(probes.len(), 1);
        probes[0].clone()
    }
    /// Copies measurements; no Arc, atomic, mutex or sampler handle escapes.
    pub fn sampler_counts(&self) -> PromptSamplerCounts {
        if let Some(counts) = self.retired_counts {
            return counts;
        }
        use std::sync::atomic::Ordering;
        let probe = self.sampler_probe();
        PromptSamplerCounts {
            submits: probe.submits.load(Ordering::SeqCst),
            active_requests: probe.active_requests.load(Ordering::SeqCst),
        }
    }

    pub async fn wait_sampler_idle(&self) -> Result<(), EvidenceError> {
        if self.retired_counts.is_some() {
            return Ok(());
        }
        let probe = self.sampler_probe();
        tokio::time::timeout(std::time::Duration::from_secs(10), probe.wait_until_idle())
            .await
            .map_err(|_| EvidenceError::UnsettledBoundary)
    }

    /// End the test recorder's lifetime only after actual session/connection
    /// shutdown. Dropping the whole private probe releases its retained request
    /// payload owners; no counter or captured request is ever edited.
    pub async fn retire_completed_sampler_observer(&mut self) -> Result<(), EvidenceError> {
        self.retire_sampler_observer_with_submits(2).await
    }

    pub async fn retire_before_insert_sampler_observer(&mut self) -> Result<(), EvidenceError> {
        self.retire_sampler_observer_with_submits(1).await
    }

    async fn retire_sampler_observer_with_submits(
        &mut self,
        submits: u32,
    ) -> Result<(), EvidenceError> {
        if self.observer_retirement.is_some()
            || self.retired_counts.is_some()
            || self.session_count() != 0
            || !self.observed_clean_eof()
            || self.gateway().control().termination()
                != Some(agent_client_protocol::TransportTermination::Closed)
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        self.wait_sampler_idle().await?;
        let counts = self.sampler_counts();
        if counts.submits != submits || counts.active_requests != 0 {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let content_before_drop = self.gateway().content_bytes();
        if content_before_drop == 0 {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        self.retired_counts = Some(counts);
        let observer = std::mem::take(&mut *self.probes.lock().unwrap());
        drop(observer);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while self.gateway().content_bytes() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| EvidenceError::UnsettledBoundary)?;
        self.observer_retirement = Some(PromptObserverRetirement {
            connection: self.gateway().connection_id(),
            counts,
            content_before_drop,
            content_after_drop: self.gateway().content_bytes(),
        });
        Ok(())
    }

    pub fn prompt_snapshot(&self, session: &str, missing: &str) -> PromptSnapshot {
        use std::sync::atomic::Ordering;
        let gateway = self.gateway();
        let cell = gateway.lifecycle().session(session).unwrap();
        let probe = self.sampler_probe();
        PromptSnapshot {
            connection: gateway.connection_id(),
            sent: self.sent_frame_count(),
            received: self.trace().frames.len(),
            history: std::fs::read(cell.handle().session_path()).unwrap(),
            missing: missing.into(),
            absent: gateway.lifecycle().session(missing).is_none(),
            sessions: self.session_count(),
            session: session.into(),
            submits: probe.submits.load(Ordering::SeqCst),
            active: probe.active_requests.load(Ordering::SeqCst),
            turn: cell.handle().running_turn(),
            leases: gateway.pending_prompt_leases(),
            reverse: gateway.pending_reverse_requests(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptSamplerCounts {
    pub submits: u32,
    pub active_requests: u32,
}

#[derive(Clone)]
pub struct PromptSnapshot {
    connection: acp::ConnectionId,
    sent: usize,
    received: usize,
    history: Vec<u8>,
    missing: String,
    absent: bool,
    sessions: usize,
    session: String,
    submits: u32,
    active: u32,
    turn: Option<shell::TurnKey>,
    leases: usize,
    reverse: usize,
}
#[derive(Clone)]
pub struct PromptRejectionCase {
    pub method: MethodKey,
    pub dimension: Dimension,
    pub id: RpcId,
    pub before: PromptSnapshot,
    pub after: PromptSnapshot,
    pub followup: Option<RpcId>,
    pub active_request: Option<RpcId>,
}

/// A read-only observation of one actual session, its installed sampler and
/// connection credits. No caller-supplied counter or mutable probe is retained.
#[derive(Clone, PartialEq)]
pub struct PromptSuccessSnapshot {
    lifecycle: LifecycleSnapshot,
    session: String,
    native: String,
    path: std::path::PathBuf,
    items: Vec<protocol::ConversationItem>,
    submits: u32,
    active: u32,
    turn: Option<shell::TurnKey>,
    content_bytes: usize,
    outbox_bytes: usize,
    queued_items: usize,
    queued_bytes: usize,
    dispatches: usize,
}

impl PromptRig {
    pub async fn prompt_success_snapshot(
        &self,
        session: &str,
    ) -> Result<PromptSuccessSnapshot, EvidenceError> {
        let gateway = self.gateway();
        let cell = gateway
            .lifecycle()
            .session(session)
            .ok_or(EvidenceError::LifecycleSnapshotUnavailable)?;
        let items = cell
            .handle()
            .items()
            .await
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let observed_items = items.iter().cloned().collect();
        // The history witness itself carries allocation credit. End that
        // temporary observation lifetime before measuring the real owners.
        drop(items);
        let counts = self.sampler_counts();
        let transport = gateway.control().snapshot();
        Ok(PromptSuccessSnapshot {
            lifecycle: LifecycleSnapshot::capture_bound_root(
                self,
                &[session.into()],
                &self.history_root,
            )
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?,
            session: session.into(),
            native: cell.handle().session_id(),
            path: cell.handle().session_path(),
            items: observed_items,
            submits: counts.submits,
            active: counts.active_requests,
            turn: cell.handle().running_turn(),
            content_bytes: gateway.content_bytes(),
            outbox_bytes: gateway.outbox().queued_bytes(),
            queued_items: transport.internal_queued_items,
            queued_bytes: transport.internal_queued_bytes,
            dispatches: transport.active_dispatches,
        })
    }
}

impl PromptSuccessSnapshot {
    pub fn retirement_counts(&self) -> [usize; 10] {
        [
            self.active as usize,
            usize::from(self.turn.is_some()),
            self.lifecycle.negotiated.prompt_leases,
            self.lifecycle.negotiated.reverse,
            self.content_bytes,
            self.outbox_bytes,
            self.queued_items,
            self.queued_bytes,
            self.dispatches,
            self.submits as usize,
        ]
    }

    pub fn owners_and_transport_retired(&self) -> bool {
        self.active == 0
            && self.turn.is_none()
            && self.lifecycle.negotiated.prompt_leases == 0
            && self.lifecycle.negotiated.reverse == 0
            && self.outbox_bytes == 0
            && self.queued_items == 0
            && self.queued_bytes == 0
            && self.dispatches == 0
    }

    /// Also exercised with a genuine pre-submit snapshot as the missing-effect
    /// control; this API exposes no way to author a sampler measurement.
    pub fn sampler_effect_matches(before: &Self, after: &Self, next: &Self) -> bool {
        before.submits == 0 && after.submits == 1 && next.submits == 2
    }
}

/// The original response receipt is captured while its connection is live.
/// Its fields cannot be supplied by a scenario or recovered from a report.
#[derive(Clone)]
pub struct BeforeInsertReply {
    connection: acp::ConnectionId,
    id: RpcId,
    written: WrittenProof,
    received: usize,
}

impl BeforeInsertReply {
    pub async fn capture(
        rig: &PromptRig,
        ledger: &RpcLedger,
        id: &RpcId,
    ) -> Result<Self, EvidenceError> {
        let method = MethodKey::new(2, "agent", "session/prompt", "request");
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if rig.trace().closed
            || rig.gateway().control().termination().is_some()
            || rig.protocol_flavor() != acp::ProtocolFlavor::V2
            || negotiated_protocol(&sent, received) != Some(2)
            || !ledger.direction_matches(Direction::ClientToAgent, &sent)
            || !ledger.direction_matches(Direction::AgentToClient, received)
            || !rig.observed_complete_frames()
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        let (_, response) = ledger.selected_exchange(&method, id)?;
        if response.get("result").is_some() || response["error"]["code"] != -32800 {
            return Err(EvidenceError::WrongOutcome);
        }
        let gateway = rig.gateway();
        let written = confirm_written(&gateway, id).await?;
        if !legacy_receipt_matches(&gateway, id, &written)
            || rig.trace().closed
            || gateway.control().termination().is_some()
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        Ok(Self {
            connection: gateway.connection_id(),
            id: id.clone(),
            written,
            received: received.len(),
        })
    }
}

/// An opaque, locally validated branch, intentionally not an Observed record.
#[derive(Clone)]
pub struct BeforeInsertEvidence {
    reply: BeforeInsertReply,
    sessions_before: usize,
    sessions_after: usize,
    histories_before: usize,
    histories_after: usize,
    submits: [u32; 3],
}

#[derive(Debug)]
pub enum BeforeInsertFailure {
    SentCapture,
    Ledger,
    RigBoundary,
    SnapshotIdentity,
    SnapshotRetirement,
    BeforeState,
    SamplerCounts,
    HistoryUnchanged,
    SentWindow,
    ReceiveWindow,
    OpenInput,
    OpenExchange,
    OpenBoundary,
    OriginalExchange,
    OriginalBatch,
    OriginalNotification,
    OriginalRequest,
    OriginalResponse,
    OriginalWindow,
    FollowupInput,
    FollowupExchange,
    FollowupHistory,
    FollowupIdentity,
    FollowupItems,
    FollowupDurable,
    FollowupWindow,
    FollowupIdle,
    FollowupWritten,
    CloseInput,
    CloseExchange,
    CloseBoundary,
    CloseWindow,
    RetiredSnapshot,
    RetiredBoundary,
    CloseWritten,
}

// Only whole frames or a single JSON-RPC batch member count as observations.
fn response_in_window(frames: &[Value], start: usize, end: usize, response: &Value) -> bool {
    frames.get(start..end).is_some_and(|window| {
        window.iter().any(|frame| {
            frame == response
                || frame
                    .as_array()
                    .is_some_and(|batch| batch.contains(response))
        })
    })
}

fn before_insert_bootstrap(snapshot: &PromptSuccessSnapshot) -> bool {
    let [protocol::ConversationItem::System(_), environment @ protocol::ConversationItem::User(user), protocol::ConversationItem::Route(route)] =
        snapshot.items.as_slice()
    else {
        return false;
    };
    if !environment.is_environment_context()
        || user.client_message.is_some()
        || route.provider != "local"
        || route.model != "prompt-cancel-fixture"
    {
        return false;
    }
    let Some(rows) = snapshot.lifecycle.histories.get(&snapshot.path) else {
        return false;
    };
    rows.len() == 4
        && rows[0] == json!({"schema_version": 3})
        && serde_json::to_value(&snapshot.items[0]).ok().as_ref() == Some(&rows[1])
        && serde_json::to_value(&snapshot.items[1]).ok().as_ref() == Some(&rows[2])
        && serde_json::to_value(&snapshot.items[2]).ok().as_ref() == Some(&rows[3])
}

impl BeforeInsertEvidence {
    pub async fn validate(
        rig: &PromptRig,
        ledger: &RpcLedger,
        reply: BeforeInsertReply,
        before: &PromptSuccessSnapshot,
        settled: &PromptSuccessSnapshot,
        next: &PromptSuccessSnapshot,
    ) -> Result<Self, BeforeInsertFailure> {
        use BeforeInsertFailure as Reject;
        macro_rules! require {
            ($test:expr, $reason:ident) => {
                if !$test {
                    return Err(Reject::$reason);
                }
            };
        }
        let gateway = rig.gateway();
        let sent = rig.captured_sent_frames().ok_or(Reject::SentCapture)?;
        let received = &rig.trace().frames;
        ledger.validate().map_err(|_| Reject::Ledger)?;
        require!(
            rig.protocol_flavor() == acp::ProtocolFlavor::V2
                && negotiated_protocol(&sent, received) == Some(2)
                && ledger.direction_matches(Direction::ClientToAgent, &sent)
                && ledger.direction_matches(Direction::AgentToClient, received)
                && rig.observed_complete_frames()
                && rig.observed_clean_eof()
                && gateway.control().termination()
                    == Some(agent_client_protocol::TransportTermination::Closed)
                && reply.connection == gateway.connection_id()
                && legacy_receipt_matches(&gateway, &reply.id, &reply.written),
            RigBoundary
        );
        for snapshot in [before, settled, next] {
            require!(
                snapshot.lifecycle.connection == gateway.connection_id()
                    && snapshot.session == before.session
                    && snapshot.native == before.native
                    && snapshot.path == before.path
                    && snapshot.lifecycle.sessions == 1
                    && snapshot.lifecycle.native(&before.session) == Some(before.native.as_str())
                    && snapshot.lifecycle.negotiated == before.lifecycle.negotiated,
                SnapshotIdentity
            );
            require!(snapshot.owners_and_transport_retired(), SnapshotRetirement);
        }
        require!(
            before.lifecycle.sent_frames == 2
                && before.lifecycle.histories.len() == 1
                && before_insert_bootstrap(before),
            BeforeState
        );
        require!(
            before.submits == 0 && settled.submits == 0 && next.submits == 1,
            SamplerCounts
        );
        require!(
            before.items == settled.items
                && before.lifecycle.histories == settled.lifecycle.histories,
            HistoryUnchanged
        );
        require!(
            before.lifecycle.sent_frames.checked_add(1) == Some(settled.lifecycle.sent_frames)
                && settled.lifecycle.sent_frames.checked_add(1) == Some(next.lifecycle.sent_frames)
                && next.lifecycle.sent_frames.checked_add(1) == Some(sent.len()),
            SentWindow
        );
        require!(
            before.lifecycle.received_frames < reply.received
                && reply.received <= settled.lifecycle.received_frames
                && settled.lifecycle.received_frames < next.lifecycle.received_frames
                && next.lifecycle.received_frames <= received.len(),
            ReceiveWindow
        );
        let open = sent.get(1).ok_or(Reject::OpenInput)?;
        let open_id = open.get("id").and_then(rpc_id).ok_or(Reject::OpenInput)?;
        let (open_request, open_response) = ledger
            .selected_exchange(
                &MethodKey::new(2, "agent", "session/new", "request"),
                &open_id,
            )
            .map_err(|_| Reject::OpenExchange)?;
        require!(
            &open_request == open
                && open_response["result"]["sessionId"] == before.session
                && response_in_window(
                    received,
                    0,
                    before.lifecycle.received_frames,
                    &open_response
                ),
            OpenBoundary
        );
        let method = MethodKey::new(2, "agent", "session/prompt", "request");
        let (request, response) = ledger
            .selected_exchange(&method, &reply.id)
            .map_err(|_| Reject::OriginalExchange)?;
        let batch = sent
            .get(before.lifecycle.sent_frames)
            .and_then(Value::as_array)
            .ok_or(Reject::OriginalBatch)?;
        require!(batch.len() == 2 && batch[0] == request, OriginalBatch);
        require!(
            batch[1]["method"] == "$/cancel_request"
                && batch[1].get("id").is_none()
                && batch[1]["params"]["requestId"] == reply.id.value(),
            OriginalNotification
        );
        require!(
            request["params"]["sessionId"] == before.session
                && v2::ClientRequest::parse_message("session/prompt", &request["params"]).is_ok(),
            OriginalRequest
        );
        require!(
            response.get("result").is_none() && response["error"]["code"] == -32800,
            OriginalResponse
        );
        require!(
            response_in_window(
                received,
                before.lifecycle.received_frames,
                reply.received,
                &response
            ),
            OriginalWindow
        );
        let next_request = sent
            .get(settled.lifecycle.sent_frames)
            .ok_or(Reject::FollowupInput)?;
        let next_id = next_request
            .get("id")
            .and_then(rpc_id)
            .ok_or(Reject::FollowupInput)?;
        let (followup, followup_response) = ledger
            .selected_exchange(&method, &next_id)
            .map_err(|_| Reject::FollowupExchange)?;
        let old_history = settled
            .lifecycle
            .histories
            .get(&settled.path)
            .ok_or(Reject::FollowupHistory)?;
        let new_history = next
            .lifecycle
            .histories
            .get(&next.path)
            .ok_or(Reject::FollowupHistory)?;
        require!(
            &followup == next_request
                && followup["params"]["sessionId"] == before.session
                && v2::ClientRequest::parse_message("session/prompt", &followup["params"]).is_ok()
                && serde_json::from_value::<v2::PromptResponse>(
                    followup_response["result"].clone()
                )
                .is_ok()
                && busy_fork_admitted_user(next, &followup, &followup_response),
            FollowupIdentity
        );
        require!(
            next.items.starts_with(&settled.items)
                && next.items[settled.items.len()..]
                    .iter()
                    .filter(|item| matches!(item, protocol::ConversationItem::User(_)))
                    .count()
                    == 1,
            FollowupItems
        );
        require!(
            new_history.starts_with(old_history)
                && new_history[old_history.len()..]
                    .iter()
                    .filter(|row| row["type"] == "user")
                    .count()
                    == 1,
            FollowupDurable
        );
        require!(
            response_in_window(
                received,
                settled.lifecycle.received_frames,
                next.lifecycle.received_frames,
                &followup_response
            ),
            FollowupWindow
        );
        require!(
            received
                .get(settled.lifecycle.received_frames..next.lifecycle.received_frames)
                .is_some_and(|window| window.iter().any(|frame| {
                    frame["method"] == "session/update"
                        && frame["params"]["sessionId"] == before.session
                        && frame["params"]["update"]["sessionUpdate"] == "state_update"
                        && frame["params"]["update"]["state"] == "idle"
                        && frame["params"]["update"]["stopReason"] == "end_turn"
                })),
            FollowupIdle
        );
        confirm_written(&gateway, &next_id)
            .await
            .map_err(|_| Reject::FollowupWritten)?;
        let close = sent
            .get(next.lifecycle.sent_frames)
            .ok_or(Reject::CloseInput)?;
        let close_id = close.get("id").and_then(rpc_id).ok_or(Reject::CloseInput)?;
        let (close_request, close_response) = ledger
            .selected_exchange(
                &MethodKey::new(2, "agent", "session/close", "request"),
                &close_id,
            )
            .map_err(|_| Reject::CloseExchange)?;
        require!(
            &close_request == close
                && close["params"]["sessionId"] == before.session
                && close_response["result"].is_object(),
            CloseBoundary
        );
        require!(
            response_in_window(
                received,
                next.lifecycle.received_frames,
                received.len(),
                &close_response
            ),
            CloseWindow
        );
        let retired = rig
            .prompt_retired_snapshot(&before.session)
            .map_err(|_| Reject::RetiredSnapshot)?;
        require!(
            gateway.lifecycle().session(&before.session).is_none()
                && retired.lifecycle.connection == gateway.connection_id()
                && retired.lifecycle.histories == next.lifecycle.histories
                && retired.submits == 1
                && retired.all_owners_and_credits_retired(),
            RetiredBoundary
        );
        confirm_written(&gateway, &close_id)
            .await
            .map_err(|_| Reject::CloseWritten)?;
        Ok(Self {
            reply,
            sessions_before: before.lifecycle.sessions,
            sessions_after: settled.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: settled.lifecycle.histories.len(),
            submits: [before.submits, settled.submits, next.submits],
        })
    }

    /// Rejection-only substitutions derived from the same real rig. No
    /// substituted reply or snapshot is returned to the caller.
    pub async fn rejects_history_and_written_controls(
        rig: &PromptRig,
        ledger: &RpcLedger,
        reply: &BeforeInsertReply,
        before: &PromptSuccessSnapshot,
        settled: &PromptSuccessSnapshot,
        next: &PromptSuccessSnapshot,
    ) -> bool {
        let mut changed_items = settled.clone();
        changed_items.items.clone_from(&next.items);
        if !matches!(
            Self::validate(rig, ledger, reply.clone(), before, &changed_items, next).await,
            Err(BeforeInsertFailure::HistoryUnchanged)
        ) {
            return false;
        }
        let mut changed_history = settled.clone();
        changed_history
            .lifecycle
            .histories
            .clone_from(&next.lifecycle.histories);
        if !matches!(
            Self::validate(rig, ledger, reply.clone(), before, &changed_history, next).await,
            Err(BeforeInsertFailure::HistoryUnchanged)
        ) {
            return false;
        }
        let Some(followup_id) = rig
            .captured_sent_frames()
            .and_then(|sent| sent.get(settled.lifecycle.sent_frames).cloned())
            .and_then(|frame| frame.get("id").and_then(rpc_id))
        else {
            return false;
        };
        if followup_id == reply.id || reply.written.flush == 0 {
            return false;
        }
        let Ok(other_written) = confirm_written(&rig.gateway(), &followup_id).await else {
            return false;
        };
        if other_written.ticket == reply.written.ticket {
            return false;
        }
        let mut other_reply = reply.clone();
        other_reply.written = other_written;
        if !matches!(
            Self::validate(rig, ledger, other_reply, before, settled, next).await,
            Err(BeforeInsertFailure::RigBoundary)
        ) {
            return false;
        }
        let mut no_flush = reply.clone();
        no_flush.written.flush = 0;
        matches!(
            Self::validate(rig, ledger, no_flush, before, settled, next).await,
            Err(BeforeInsertFailure::RigBoundary)
        )
    }
}

/// Actual persisted prefix while the actor is stopped after insertion. Fields
/// are private: neither a path nor an already-written receipt can be supplied
/// by the caller as evidence of this boundary.
#[derive(Clone)]
pub struct AfterCommitPrefix {
    connection: acp::ConnectionId,
    session: String,
    native: String,
    path: std::path::PathBuf,
    id: RpcId,
    barrier_id: RpcId,
    message_id: String,
    rows: Vec<Value>,
    received: usize,
    sent: usize,
}

fn committed_prefix_id(before: &[Value], rows: &[Value], text: &str) -> Option<String> {
    let added = rows.strip_prefix(before)?;
    let [row] = added else { return None };
    if row["type"] != "user" || row["content"] != text {
        return None;
    }
    row["client_message"]["message_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn has_response_for(frames: &[Value], id: &RpcId) -> bool {
    frames.iter().any(|frame| {
        let is_response = |entry: &Value| {
            entry.get("id") == Some(&id.value())
                && (entry.get("result").is_some() || entry.get("error").is_some())
        };
        frame
            .as_array()
            .map_or_else(|| is_response(frame), |xs| xs.iter().any(is_response))
    })
}

impl AfterCommitPrefix {
    /// This does not call the actor's `items()`; that actor is intentionally
    /// paused. Only this rig's validated on-disk history is read.
    pub async fn capture(
        rig: &PromptRig,
        ledger: &RpcLedger,
        id: &RpcId,
        before: &PromptSuccessSnapshot,
    ) -> Result<Self, EvidenceError> {
        let gateway = rig.gateway();
        if rig.protocol_flavor() != acp::ProtocolFlavor::V2 {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        if before.lifecycle.connection != gateway.connection_id() {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        let cell = gateway
            .lifecycle()
            .session(&before.session)
            .ok_or(EvidenceError::LifecycleSnapshotUnavailable)?;
        let root = std::fs::canonicalize(&rig.history_root)
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let path = std::fs::canonicalize(&before.path)
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let file = std::fs::symlink_metadata(&before.path)
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        if rig.trace().closed
            || gateway.control().termination().is_some()
            || negotiated_protocol(&sent, received) != Some(2)
            || !ledger.direction_matches(Direction::ClientToAgent, &sent)
            || !ledger.direction_matches(Direction::AgentToClient, received)
            || !rig.observed_complete_frames()
            || before.lifecycle.sessions != 1
            || before.lifecycle.histories.len() != 1
            || before.submits != 0
            || !before.owners_and_transport_retired()
            || !before_insert_bootstrap(before)
            || cell.handle().session_id() != before.native
            || cell.handle().session_path() != before.path
            || !path.starts_with(root)
            || !file.file_type().is_file()
            || before.lifecycle.sent_frames != 2
            || sent.len() != before.lifecycle.sent_frames + 3
            || has_response_for(received, id)
            || gateway
                .control()
                .admitted_response(&agent_client_protocol::response_admit_key(&id.schema_id()))
                .is_some()
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let request = &sent[before.lifecycle.sent_frames];
        let cancel = &sent[before.lifecycle.sent_frames + 1];
        let barrier = &sent[before.lifecycle.sent_frames + 2];
        let barrier_id = barrier
            .get("id")
            .and_then(rpc_id)
            .ok_or(EvidenceError::LiveInputNotProven)?;
        if request["id"] != id.value()
            || request["method"] != "session/prompt"
            || request["params"]["sessionId"] != before.session
            || v2::ClientRequest::parse_message("session/prompt", &request["params"]).is_err()
            || cancel["method"] != "$/cancel_request"
            || cancel.get("id").is_some()
            || cancel["params"]["requestId"] != id.value()
            || barrier["method"] != "session/list"
            || barrier_id == *id
        {
            return Err(EvidenceError::LiveInputNotProven);
        }
        let (_, barrier_reply) = ledger.selected_exchange(
            &MethodKey::new(2, "agent", "session/list", "request"),
            &barrier_id,
        )?;
        if !barrier_reply["result"]["sessions"].is_array()
            || !response_in_window(
                received,
                before.lifecycle.received_frames,
                received.len(),
                &barrier_reply,
            )
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        confirm_written(&gateway, &barrier_id).await?;
        let snapshot = LifecycleSnapshot::capture_bound_root(
            rig,
            std::slice::from_ref(&before.session),
            &rig.history_root,
        )
        .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let old = before
            .lifecycle
            .histories
            .get(&before.path)
            .ok_or(EvidenceError::LifecycleSnapshotUnavailable)?;
        let rows = snapshot
            .histories
            .get(&before.path)
            .ok_or(EvidenceError::LifecycleSnapshotUnavailable)?;
        let text = request["params"]["prompt"]
            .as_array()
            .filter(|blocks| blocks.len() == 1 && blocks[0]["type"] == "text")
            .and_then(|blocks| blocks[0]["text"].as_str())
            .filter(|text| !text.is_empty())
            .ok_or(EvidenceError::WrongOutcome)?;
        let message_id = committed_prefix_id(old, rows, text).ok_or(EvidenceError::WrongOutcome)?;
        if snapshot.connection != gateway.connection_id()
            || snapshot.sessions != 1
            || snapshot.histories.len() != 1
            || snapshot.native(&before.session) != Some(before.native.as_str())
            || has_response_for(&rig.trace().frames, id)
            || gateway
                .control()
                .admitted_response(&agent_client_protocol::response_admit_key(&id.schema_id()))
                .is_some()
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        Ok(Self {
            connection: gateway.connection_id(),
            session: before.session.clone(),
            native: before.native.clone(),
            path: before.path.clone(),
            id: id.clone(),
            barrier_id,
            message_id,
            rows: rows.clone(),
            received: received.len(),
            sent: sent.len(),
        })
    }

    /// A duplicate of the actually observed committed user must not qualify.
    pub fn rejects_duplicate_user_control(&self, before: &PromptSuccessSnapshot) -> bool {
        let Some(old) = before.lifecycle.histories.get(&before.path) else {
            return false;
        };
        let Some(last) = self.rows.last() else {
            return false;
        };
        let Some(text) = last["content"].as_str() else {
            return false;
        };
        let mut duplicated = self.rows.clone();
        duplicated.push(last.clone());
        committed_prefix_id(old, &duplicated, text).is_none()
    }

    /// Negative control: substitute the session from an independent real rig.
    pub fn with_foreign_session_for_control(
        &self,
        other: &PromptSuccessSnapshot,
    ) -> Result<Self, EvidenceError> {
        if self.connection == other.lifecycle.connection || self.session == other.session {
            return Err(EvidenceError::WrongConnection);
        }
        let mut wrong = self.clone();
        wrong.session.clone_from(&other.session);
        Ok(wrong)
    }

    /// Negative control: substitute the actual later prompt's message ID.
    pub fn with_followup_message_for_control(
        &self,
        rig: &PromptRig,
        ledger: &RpcLedger,
        settled: &PromptSuccessSnapshot,
    ) -> Result<Self, EvidenceError> {
        if self.connection != rig.gateway().connection_id() || settled.session != self.session {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let id = sent
            .get(settled.lifecycle.sent_frames)
            .and_then(|frame| frame.get("id"))
            .and_then(rpc_id)
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let (_, response) = ledger.selected_exchange(
            &MethodKey::new(2, "agent", "session/prompt", "request"),
            &id,
        )?;
        let message = response["result"]["messageId"]
            .as_str()
            .filter(|value| !value.is_empty() && *value != self.message_id)
            .ok_or(EvidenceError::WrongOutcome)?;
        let mut wrong = self.clone();
        wrong.message_id = message.to_owned();
        Ok(wrong)
    }
}

#[derive(Clone)]
pub struct AfterCommitReply {
    connection: acp::ConnectionId,
    id: RpcId,
    written: WrittenProof,
    received: usize,
}

impl AfterCommitReply {
    pub async fn capture(
        rig: &PromptRig,
        ledger: &RpcLedger,
        prefix: &AfterCommitPrefix,
    ) -> Result<Self, EvidenceError> {
        let gateway = rig.gateway();
        if prefix.connection != gateway.connection_id() {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if rig.trace().closed
            || gateway.control().termination().is_some()
            || rig.protocol_flavor() != acp::ProtocolFlavor::V2
            || negotiated_protocol(&sent, received) != Some(2)
            || !ledger.direction_matches(Direction::ClientToAgent, &sent)
            || !ledger.direction_matches(Direction::AgentToClient, received)
            || !rig.observed_complete_frames()
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        let (_, response) = ledger.selected_exchange(
            &MethodKey::new(2, "agent", "session/prompt", "request"),
            &prefix.id,
        )?;
        if response.get("error").is_some()
            || response["result"]["messageId"] != prefix.message_id
            || serde_json::from_value::<v2::PromptResponse>(response["result"].clone()).is_err()
            || !response_in_window(received, prefix.received, received.len(), &response)
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let written = confirm_written(&gateway, &prefix.id).await?;
        if !legacy_receipt_matches(&gateway, &prefix.id, &written)
            || rig.trace().closed
            || gateway.control().termination().is_some()
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        Ok(Self {
            connection: gateway.connection_id(),
            id: prefix.id.clone(),
            written,
            received: received.len(),
        })
    }

    /// Substitute the other *actual* response receipt only as a rejection
    /// control; this does not simulate a physical writer failure.
    pub async fn with_barrier_written_for_control(
        &self,
        rig: &PromptRig,
        prefix: &AfterCommitPrefix,
    ) -> Result<Self, EvidenceError> {
        if self.connection != prefix.connection || self.id == prefix.barrier_id {
            return Err(EvidenceError::WrongConnection);
        }
        let mut other = self.clone();
        other.written = confirm_written(&rig.gateway(), &prefix.barrier_id).await?;
        Ok(other)
    }
}

/// One branch only. This is deliberately not an `Observed` and cannot by
/// itself register the full Cancel dimension.
#[derive(Clone)]
pub struct AfterCommitEvidence {
    prefix: AfterCommitPrefix,
    reply: AfterCommitReply,
    sessions_before: usize,
    sessions_after: usize,
    histories_before: usize,
    histories_after: usize,
    submits: [u32; 4],
}

#[derive(Debug)]
pub enum AfterCommitFailure {
    Capture,
    RigBoundary,
    Identity,
    BeforeState,
    Windows,
    ActiveState,
    Original,
    Cancel,
    Settled,
    Followup,
    Close,
    Retired,
}

#[derive(Clone, Copy)]
pub struct AfterCommitStates<'a> {
    pub before: &'a PromptSuccessSnapshot,
    pub active: &'a PromptSuccessSnapshot,
    pub settled: &'a PromptSuccessSnapshot,
    pub next: &'a PromptSuccessSnapshot,
}

impl AfterCommitEvidence {
    pub fn is_bound(&self) -> bool {
        self.prefix.connection == self.reply.connection && self.prefix.id == self.reply.id
    }

    pub fn validate_cancel_input(
        rig: &PromptRig,
        prefix: &AfterCommitPrefix,
    ) -> Result<(), AfterCommitFailure> {
        let sent = rig
            .captured_sent_frames()
            .ok_or(AfterCommitFailure::Cancel)?;
        let cancel = sent.get(prefix.sent).ok_or(AfterCommitFailure::Cancel)?;
        if prefix.connection != rig.gateway().connection_id()
            || cancel["method"] != "session/cancel"
            || cancel.get("id").is_some()
            || cancel["params"]["sessionId"] != prefix.session
        {
            return Err(AfterCommitFailure::Cancel);
        }
        Ok(())
    }

    pub fn validate_cancelled_idle(
        rig: &PromptRig,
        prefix: &AfterCommitPrefix,
        active: &PromptSuccessSnapshot,
        settled: &PromptSuccessSnapshot,
    ) -> Result<(), AfterCommitFailure> {
        let received = &rig.trace().frames;
        if prefix.connection != rig.gateway().connection_id()
            || !received
                .get(active.lifecycle.received_frames..settled.lifecycle.received_frames)
                .is_some_and(|window| {
                    window.iter().any(|frame| {
                        frame["method"] == "session/update"
                            && frame["params"]["sessionId"] == prefix.session
                            && frame["params"]["update"]["sessionUpdate"] == "state_update"
                            && frame["params"]["update"]["state"] == "idle"
                            && frame["params"]["update"]["stopReason"] == "cancelled"
                    })
                })
        {
            return Err(AfterCommitFailure::Cancel);
        }
        Ok(())
    }

    pub fn validate_retirement(
        rig: &PromptRig,
        prefix: &AfterCommitPrefix,
        next: &PromptSuccessSnapshot,
    ) -> Result<(), AfterCommitFailure> {
        let gateway = rig.gateway();
        let retired = rig
            .prompt_retired_snapshot(&prefix.session)
            .map_err(|_| AfterCommitFailure::Retired)?;
        if gateway.lifecycle().session(&prefix.session).is_some()
            || retired.lifecycle.connection != gateway.connection_id()
            || retired.lifecycle.histories != next.lifecycle.histories
            || retired.submits != 2
            || !retired.all_owners_and_credits_retired()
        {
            return Err(AfterCommitFailure::Retired);
        }
        Ok(())
    }

    pub async fn validate(
        rig: &PromptRig,
        ledger: &RpcLedger,
        prefix: AfterCommitPrefix,
        reply: AfterCommitReply,
        states: AfterCommitStates<'_>,
    ) -> Result<Self, AfterCommitFailure> {
        use AfterCommitFailure as Reject;
        let AfterCommitStates {
            before,
            active,
            settled,
            next,
        } = states;
        macro_rules! require {
            ($test:expr, $reason:ident) => {
                if !$test {
                    return Err(Reject::$reason);
                }
            };
        }
        let gateway = rig.gateway();
        let sent = rig.captured_sent_frames().ok_or(Reject::Capture)?;
        let received = &rig.trace().frames;
        ledger.validate().map_err(|_| Reject::Capture)?;
        require!(
            rig.protocol_flavor() == acp::ProtocolFlavor::V2
                && negotiated_protocol(&sent, received) == Some(2)
                && ledger.direction_matches(Direction::ClientToAgent, &sent)
                && ledger.direction_matches(Direction::AgentToClient, received)
                && rig.observed_complete_frames()
                && rig.observed_clean_eof()
                && gateway.control().termination()
                    == Some(agent_client_protocol::TransportTermination::Closed)
                && prefix.connection == gateway.connection_id()
                && reply.connection == gateway.connection_id()
                && prefix.id == reply.id
                && legacy_receipt_matches(&gateway, &reply.id, &reply.written),
            RigBoundary
        );
        for snapshot in [before, active, settled, next] {
            require!(
                snapshot.lifecycle.connection == gateway.connection_id()
                    && snapshot.session == prefix.session
                    && snapshot.native == prefix.native
                    && snapshot.path == prefix.path
                    && snapshot.lifecycle.sessions == 1
                    && snapshot.lifecycle.native(&prefix.session) == Some(prefix.native.as_str())
                    && snapshot.lifecycle.negotiated.generation
                        == before.lifecycle.negotiated.generation
                    && snapshot.lifecycle.negotiated.capabilities
                        == before.lifecycle.negotiated.capabilities,
                Identity
            );
        }
        require!(
            before_insert_bootstrap(before)
                && before.submits == 0
                && before.owners_and_transport_retired(),
            BeforeState
        );
        let (request, response) = ledger
            .selected_exchange(
                &MethodKey::new(2, "agent", "session/prompt", "request"),
                &prefix.id,
            )
            .map_err(|_| Reject::Original)?;
        let active_rows = active
            .lifecycle
            .histories
            .get(&active.path)
            .ok_or(Reject::ActiveState)?;
        require!(
            active.submits == 1
                && active.active == 1
                && active.turn.is_some()
                && active.lifecycle.negotiated.prompt_leases == 1
                && active.lifecycle.negotiated.reverse == 0
                && active_rows.starts_with(&prefix.rows)
                && busy_fork_admitted_user(active, &request, &response)
                && response["result"]["messageId"] == prefix.message_id
                && response_in_window(received, prefix.received, reply.received, &response),
            ActiveState
        );
        require!(
            before.lifecycle.sent_frames + 3 == prefix.sent
                && active.lifecycle.sent_frames == prefix.sent
                && settled.lifecycle.sent_frames == prefix.sent + 1
                && next.lifecycle.sent_frames == settled.lifecycle.sent_frames + 1
                && sent.len() == next.lifecycle.sent_frames + 1
                && before.lifecycle.received_frames < prefix.received
                && prefix.received < reply.received
                && reply.received <= active.lifecycle.received_frames
                && active.lifecycle.received_frames < settled.lifecycle.received_frames
                && settled.lifecycle.received_frames < next.lifecycle.received_frames
                && next.lifecycle.received_frames <= received.len(),
            Windows
        );
        Self::validate_cancel_input(rig, &prefix)?;
        Self::validate_cancelled_idle(rig, &prefix, active, settled)?;
        let settled_rows = settled
            .lifecycle
            .histories
            .get(&settled.path)
            .ok_or(Reject::Settled)?;
        // This fixture cancels before the first delta. Recording the interruption
        // upgrades the V3 header and appends exactly one marker to both histories.
        let marker = protocol::ConversationItem::TurnAborted(protocol::TurnAbortedItem {
            reason: "cancelled".into(),
        });
        require!(
            settled.submits == 1
                && settled.owners_and_transport_retired()
                && settled.items.strip_prefix(active.items.as_slice())
                    == Some(std::slice::from_ref(&marker))
                && active_rows.first() == Some(&json!({"schema_version": 3}))
                && settled_rows.first() == Some(&json!({"schema_version": 4}))
                && settled_rows[1..].strip_prefix(&active_rows[1..])
                    == Some(std::slice::from_ref(
                        &json!({"type": "turn_aborted", "reason": "cancelled"})
                    ))
                && busy_fork_admitted_user(settled, &request, &response),
            Settled
        );
        let followup = sent
            .get(settled.lifecycle.sent_frames)
            .ok_or(Reject::Followup)?;
        let followup_id = followup
            .get("id")
            .and_then(rpc_id)
            .ok_or(Reject::Followup)?;
        let (followup_request, followup_response) = ledger
            .selected_exchange(
                &MethodKey::new(2, "agent", "session/prompt", "request"),
                &followup_id,
            )
            .map_err(|_| Reject::Followup)?;
        let next_rows = next
            .lifecycle
            .histories
            .get(&next.path)
            .ok_or(Reject::Followup)?;
        require!(
            &followup_request == followup
                && followup["params"]["sessionId"] == prefix.session
                && v2::ClientRequest::parse_message("session/prompt", &followup["params"]).is_ok()
                && serde_json::from_value::<v2::PromptResponse>(
                    followup_response["result"].clone()
                )
                .is_ok()
                && busy_fork_admitted_user(next, &followup_request, &followup_response)
                && next.submits == 2
                && next.owners_and_transport_retired()
                && next.items.starts_with(&settled.items)
                && next_rows.starts_with(settled_rows)
                && response_in_window(
                    received,
                    settled.lifecycle.received_frames,
                    next.lifecycle.received_frames,
                    &followup_response
                )
                && received
                    .get(settled.lifecycle.received_frames..next.lifecycle.received_frames)
                    .is_some_and(|window| window.iter().any(|frame| frame["method"]
                        == "session/update"
                        && frame["params"]["sessionId"] == prefix.session
                        && frame["params"]["update"]["sessionUpdate"] == "state_update"
                        && frame["params"]["update"]["state"] == "idle"
                        && frame["params"]["update"]["stopReason"] == "end_turn")),
            Followup
        );
        confirm_written(&gateway, &followup_id)
            .await
            .map_err(|_| Reject::Followup)?;
        let close = sent.get(next.lifecycle.sent_frames).ok_or(Reject::Close)?;
        let close_id = close.get("id").and_then(rpc_id).ok_or(Reject::Close)?;
        let (close_request, close_response) = ledger
            .selected_exchange(
                &MethodKey::new(2, "agent", "session/close", "request"),
                &close_id,
            )
            .map_err(|_| Reject::Close)?;
        require!(
            &close_request == close
                && close["params"]["sessionId"] == prefix.session
                && close_response["result"].is_object()
                && response_in_window(
                    received,
                    next.lifecycle.received_frames,
                    received.len(),
                    &close_response
                ),
            Close
        );
        confirm_written(&gateway, &close_id)
            .await
            .map_err(|_| Reject::Close)?;
        Self::validate_retirement(rig, &prefix, next)?;
        Ok(Self {
            prefix,
            reply,
            sessions_before: before.lifecycle.sessions,
            sessions_after: settled.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: settled.lifecycle.histories.len(),
            submits: [
                before.submits,
                active.submits,
                settled.submits,
                next.submits,
            ],
        })
    }
}

#[derive(Clone)]
pub struct PromptSuccessCase {
    pub method: MethodKey,
    pub id: RpcId,
    pub session: String,
    pub before: PromptSuccessSnapshot,
    pub after: PromptSuccessSnapshot,
    pub followup: RpcId,
    pub followup_after: PromptSuccessSnapshot,
    pub close: Option<RpcId>,
    pub retired: Option<PromptRetiredSnapshot>,
}

#[derive(Clone, PartialEq)]
pub struct PromptRetiredSnapshot {
    lifecycle: LifecycleSnapshot,
    submits: u32,
    active: u32,
    content_bytes: usize,
    outbox_bytes: usize,
    queued_items: usize,
    queued_bytes: usize,
    dispatches: usize,
}

impl PromptRig {
    pub fn prompt_retired_snapshot(
        &self,
        session: &str,
    ) -> Result<PromptRetiredSnapshot, EvidenceError> {
        let gateway = self.gateway();
        let counts = self.sampler_counts();
        let transport = gateway.control().snapshot();
        Ok(PromptRetiredSnapshot {
            lifecycle: LifecycleSnapshot::capture_bound_root(
                self,
                &[session.into()],
                &self.history_root,
            )
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?,
            submits: counts.submits,
            active: counts.active_requests,
            content_bytes: gateway.content_bytes(),
            outbox_bytes: gateway.outbox().queued_bytes(),
            queued_items: transport.internal_queued_items,
            queued_bytes: transport.internal_queued_bytes,
            dispatches: transport.active_dispatches,
        })
    }
}

impl PromptRetiredSnapshot {
    pub fn retirement_counts(&self) -> [usize; 10] {
        [
            self.active as usize,
            self.lifecycle.sessions,
            self.lifecycle.negotiated.prompt_leases,
            self.lifecycle.negotiated.reverse,
            self.content_bytes,
            self.outbox_bytes,
            self.queued_items,
            self.queued_bytes,
            self.dispatches,
            self.submits as usize,
        ]
    }

    pub fn all_owners_and_credits_retired(&self) -> bool {
        self.lifecycle.sessions == 0
            && self.active == 0
            && self.lifecycle.negotiated.prompt_leases == 0
            && self.lifecycle.negotiated.reverse == 0
            && self.content_bytes == 0
            && self.outbox_bytes == 0
            && self.queued_items == 0
            && self.queued_bytes == 0
            && self.dispatches == 0
    }
}

fn prompt_success_history_matches(
    before: &PromptSuccessSnapshot,
    after: &PromptSuccessSnapshot,
    request: &Value,
    actual_updates: &[Value],
) -> bool {
    let Some(text) = request["params"]["prompt"]
        .as_array()
        .filter(|blocks| blocks.len() == 1 && blocks[0]["type"] == "text")
        .and_then(|blocks| blocks[0]["text"].as_str())
        .filter(|text| !text.is_empty())
    else {
        return false;
    };
    if !after.items.starts_with(&before.items) {
        return false;
    }
    let appended = &after.items[before.items.len()..];
    let users: Vec<_> = appended
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::User(user) => Some(user),
            _ => None,
        })
        .collect();
    let assistants: Vec<_> = appended
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .collect();
    if users.len() != 1
        || users[0].content != text
        || assistants.len() != 1
        || assistants[0].content.is_empty()
        || !assistants[0].tool_calls.is_empty()
    {
        return false;
    }
    let Some(old) = before.lifecycle.histories.get(&before.path) else {
        return false;
    };
    let Some(new) = after.lifecycle.histories.get(&after.path) else {
        return false;
    };
    if !new.starts_with(old) {
        return false;
    }
    let appended = &new[old.len()..];
    let durable_users: Vec<_> = appended
        .iter()
        .filter(|row| row["type"] == "user")
        .collect();
    let durable_assistants: Vec<_> = appended
        .iter()
        .filter(|row| row["type"] == "assistant")
        .collect();
    durable_users.len() == 1
        && durable_users[0]["content"] == text
        && durable_assistants.len() == 1
        && durable_assistants[0]["content"] == assistants[0].content
        && actual_updates.iter().any(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == before.session
                && frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && frame["params"]["update"]["content"]["type"] == "text"
                && frame["params"]["update"]["content"]["text"] == assistants[0].content
        })
}

impl Observed {
    pub async fn prompt_success_written(
        rig: &PromptRig,
        ledger: &RpcLedger,
        case: PromptSuccessCase,
    ) -> Result<Self, EvidenceError> {
        let method = MethodKey::new(1, "agent", "session/prompt", "request");
        if rig.protocol_flavor() != acp::ProtocolFlavor::V1 || case.method != method {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let gateway = rig.gateway();
        let transport = gateway.control().snapshot();
        if rig.sampler_counts().active_requests != 0
            || gateway.pending_prompt_leases() != 0
            || gateway.pending_reverse_requests() != 0
            || transport.internal_queued_items != 0
            || transport.internal_queued_bytes != 0
            || transport.active_dispatches != 0
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let before = &case.before;
        let after = &case.after;
        let next = &case.followup_after;
        let retired = case
            .retired
            .as_ref()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        let observer = rig
            .observer_retirement
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        for snapshot in [before, after, next] {
            if snapshot.lifecycle.connection != gateway.connection_id() {
                return Err(EvidenceError::WrongConnection);
            }
        }
        if retired.lifecycle.connection != gateway.connection_id()
            || observer.connection != gateway.connection_id()
        {
            return Err(EvidenceError::WrongConnection);
        }
        let wrong_effect = || EvidenceError::WrongEffect {
            effect: "PromptSucceeded".into(),
            sessions_before: before.lifecycle.sessions,
            sessions_after: after.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: after.lifecycle.histories.len(),
        };
        if !before.owners_and_transport_retired()
            || !after.owners_and_transport_retired()
            || !next.owners_and_transport_retired()
            || !retired.all_owners_and_credits_retired()
            || observer.counts
                != (PromptSamplerCounts {
                    submits: 2,
                    active_requests: 0,
                })
            || observer.content_before_drop == 0
            || observer.content_after_drop != 0
            || retired.submits != 2
            || !PromptSuccessSnapshot::sampler_effect_matches(before, after, next)
        {
            return Err(wrong_effect());
        }
        let current = rig.prompt_retired_snapshot(&case.session)?;
        if current != *retired {
            return Err(wrong_effect());
        }
        if !rig.observed_clean_eof()
            || gateway.control().termination()
                != Some(agent_client_protocol::TransportTermination::Closed)
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        for snapshot in [before, after, next] {
            if snapshot.session != case.session
                || snapshot.native != before.native
                || snapshot.path != before.path
                || snapshot.lifecycle.sessions != 1
                || snapshot.lifecycle.native(&case.session) != Some(before.native.as_str())
                || snapshot.lifecycle.histories.len() != 1
                || snapshot.lifecycle.negotiated != before.lifecycle.negotiated
            {
                return Err(wrong_effect());
            }
        }
        if retired.lifecycle.native(&case.session).is_some()
            || retired.lifecycle.histories != next.lifecycle.histories
            || retired.lifecycle.negotiated != before.lifecycle.negotiated
        {
            return Err(wrong_effect());
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if negotiated_protocol(&sent, received) != Some(1) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let (request, response) = ledger.selected_exchange(&method, &case.id)?;
        let (next_request, next_response) = ledger.selected_exchange(&method, &case.followup)?;
        let close_id = case
            .close
            .as_ref()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        let (close_request, close_response) = ledger.selected_exchange(
            &MethodKey::new(1, "agent", "session/close", "request"),
            close_id,
        )?;
        let sent_index = |frame: &Value| {
            sent.iter()
                .position(|f| f == frame)
                .ok_or(EvidenceError::LiveSequenceNotProven)
        };
        let received_index = |frame: &Value| {
            received
                .iter()
                .position(|f| f == frame)
                .ok_or(EvidenceError::LiveSequenceNotProven)
        };
        let first_response = received_index(&response)?;
        let next_response_index = received_index(&next_response)?;
        let close_response_index = received_index(&close_response)?;
        if before.lifecycle.sent_frames != sent_index(&request)?
            || after.lifecycle.sent_frames != before.lifecycle.sent_frames + 1
            || sent_index(&next_request)? != after.lifecycle.sent_frames
            || next.lifecycle.sent_frames != after.lifecycle.sent_frames + 1
            || sent_index(&close_request)? != next.lifecycle.sent_frames
            || retired.lifecycle.sent_frames != next.lifecycle.sent_frames + 1
            || retired.lifecycle.sent_frames != sent.len()
            || before.lifecycle.received_frames > first_response
            || after.lifecycle.received_frames <= first_response
            || after.lifecycle.received_frames > next_response_index
            || next.lifecycle.received_frames <= next_response_index
            || next.lifecycle.received_frames > close_response_index
            || retired.lifecycle.received_frames <= close_response_index
            || retired.lifecycle.received_frames != received.len()
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        for (request, response) in [(&request, &response), (&next_request, &next_response)] {
            if v1::ClientRequest::parse_message("session/prompt", &request["params"]).is_err()
                || request["params"]["sessionId"] != case.session
                || response.get("error").is_some()
            {
                return Err(EvidenceError::WrongOutcome);
            }
            let typed: v1::PromptResponse = serde_json::from_value(response["result"].clone())
                .map_err(|_| EvidenceError::WrongOutcome)?;
            if typed.stop_reason != v1::StopReason::EndTurn {
                return Err(EvidenceError::WrongOutcome);
            }
        }
        if close_request["params"]["sessionId"] != case.session
            || close_response.get("error").is_some()
            || !close_response["result"].is_object()
        {
            return Err(EvidenceError::WrongOutcome);
        }
        if !prompt_success_history_matches(
            before,
            after,
            &request,
            &received[before.lifecycle.received_frames..first_response],
        ) || !prompt_success_history_matches(
            after,
            next,
            &next_request,
            &received[after.lifecycle.received_frames..next_response_index],
        ) {
            return Err(wrong_effect());
        }
        let written = confirm_written(&gateway, &case.id).await?;
        let followup_written = confirm_written(&gateway, &case.followup).await?;
        let close_written = confirm_written(&gateway, close_id).await?;
        Ok(Self {
            method,
            dimension: Dimension::Success,
            case_id: "same-rig-v1-prompt-success".into(),
            id: case.id,
            outcome: ResponseExpectation::Success,
            proof: ResponseProof::Written(written),
            effect: ObservedEffect::PromptSucceeded {
                followup: case.followup,
                followup_written,
                close_written,
                content_bytes: [
                    before.content_bytes,
                    after.content_bytes,
                    next.content_bytes,
                    observer.content_before_drop,
                    retired.content_bytes,
                ],
            },
            sessions_before: 1,
            sessions_after: 1,
            histories_before: 1,
            histories_after: 1,
        })
    }

    pub async fn prompt_rejection_written(
        rig: &PromptRig,
        ledger: &RpcLedger,
        case: PromptRejectionCase,
    ) -> Result<Self, EvidenceError> {
        let expected_method = MethodKey::new(
            rig.protocol_flavor().version(),
            "agent",
            "session/prompt",
            "request",
        );
        if case.method != expected_method {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let expected_code = match case.dimension {
            Dimension::UnknownResource => -32002,
            Dimension::InvalidParams => -32602,
            Dimension::IllegalState => -32600,
            _ => return Err(EvidenceError::UnsupportedEffectProof),
        };
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        if negotiated_protocol(&sent, &rig.trace().frames) != Some(case.method.version) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, &rig.trace().frames)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let (request, response) = ledger.selected_exchange(&case.method, &case.id)?;
        if response.get("result").is_some() || response["error"]["code"] != expected_code {
            return Err(EvidenceError::WrongOutcome);
        }
        let before = &case.before;
        let after = &case.after;
        let current = rig.prompt_snapshot(&before.session, &before.missing);
        if before.connection != rig.gateway().connection_id()
            || after.connection != before.connection
        {
            return Err(EvidenceError::WrongConnection);
        }
        let req_index = sent
            .iter()
            .position(|f| f == &request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let response_index = rig
            .trace()
            .frames
            .iter()
            .position(|f| f == &response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        if before.sent != req_index
            || after.sent != req_index + 1
            || before.received > response_index
            || after.received <= response_index
            || after.received > current.received
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        let overlapping = case.dimension == Dimension::IllegalState;
        let prior = u32::from(overlapping);
        if before.session != after.session
            || before.history != after.history
            || before.sessions != 1
            || after.sessions != 1
            || current.sessions != 1
            || before.submits != prior
            || after.submits != prior
            || before.active != prior
            || after.active != prior
            || before.turn.is_some() != overlapping
            || before.turn != after.turn
            || before.leases != prior as usize
            || after.leases != prior as usize
            || before.reverse != 0
            || after.reverse != 0
            || current.active != 0
            || current.turn.is_some()
            || current.leases != 0
            || current.reverse != 0
            || current.submits != prior + 1
        {
            return Err(EvidenceError::WrongEffect {
                effect: "PromptRejected".into(),
                sessions_before: before.sessions,
                sessions_after: after.sessions,
                histories_before: 1,
                histories_after: 1,
            });
        }
        let valid_params = match case.method.version {
            1 => v1::ClientRequest::parse_message("session/prompt", &request["params"]).is_ok(),
            2 => v2::ClientRequest::parse_message("session/prompt", &request["params"]).is_ok(),
            _ => false,
        };
        match case.dimension {
            Dimension::UnknownResource
                if valid_params
                    && before.absent
                    && after.absent
                    && before.missing == after.missing
                    && request["params"]["sessionId"] == before.missing => {}
            Dimension::InvalidParams
                if !valid_params && request["params"]["sessionId"] == before.session => {}
            Dimension::IllegalState
                if valid_params && request["params"]["sessionId"] == before.session => {}
            _ => return Err(EvidenceError::ResourceAbsenceNotProven),
        }
        if overlapping {
            let active_id = case
                .active_request
                .as_ref()
                .ok_or(EvidenceError::UnsupportedEffectProof)?;
            let (active_request, active_response) =
                ledger.selected_exchange(&case.method, active_id)?;
            let active_index = sent
                .iter()
                .position(|f| f == &active_request)
                .ok_or(EvidenceError::LiveSequenceNotProven)?;
            if active_index + 1 != before.sent
                || active_request["params"]["sessionId"] != before.session
                || active_response.get("error").is_some()
                || active_response.get("result").is_none()
            {
                return Err(EvidenceError::LiveSequenceNotProven);
            }
            let active_text = active_request["params"]["prompt"][0]["text"]
                .as_str()
                .ok_or(EvidenceError::UnsupportedEffectProof)?;
            let rows: Vec<Value> = std::str::from_utf8(&before.history)
                .map_err(|_| EvidenceError::UnsupportedEffectProof)?
                .lines()
                .map(serde_json::from_str)
                .collect::<Result<_, _>>()
                .map_err(|_| EvidenceError::UnsupportedEffectProof)?;
            if rows
                .iter()
                .filter(|r| r["type"] == "user" && r["content"] == active_text)
                .count()
                != 1
            {
                return Err(EvidenceError::UnsupportedEffectProof);
            }
            if case.method.version == 1 && active_response["result"]["stopReason"] != "end_turn" {
                return Err(EvidenceError::WrongOutcome);
            }
            if case.method.version == 2 {
                let cell = rig.gateway().lifecycle().session(&before.session).unwrap();
                let items = cell
                    .handle()
                    .items()
                    .await
                    .map_err(|_| EvidenceError::UnsupportedEffectProof)?;
                if !items.iter().any(|item| matches!(item, protocol::ConversationItem::User(user) if user.content == active_text && user.client_message.as_ref().is_some_and(|m| active_response["result"]["messageId"] == m.message_id))) { return Err(EvidenceError::WrongOutcome); }
            }
            confirm_written(&rig.gateway(), active_id).await?;
        } else if case.active_request.is_some() {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        let followup = case.followup.ok_or(EvidenceError::UnsupportedEffectProof)?;
        let (next_request, next_response) = ledger.selected_exchange(&case.method, &followup)?;
        let next_index = sent
            .iter()
            .position(|f| f == &next_request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        if next_index < after.sent
            || next_request["params"]["sessionId"] != before.session
            || next_response.get("error").is_some()
            || next_response.get("result").is_none()
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        let text = next_request["params"]["prompt"][0]["text"]
            .as_str()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        let rows: Vec<Value> = std::str::from_utf8(&current.history)
            .map_err(|_| EvidenceError::UnsupportedEffectProof)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .map_err(|_| EvidenceError::UnsupportedEffectProof)?;
        let users: Vec<_> = rows
            .iter()
            .filter(|r| r["type"] == "user" && r["content"] == text)
            .collect();
        if users.len() != 1 || !current.history.starts_with(&after.history) {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        if case.method.version == 1 && next_response["result"]["stopReason"] != "end_turn" {
            return Err(EvidenceError::WrongOutcome);
        }
        if case.method.version == 2 {
            let message_id = next_response["result"]["messageId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(EvidenceError::WrongOutcome)?;
            let cell = rig.gateway().lifecycle().session(&before.session).unwrap();
            let items = cell
                .handle()
                .items()
                .await
                .map_err(|_| EvidenceError::UnsupportedEffectProof)?;
            if !items.iter().any(|item| matches!(item, protocol::ConversationItem::User(user) if user.content == text && user.client_message.as_ref().is_some_and(|m| m.message_id == message_id))) { return Err(EvidenceError::WrongOutcome); }
            let next_response_index = rig
                .trace()
                .frames
                .iter()
                .position(|f| f == &next_response)
                .ok_or(EvidenceError::LiveSequenceNotProven)?;
            if !rig.trace().frames[next_response_index + 1..]
                .iter()
                .any(|f| {
                    f["method"] == "session/update"
                        && f["params"]["sessionId"] == before.session
                        && f["params"]["update"]["state"] == "idle"
                        && f["params"]["update"]["stopReason"] == "end_turn"
                })
            {
                return Err(EvidenceError::UnsupportedEffectProof);
            }
        }
        let proof = confirm_written(&rig.gateway(), &case.id).await?;
        let followup_written = confirm_written(&rig.gateway(), &followup).await?;
        Ok(Self {
            method: case.method,
            dimension: case.dimension,
            case_id: "same-rig-prompt-rejection".into(),
            id: case.id,
            outcome: ResponseExpectation::Error(expected_code),
            proof: ResponseProof::Written(proof),
            effect: ObservedEffect::PromptRejected {
                followup,
                followup_written,
                prior_submits: before.submits,
            },
            sessions_before: before.sessions,
            sessions_after: after.sessions,
            histories_before: 1,
            histories_after: 1,
        })
    }

    /// This proves the transition for an isolated, serial rig. The snapshots
    /// cannot attribute a concurrent out-of-band actor write to an RPC; callers
    /// must not share the rig or mutate its session between these snapshots.
    pub async fn config_model_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: ConfigModelCase,
    ) -> Result<Self, EvidenceError> {
        use base64::Engine;

        if rig.protocol_flavor() != acp::ProtocolFlavor::V1 {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let method = MethodKey::new(1, "agent", "session/set_model", "request");
        let (request, response) = ledger.selected_exchange(&method, &case.id)?;
        let model_id = request["params"]["modelId"]
            .as_str()
            .ok_or(EvidenceError::WrongOutcome)?;
        let encoded = model_id
            .strip_prefix("nb1:")
            .ok_or(EvidenceError::WrongOutcome)?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| EvidenceError::WrongOutcome)?;
        let (provider, model): (String, String) =
            serde_json::from_slice(&bytes).map_err(|_| EvidenceError::WrongOutcome)?;
        let open_key = MethodKey::new(1, "agent", "session/new", "request");
        let (open_request, open_response) = ledger.selected_exchange(&open_key, &case.open_id)?;
        let metadata = &open_response["result"]["_meta"]["tandrio"];
        let models = &metadata["models"];
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let open_sent = sent
            .iter()
            .position(|frame| frame == &open_request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let open_received = rig
            .trace()
            .frames
            .iter()
            .position(|frame| frame == &open_response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let routes = &case.before.config.routes;
        let mut selected = routes
            .iter()
            .filter(|route| route.route_name == provider && route.model_id == model);
        let route = selected.next().ok_or(EvidenceError::WrongOutcome)?;
        if selected.next().is_some()
            || !legacy_models_match_route(
                metadata,
                model_id,
                &case.before.config.route.route_name,
                &case.before.config.route.model_id,
            )
            || models["currentModelId"] == model_id
            || open_sent >= case.before.lifecycle.sent_frames
            || open_received >= case.before.lifecycle.received_frames
            || !legacy_extension_negotiated(&sent, &rig.trace().frames)
            || open_response["result"]["sessionId"].as_str()
                != Some(case.before.session_id.as_str())
            || request["params"]["sessionId"].as_str() != Some(case.before.session_id.as_str())
            || case.before.session_id != case.after.session_id
            || case.before.config.active_turn.is_some()
            || case.after.config.active_turn.is_some()
            || case.before.config.unavailable_providers.contains(&provider)
            || same_route(&case.before.config.route, &case.after.config.route)
            || !same_route(route, &case.after.config.route)
            || routes.len() != case.after.config.routes.len()
            || !routes
                .iter()
                .zip(&case.after.config.routes)
                .all(|(a, b)| same_route(a, b))
            || case.after.config.revision <= case.before.config.revision
            || case.before.config.mode != case.after.config.mode
            || case.before.config.compact_threshold != case.after.config.compact_threshold
            || case.before.config.unavailable_providers != case.after.config.unavailable_providers
            || case.after.config.context_window != route.endpoint.context_window
            || case.after.config.max_output != route.endpoint.max_completion_tokens
            || case.before.sidecar != case.after.sidecar
            || (case.before.sidecar.is_some()
                && (!sidecar_matches_config(&case.before) || !sidecar_matches_config(&case.after)))
            || serde_json::from_value::<acp::LegacySetModelResponse>(response["result"].clone())
                .is_err()
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: case.case_id,
                method,
                dimension: Dimension::Success,
                id: case.id,
                expectation: ResponseExpectation::Success,
                before: case.before.lifecycle.clone(),
                after: case.after.lifecycle.clone(),
                effect: LifecycleEffect::RouteChanged {
                    session_id: case.before.session_id.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    thinking: case.after.config.effort,
                },
            },
        )
        .await?;
        observed.effect = ObservedEffect::ConfigModel {
            session_id: case.before.session_id,
            provider,
            model,
            before_revision: case.before.config.revision,
            after_revision: case.after.config.revision,
        };
        Ok(observed)
    }

    /// As with model evidence, the fixed caller owns an isolated serial rig;
    /// these snapshots alone cannot attribute concurrent out-of-band writes.
    pub async fn config_mode_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: ConfigModeCase,
    ) -> Result<Self, EvidenceError> {
        if case.method == ConfigMethod::LegacyModel {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        let method = case.method.key(rig.protocol_flavor().version())?;
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: case.case_id,
                method: method.clone(),
                dimension: Dimension::Success,
                id: case.id.clone(),
                expectation: ResponseExpectation::Success,
                before: case.before.lifecycle.clone(),
                after: case.after.lifecycle.clone(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await?;
        let (request, response) = ledger.selected_exchange(&method, &case.id)?;
        let params = &request["params"];
        let value = match case.method {
            ConfigMethod::ConfigOption => &params["value"],
            ConfigMethod::LegacyMode => &params["modeId"],
            ConfigMethod::LegacyModel => return Err(EvidenceError::UnsupportedEffectProof),
        }
        .as_str()
        .ok_or(EvidenceError::WrongOutcome)?;
        let expected = match value {
            "default" => shell::PermissionMode::Default,
            "accept-edits" => shell::PermissionMode::AcceptEdits,
            "auto" => shell::PermissionMode::Auto,
            "bypass" => shell::PermissionMode::Bypass,
            _ => return Err(EvidenceError::WrongOutcome),
        };
        let (request_matches, response_matches) = match case.method {
            ConfigMethod::ConfigOption => (
                params["configId"] == "mode" && params["type"] == "id",
                config_mode_response_matches(&response, method.version, value),
            ),
            ConfigMethod::LegacyMode => (
                true,
                serde_json::from_value::<v1::SetSessionModeResponse>(response["result"].clone())
                    .is_ok(),
            ),
            ConfigMethod::LegacyModel => return Err(EvidenceError::UnsupportedEffectProof),
        };
        if !request_matches
            || params["sessionId"].as_str() != Some(case.before.session_id.as_str())
            || case.before.session_id != case.after.session_id
            || case.before.config.active_turn.is_some()
            || case.after.config.active_turn.is_some()
            || case.before.config.mode == expected
            || case.after.config.mode != expected
            || case.after.config.revision <= case.before.config.revision
            || !same_config_except_mode_and_revision(&case.before.config, &case.after.config)
            || !sidecar_matches_config(&case.after)
            || !response_matches
        {
            return Err(EvidenceError::WrongOutcome);
        }
        observed.effect = ObservedEffect::ConfigMode {
            session_id: case.before.session_id,
            before: case.before.config.mode,
            after: case.after.config.mode,
            before_revision: case.before.config.revision,
            after_revision: case.after.config.revision,
        };
        Ok(observed)
    }

    /// A v1-only typed legacy model rejection, bound to this rig's real frames and receipt.
    pub async fn legacy_model_rejection(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: LegacyRejectCase,
    ) -> Result<Self, EvidenceError> {
        let bad = || EvidenceError::WrongOutcome;
        if rig.protocol_flavor().version() != 1 {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let method = MethodKey::new(1, "agent", "session/set_model", "request");
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        if negotiated_protocol(&sent, received) != Some(1) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        let (request, response) = ledger.selected_exchange(&method, &case.id)?;
        let req_index = sent
            .iter()
            .position(|f| f == &request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let resp_index = received
            .iter()
            .position(|f| f == &response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let b = &case.before;
        let a = &case.after;
        if b.lifecycle.sent_frames != req_index
            || a.lifecycle.sent_frames != req_index + 1
            || b.lifecycle.received_frames > resp_index
            || a.lifecycle.received_frames <= resp_index
            || a.lifecycle.received_frames > received.len()
            || !ledger.prefix_is_settled(b.lifecycle.sent_frames, b.lifecycle.received_frames)
            || !ledger.prefix_is_settled(a.lifecycle.sent_frames, a.lifecycle.received_frames)
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        let gateway = rig.gateway();
        if b.lifecycle.connection != gateway.connection_id()
            || a.lifecycle.connection != gateway.connection_id()
        {
            return Err(EvidenceError::WrongConnection);
        }
        let current = ConfigModeSnapshot::capture(rig, &b.session_id)
            .await
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let same = |x: &ConfigModeSnapshot, y: &ConfigModeSnapshot| {
            x.session_id == y.session_id
                && x.lifecycle.same_state(&y.lifecycle)
                && x.lifecycle.negotiated == y.lifecycle.negotiated
                && x.config.mode == y.config.mode
                && x.config.revision == y.config.revision
                && same_config_except_mode_and_revision(&x.config, &y.config)
                && x.sidecar == y.sidecar
        };
        if !same(b, a)
            || !same(a, &current)
            || a.lifecycle.sent_frames != current.lifecycle.sent_frames
            || a.lifecycle.received_frames != current.lifecycle.received_frames
            || b.config.active_turn.is_some()
            || b.lifecycle.sessions != 1
            || b.lifecycle.native(&b.session_id).is_none()
        {
            return Err(bad());
        }
        let init: v1::InitializeRequest =
            serde_json::from_value(sent[0]["params"].clone()).map_err(|_| bad())?;
        let capabilities = serde_json::to_value(init.client_capabilities).map_err(|_| bad())?;
        if capabilities != b.lifecycle.negotiated.capabilities {
            return Err(bad());
        }
        let init_response = received
            .iter()
            .find(|f| f.get("id") == sent[0].get("id") && f.get("result").is_some())
            .ok_or_else(bad)?;
        let agent = &init_response["result"]["agentCapabilities"]["_meta"]["tandrio"];
        if agent["version"] != 1 || !agent["legacyModelSelection"].is_object() {
            return Err(bad());
        }
        let extension = &capabilities["_meta"]["tandrio"];
        let cap_ok = match case.kind {
            LegacyRejectKind::Missing => capabilities["_meta"]["tandrio"].is_null(),
            LegacyRejectKind::WrongVersion => {
                extension["version"] == 2 && extension["legacyModelSelection"].is_object()
            }
            LegacyRejectKind::NonObject => {
                extension["version"] == 1 && extension["legacyModelSelection"] == false
            }
            LegacyRejectKind::RawModel => {
                extension["version"] == 1 && extension["legacyModelSelection"].is_object()
            }
        };
        let typed: acp::LegacySetModelRequest =
            serde_json::from_value(request["params"].clone()).map_err(|_| bad())?;
        let (open, opened) = ledger.selected_exchange(
            &MethodKey::new(1, "agent", "session/new", "request"),
            &case.open_id,
        )?;
        if !cap_ok
            || typed.session_id != b.session_id
            || opened["result"]["sessionId"] != b.session_id
            || sent
                .iter()
                .position(|f| f == &open)
                .is_none_or(|i| i >= b.lifecycle.sent_frames)
            || received
                .iter()
                .position(|f| f == &opened)
                .is_none_or(|i| i >= b.lifecycle.received_frames)
        {
            return Err(bad());
        }
        let (dimension, code, case_id) = match case.kind {
            LegacyRejectKind::RawModel => {
                if typed.model_id != "raw-model" {
                    return Err(bad());
                }
                (Dimension::InvalidParams, -32602, "v1-model-raw-invalid")
            }
            kind => {
                if typed.model_id != acp::legacy_model_id("fixture", "model-b")
                    || b.config.route.route_name != "fixture"
                    || b.config.route.model_id != "model-a"
                    || b.config.unavailable_providers.contains("fixture")
                    || b.config
                        .routes
                        .iter()
                        .filter(|r| r.route_name == "fixture" && r.model_id == "model-b")
                        .count()
                        != 1
                {
                    return Err(bad());
                }
                (
                    Dimension::Capability,
                    -32601,
                    match kind {
                        LegacyRejectKind::Missing => "v1-model-cap-missing",
                        LegacyRejectKind::WrongVersion => "v1-model-cap-version",
                        _ => "v1-model-cap-nonobject",
                    },
                )
            }
        };
        if response.get("result").is_some() || response["error"]["code"].as_i64() != Some(code) {
            return Err(bad());
        }
        let written = confirm_written(&gateway, &case.id).await?;
        if !legacy_receipt_matches(&gateway, &case.id, &written) {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        Ok(Self {
            method,
            dimension,
            case_id: case_id.into(),
            id: case.id,
            outcome: ResponseExpectation::Error(code as i32),
            proof: ResponseProof::Written(written),
            effect: ObservedEffect::ConfigUnchanged {
                session_id: b.session_id.clone(),
                revision: b.config.revision,
            },
            sessions_before: b.lifecycle.sessions,
            sessions_after: a.lifecycle.sessions,
            histories_before: b.lifecycle.histories.len(),
            histories_after: a.lifecycle.histories.len(),
        })
    }

    /// Synthetic mutations only reject; the original case comes from a real exchange.
    pub async fn reject_legacy_model_mutations(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: &LegacyRejectCase,
        foreign_connection: acp::ConnectionId,
    ) {
        let reject = |candidate: LegacyRejectCase| async move {
            assert!(Self::legacy_model_rejection(rig, ledger, candidate)
                .await
                .is_err());
        };
        let mut wrong = case.clone();
        wrong.id = RpcId::String("3".into());
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.before.lifecycle.connection = foreign_connection;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.after.lifecycle.connection = foreign_connection;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.kind = LegacyRejectKind::RawModel;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.before.lifecycle.sent_frames += 1;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.after.lifecycle.sent_frames += 1;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.after.config.revision += 1;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.before.lifecycle.negotiated.capabilities = Value::Null;
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.after.session_id.push('x');
        reject(wrong).await;
        let mut wrong = case.clone();
        wrong.open_id = RpcId::Number(987654);
        reject(wrong).await;
        for mutation in 0..5 {
            let mut fake = ledger.clone();
            let index = fake.frames.iter().position(|(direction, capture)| {
                *direction == if mutation == 0 || mutation == 2 { Direction::ClientToAgent } else { Direction::AgentToClient }
                    && matches!(capture, Capture::Parsed(v) if v.get("id") == Some(&case.id.value()))
            }).expect("actual selected frame");
            if mutation < 2 {
                fake.frames.remove(index);
            } else if let Capture::Parsed(ref mut value) = fake.frames[index].1 {
                match mutation {
                    2 => value["method"] = json!("session/set_mode"),
                    3 => value["error"]["code"] = json!(-32602),
                    _ => value["result"] = json!({}),
                }
            }
            assert!(Self::legacy_model_rejection(rig, &fake, case.clone())
                .await
                .is_err());
        }
        let actual = confirm_written(&rig.gateway(), &case.id).await.unwrap();
        assert!(legacy_receipt_matches(&rig.gateway(), &case.id, &actual));
        let mut wrong_ticket = actual.clone();
        wrong_ticket.ticket = confirm_written(&rig.gateway(), &case.open_id)
            .await
            .unwrap()
            .ticket;
        assert_ne!(wrong_ticket.ticket, actual.ticket);
        assert!(!legacy_receipt_matches(
            &rig.gateway(),
            &case.id,
            &wrong_ticket
        ));
        let mut wrong_flush = actual.clone();
        wrong_flush.flush ^= 1;
        assert!(!legacy_receipt_matches(
            &rig.gateway(),
            &case.id,
            &wrong_flush
        ));
        assert!(
            confirm_written(&rig.gateway(), &RpcId::String("unadmitted-control".into()))
                .await
                .is_err()
        );
    }

    pub async fn config_invalid_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: ConfigInvalidCase,
    ) -> Result<Self, EvidenceError> {
        let method = case.method.key(rig.protocol_flavor().version())?;
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: case.case_id,
                method: method.clone(),
                dimension: Dimension::InvalidParams,
                id: case.id.clone(),
                expectation: ResponseExpectation::Error(-32602),
                before: case.before.lifecycle.clone(),
                after: case.after.lifecycle.clone(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await?;
        let (request, _) = ledger.selected_exchange(&method, &case.id)?;
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let invalid_params = match (case.method, method.version) {
            (ConfigMethod::LegacyModel, 1) => {
                serde_json::from_value::<acp::LegacySetModelRequest>(params).is_err()
            }
            (_, 1) => v1::ClientRequest::parse_message(&method.method, &params)
                .err()
                .is_some_and(|error| error.code == v1::ErrorCode::InvalidParams),
            (_, 2) => v2::ClientRequest::parse_message(&method.method, &params)
                .err()
                .is_some_and(|error| error.code == v1::ErrorCode::InvalidParams),
            _ => return Err(EvidenceError::WrongProtocolFlavor),
        };
        let negotiated = case.method != ConfigMethod::LegacyModel
            || rig
                .captured_sent_frames()
                .is_some_and(|sent| legacy_extension_negotiated(&sent, &rig.trace().frames));
        if !invalid_params
            || !negotiated
            || case.before.session_id != case.after.session_id
            || case.before.config.active_turn.is_some()
            || case.after.config.active_turn.is_some()
            || case.before.lifecycle.sessions != 1
            || case
                .before
                .lifecycle
                .native(&case.before.session_id)
                .is_none()
            || case.before.config.mode != case.after.config.mode
            || case.before.config.revision != case.after.config.revision
            || !same_config_except_mode_and_revision(&case.before.config, &case.after.config)
            || case.before.sidecar != case.after.sidecar
        {
            return Err(EvidenceError::WrongOutcome);
        }
        observed.effect = ObservedEffect::ConfigUnchanged {
            session_id: case.before.session_id,
            revision: case.before.config.revision,
        };
        Ok(observed)
    }

    pub async fn config_unknown_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: ConfigUnknownCase,
    ) -> Result<Self, EvidenceError> {
        let method = case.method.key(rig.protocol_flavor().version())?;
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: case.case_id.clone(),
                method: method.clone(),
                dimension: Dimension::UnknownResource,
                id: case.id.clone(),
                expectation: ResponseExpectation::Error(-32002),
                before: case.before.lifecycle.clone(),
                after: case.after.lifecycle.clone(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await?;
        let (request, _) = ledger.selected_exchange(&method, &case.id)?;
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let parsed = match (case.method, method.version) {
            (ConfigMethod::LegacyModel, 1) => {
                serde_json::from_value::<acp::LegacySetModelRequest>(params.clone()).is_ok()
            }
            (_, 1) => v1::ClientRequest::parse_message(&method.method, &params).is_ok(),
            (_, 2) => v2::ClientRequest::parse_message(&method.method, &params).is_ok(),
            _ => return Err(EvidenceError::WrongProtocolFlavor),
        };
        let supported_model = if case.method == ConfigMethod::LegacyModel {
            use base64::Engine;
            let selected = params["modelId"]
                .as_str()
                .and_then(|id| id.strip_prefix("nb1:"))
                .and_then(|id| {
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(id)
                        .ok()
                })
                .and_then(|bytes| serde_json::from_slice::<(String, String)>(&bytes).ok());
            selected.is_some_and(|(provider, model)| {
                !case.before.config.unavailable_providers.contains(&provider)
                    && case
                        .before
                        .config
                        .routes
                        .iter()
                        .filter(|route| route.route_name == provider && route.model_id == model)
                        .count()
                        == 1
            }) && rig
                .captured_sent_frames()
                .is_some_and(|sent| legacy_extension_negotiated(&sent, &rig.trace().frames))
        } else {
            true
        };
        let control_matches = case.method != ConfigMethod::LegacyModel
            || model_control_matches(rig, ledger, &case, &method, &params);
        if !parsed
            || !supported_model
            || !control_matches
            || params["sessionId"].as_str() != Some(case.missing_session.as_str())
            || case.before.lifecycle.targets.get(&case.missing_session) != Some(&None)
            || case.after.lifecycle.targets.get(&case.missing_session) != Some(&None)
            || case.before.session_id != case.after.session_id
            || case.before.config.active_turn.is_some()
            || case.after.config.active_turn.is_some()
            || case.before.lifecycle.sessions != 1
            || case
                .before
                .lifecycle
                .native(&case.before.session_id)
                .is_none()
            || case.before.config.mode != case.after.config.mode
            || case.before.config.revision != case.after.config.revision
            || !same_config_except_mode_and_revision(&case.before.config, &case.after.config)
            || case.before.sidecar != case.after.sidecar
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let model_control = if case.method == ConfigMethod::LegacyModel {
            case.model_control
                .as_ref()
                .and_then(|control| match &control.proof {
                    ResponseProof::Written(proof) => Some((control.id.clone(), proof.clone())),
                    _ => None,
                })
        } else {
            None
        };
        observed.effect = ObservedEffect::ConfigResourceAbsent {
            missing_session: case.missing_session,
            existing_session: case.before.session_id,
            revision: case.before.config.revision,
            model_control,
        };
        Ok(observed)
    }

    pub async fn request_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: RequestCase,
    ) -> Result<Self, EvidenceError> {
        let lifecycle = matches!(
            case.method.method.as_str(),
            "initialize"
                | "session/new"
                | "session/list"
                | "session/close"
                | "session/resume"
                | "session/fork"
                | "session/delete"
        ) || (case.method.version == 1 && case.method.method == "session/load");
        if !lifecycle {
            // Auth, provider, configuration and other methods require their
            // own state/effect probes; lifecycle snapshots cannot prove them.
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        Self::request_written_for_effect(rig, ledger, case).await
    }

    async fn request_written_for_effect(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: RequestCase,
    ) -> Result<Self, EvidenceError> {
        if !LockedMethodSet
            .keys()
            .map_err(EvidenceError::InvalidMethod)?
            .contains(&case.method)
        {
            return Err(EvidenceError::UndeclaredMethod);
        }
        // Reverse requests require their own request ticket plus consumer result;
        // a gateway response ticket cannot certify a client-produced response.
        if case.method.side != "agent" || case.method.message != "request" {
            return Err(EvidenceError::UnsupportedDirection);
        }
        if case.method.version != rig.protocol_flavor().version() {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        if case.case_id.trim().is_empty() {
            return Err(EvidenceError::InvalidCaseId);
        }
        let dimension_matches = match case.dimension {
            Dimension::Success => case.expectation == ResponseExpectation::Success,
            Dimension::InvalidParams => case.expectation == ResponseExpectation::Error(-32602),
            Dimension::IllegalState => case.expectation == ResponseExpectation::Error(-32600),
            Dimension::UnknownResource => case.expectation == ResponseExpectation::Error(-32002),
            // Cancellation/capability/security need case-specific probes, and
            // notification zero-response needs effects plus a real end boundary.
            _ => false,
        };
        if !dimension_matches {
            return Err(EvidenceError::InvalidDimension);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, &rig.trace().frames)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let negotiated = negotiated_protocol(&sent, &rig.trace().frames)
            .ok_or(EvidenceError::UnnegotiatedProtocol)?;
        if negotiated != case.method.version {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let gateway = rig.gateway();
        let (request, response) = ledger.selected_exchange(&case.method, &case.id)?;
        // A standalone request must be bracketed by snapshots from this rig.
        // Multi-request batches need a dedicated effect proof and fail closed.
        let request_index = sent
            .iter()
            .position(|frame| frame == &request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let response_index = rig
            .trace()
            .frames
            .iter()
            .position(|frame| frame == &response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        if case.before.sent_frames != request_index
            || case.after.sent_frames != request_index + 1
            || case.before.received_frames > response_index
            || case.after.received_frames <= response_index
            || case.after.received_frames > rig.trace().frames.len()
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        if !ledger.prefix_is_settled(case.before.sent_frames, case.before.received_frames)
            || !ledger.prefix_is_settled(case.after.sent_frames, case.after.received_frames)
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        if case.dimension == Dimension::UnknownResource {
            let requested = request
                .get("params")
                .and_then(|params| params.get("sessionId"))
                .and_then(Value::as_str)
                .ok_or(EvidenceError::InvalidDimension)?;
            if !case.before.absent_resource(&case.method.method, requested)
                || !case.after.absent_resource(&case.method.method, requested)
            {
                return Err(EvidenceError::ResourceAbsenceNotProven);
            }
        }
        let success = response.get("result").is_some();
        let code = response
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_i64);
        match case.expectation {
            ResponseExpectation::Success if success => {
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                let parsed = match case.method.version {
                    1 if case.method.method == "session/set_model" => {
                        serde_json::from_value::<acp::LegacySetModelRequest>(params).is_ok()
                    }
                    1 => v1::ClientRequest::parse_message(&case.method.method, &params).is_ok(),
                    2 => v2::ClientRequest::parse_message(&case.method.method, &params).is_ok(),
                    _ => false,
                };
                if !parsed {
                    return Err(EvidenceError::WrongOutcome);
                }
            }
            ResponseExpectation::Error(expected)
                if !success && code == Some(i64::from(expected)) => {}
            _ => return Err(EvidenceError::WrongOutcome),
        }
        if case.before.connection != gateway.connection_id()
            || case.after.connection != gateway.connection_id()
        {
            return Err(EvidenceError::WrongConnection);
        }
        if !case.effect.verify(&case.before, &case.after) {
            return Err(EvidenceError::WrongEffect {
                effect: format!("{:?}", case.effect),
                sessions_before: case.before.sessions,
                sessions_after: case.after.sessions,
                histories_before: case.before.histories.len(),
                histories_after: case.after.histories.len(),
            });
        }
        let effect =
            if case.method.method == "initialize" && case.dimension == Dimension::InvalidParams {
                // The SDK rejects type-invalid initialize before dispatching it to
                // the ready Gateway. Prove that actual parse class, the negotiated
                // state/owners, and a valid next operation on this same connection.
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                let invalid = match case.method.version {
                    1 => v1::ClientRequest::parse_message("initialize", &params).is_err(),
                    2 => v2::ClientRequest::parse_message("initialize", &params).is_err(),
                    _ => false,
                };
                if !invalid || !matches!(case.effect, LifecycleEffect::Unchanged) {
                    return Err(EvidenceError::WrongOutcome);
                }
                let targets = case.before.targets.keys().cloned().collect::<Vec<_>>();
                let current = LifecycleSnapshot::capture(rig, &targets)
                    .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
                if case.before.negotiated.generation == 0
                    || case.before.negotiated.capabilities.is_null()
                    || case.before.negotiated.reverse != 0
                    || case.before.negotiated.prompt_leases != 0
                    || case.before.negotiated != case.after.negotiated
                    || case.before.negotiated != current.negotiated
                    || !case.before.same_state(&current)
                {
                    return Err(EvidenceError::WrongEffect {
                        effect: "NegotiatedInitializeUnchanged".into(),
                        sessions_before: case.before.sessions,
                        sessions_after: current.sessions,
                        histories_before: case.before.histories.len(),
                        histories_after: current.histories.len(),
                    });
                }
                // Exactly one genuine follow-up, with a typed successful result and
                // a distinct response Written receipt; notifications are not proof.
                let next = sent
                    .get(case.after.sent_frames)
                    .ok_or(EvidenceError::LiveSequenceNotProven)?;
                if case.before.sent_frames == 0
                    || sent.len() != case.after.sent_frames + 1
                    || next["method"] != "session/list"
                    || !ledger.prefix_is_settled(sent.len(), rig.trace().frames.len())
                {
                    return Err(EvidenceError::LiveSequenceNotProven);
                }
                let next_id = next
                    .get("id")
                    .and_then(rpc_id)
                    .ok_or(EvidenceError::LiveSequenceNotProven)?;
                let key = MethodKey::new(case.method.version, "agent", "session/list", "request");
                let (_, next_response) = ledger.selected_exchange(&key, &next_id)?;
                let next_index = rig
                    .trace()
                    .frames
                    .iter()
                    .position(|frame| frame == &next_response)
                    .ok_or(EvidenceError::LiveSequenceNotProven)?;
                let typed = match case.method.version {
                    1 => {
                        v1::ClientRequest::parse_message("session/list", &next["params"]).is_ok()
                            && serde_json::from_value::<v1::ListSessionsResponse>(
                                next_response["result"].clone(),
                            )
                            .is_ok()
                    }
                    2 => {
                        v2::ClientRequest::parse_message("session/list", &next["params"]).is_ok()
                            && serde_json::from_value::<v2::ListSessionsResponse>(
                                next_response["result"].clone(),
                            )
                            .is_ok()
                    }
                    _ => false,
                };
                if next_index < case.after.received_frames
                    || !typed
                    || next_response.get("error").is_some()
                {
                    return Err(EvidenceError::WrongOutcome);
                }
                ObservedEffect::NegotiatedInitializeUnchanged {
                    followup: next_id.clone(),
                    followup_written: confirm_written(&gateway, &next_id).await?,
                }
            } else {
                ObservedEffect::Lifecycle(case.effect)
            };
        let written = confirm_written(&gateway, &case.id).await?;
        Ok(Self {
            method: case.method,
            dimension: case.dimension,
            case_id: case.case_id,
            id: case.id,
            outcome: case.expectation,
            proof: ResponseProof::Written(written),
            effect,
            sessions_before: case.before.sessions,
            sessions_after: case.after.sessions,
            histories_before: case.before.histories.len(),
            histories_after: case.after.histories.len(),
        })
    }

    /// Startup rejections can be emitted before the normal outbox admits a
    /// response ticket. Require the actual peer's sole flushed input, matching
    /// received response and EOF, and the physical writer's Closed terminal.
    pub async fn startup_response(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: StartupCase,
    ) -> Result<Self, EvidenceError> {
        if !LockedMethodSet
            .keys()
            .map_err(EvidenceError::InvalidMethod)?
            .contains(&case.method)
        {
            return Err(EvidenceError::UndeclaredMethod);
        }
        if case.method.side != "agent" || case.method.message != "request" {
            return Err(EvidenceError::UnsupportedDirection);
        }
        if case.method.version != rig.protocol_flavor().version() {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        if case.case_id.trim().is_empty() {
            return Err(EvidenceError::InvalidCaseId);
        }
        let preinit_supported = matches!(
            case.method.method.as_str(),
            "session/new"
                | "session/list"
                | "session/close"
                | "session/resume"
                | "session/fork"
                | "session/delete"
                | "session/set_config_option"
        ) || (case.method.version == 1
            && matches!(
                case.method.method.as_str(),
                "session/load" | "session/set_mode"
            ));
        let invalid_init = case.method.method == "initialize"
            && case.dimension == Dimension::InvalidParams
            && case.expectation == ResponseExpectation::Error(-32602);
        let before_init = preinit_supported
            && case.dimension == Dimension::IllegalState
            && case.expectation == ResponseExpectation::Error(-32600);
        if !invalid_init && !before_init {
            return Err(EvidenceError::InvalidStartupMethod);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        let (request, response) = ledger.selected_exchange(&case.method, &case.id)?;
        let sent: Value = rig
            .sole_sent_frame()
            .filter(|raw| raw.ends_with(b"\n"))
            .and_then(|raw| serde_json::from_slice(raw).ok())
            .ok_or(EvidenceError::StartupInputNotProven)?;
        if sent != request
            || !ledger.direction_matches(Direction::ClientToAgent, std::slice::from_ref(&sent))
        {
            return Err(EvidenceError::StartupInputNotProven);
        }
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let parsed = match case.method.version {
            1 => v1::ClientRequest::parse_message(&case.method.method, &params).map(|_| ()),
            2 => v2::ClientRequest::parse_message(&case.method.method, &params).map(|_| ()),
            _ => return Err(EvidenceError::WrongProtocolFlavor),
        };
        let typed_ok = parsed.is_ok();
        if (before_init && !typed_ok)
            || (invalid_init
                && parsed.as_ref().err().map(|error| error.code)
                    != Some(v1::ErrorCode::InvalidParams))
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let expected = match case.expectation {
            ResponseExpectation::Error(code) => i64::from(code),
            ResponseExpectation::Success => return Err(EvidenceError::WrongOutcome),
        };
        if response.get("result").is_some()
            || response.pointer("/error/code").and_then(Value::as_i64) != Some(expected)
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let gateway = rig.gateway();
        if case.before.lifecycle.connection != gateway.connection_id()
            || case.after.lifecycle.connection != gateway.connection_id()
        {
            return Err(EvidenceError::WrongConnection);
        }
        if case.before.sent_frames != 0
            || !case.before.received.is_empty()
            || case.before.peer_closed
            || case.before.termination.is_some()
            || case.after.sent_frames != 1
            || !rig.trace().frames.starts_with(&case.after.received)
        {
            return Err(EvidenceError::StartupSequenceNotProven);
        }
        if !LifecycleEffect::Unchanged.verify(&case.before.lifecycle, &case.after.lifecycle)
            || case.before.lifecycle.sessions != 0
            || !case.before.lifecycle.histories.is_empty()
        {
            return Err(EvidenceError::WrongEffect {
                effect: format!("{:?}", LifecycleEffect::Unchanged),
                sessions_before: case.before.lifecycle.sessions,
                sessions_after: case.after.lifecycle.sessions,
                histories_before: case.before.lifecycle.histories.len(),
                histories_after: case.after.lifecycle.histories.len(),
            });
        }
        let trace = rig.trace();
        if !trace.closed || !rig.observed_clean_eof() {
            return Err(EvidenceError::StartupPeerEofNotProven);
        }
        if !ledger.direction_matches(Direction::AgentToClient, &trace.frames) {
            return Err(EvidenceError::StartupPeerResponseNotProven);
        }
        if gateway.control().termination()
            != Some(agent_client_protocol::TransportTermination::Closed)
        {
            return Err(EvidenceError::StartupTerminationNotClosed);
        }
        let final_state =
            StartupSnapshot::capture(rig).map_err(|_| EvidenceError::StartupSnapshotUnavailable)?;
        if !LifecycleEffect::Unchanged.verify(&case.before.lifecycle, &final_state.lifecycle) {
            return Err(EvidenceError::WrongEffect {
                effect: "Unchanged through transport termination".into(),
                sessions_before: case.before.lifecycle.sessions,
                sessions_after: final_state.lifecycle.sessions,
                histories_before: case.before.lifecycle.histories.len(),
                histories_after: final_state.lifecycle.histories.len(),
            });
        }
        let matches = |frames: &[Value]| {
            frames
                .iter()
                .flat_map(|frame| {
                    frame
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(std::slice::from_ref(frame))
                })
                .filter(|frame| {
                    frame.get("id") == Some(&case.id.value())
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let peer_responses = matches(&trace.frames);
        let after_responses = matches(&case.after.received);
        if peer_responses.as_slice() != [response.clone()]
            || after_responses.as_slice() != [response]
        {
            return Err(EvidenceError::StartupPeerResponseNotProven);
        }
        Ok(Self {
            method: case.method,
            dimension: case.dimension,
            case_id: case.case_id,
            id: case.id,
            outcome: case.expectation,
            proof: ResponseProof::StartupPeerEof {
                connection: gateway.connection_id(),
            },
            effect: ObservedEffect::Lifecycle(LifecycleEffect::Unchanged),
            sessions_before: case.before.lifecycle.sessions,
            sessions_after: case.after.lifecycle.sessions,
            histories_before: case.before.lifecycle.histories.len(),
            histories_after: case.after.lifecycle.histories.len(),
        })
    }

    pub fn response_id(&self) -> &RpcId {
        &self.id
    }

    pub fn prompt_success_credit_counts(&self) -> Option<[usize; 5]> {
        match &self.effect {
            ObservedEffect::PromptSucceeded { content_bytes, .. } => Some(*content_bytes),
            _ => None,
        }
    }

    fn report(&self) -> Value {
        let (connection, ticket, flush, proof_kind) = match &self.proof {
            ResponseProof::Written(proof) => (
                proof.connection,
                Some(format!("{:?}", proof.ticket)),
                Some(proof.flush),
                "outbox_written",
            ),
            ResponseProof::StartupPeerEof { connection } => {
                (*connection, None, None, "startup_peer_response_eof_closed")
            }
        };
        json!({
            "case":self.case_id, "id":self.id.value(),
            "outcome":format!("{:?}",self.outcome),
            "connection":format!("{:?}",connection),
            "ticket":ticket, "physical_flush":flush, "proof_kind":proof_kind,
            "effect":self.effect.describe(),
            "sessions_before":self.sessions_before, "sessions_after":self.sessions_after,
            "histories_before":self.histories_before, "histories_after":self.histories_after,
        })
    }
}

/// Await the exact typed response receipt before taking an operation's after
/// snapshot. The Observed constructor independently retains the same proof.
pub async fn await_response_written(
    gateway: &acp::Gateway,
    id: &RpcId,
) -> Result<(), EvidenceError> {
    confirm_written(gateway, id).await.map(|_| ())
}

fn legacy_receipt_matches(gateway: &acp::Gateway, id: &RpcId, proof: &WrittenProof) -> bool {
    let control = gateway.control();
    let key = agent_client_protocol::response_admit_key(&id.schema_id());
    proof.connection == gateway.connection_id()
        && control.admitted_response(&key) == Some(proof.ticket)
        && control.ticket_flush(proof.ticket) == Some(proof.flush)
}

pub async fn confirm_written(
    gateway: &acp::Gateway,
    id: &RpcId,
) -> Result<WrittenProof, EvidenceError> {
    let control = gateway.control();
    let key = agent_client_protocol::response_admit_key(&id.schema_id());
    let ticket = control
        .admitted_response(&key)
        .ok_or(EvidenceError::MissingTicket)?;
    let outbox = gateway.outbox();
    tokio::time::timeout(std::time::Duration::from_secs(3), outbox.written(ticket))
        .await
        .map_err(|_| EvidenceError::WrittenNotConfirmed)?
        .map_err(|_| EvidenceError::WrittenNotConfirmed)?;
    let flush = control
        .ticket_flush(ticket)
        .ok_or(EvidenceError::WrittenNotConfirmed)?;
    Ok(WrittenProof {
        connection: gateway.connection_id(),
        ticket,
        flush,
    })
}

impl RpcId {
    pub fn value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Number(value) => json!(value),
            Self::String(value) => json!(value),
        }
    }

    fn schema_id(&self) -> v1::RequestId {
        match self {
            Self::Null => v1::RequestId::Null,
            Self::Number(value) => v1::RequestId::Number(*value),
            Self::String(value) => v1::RequestId::Str(value.clone()),
        }
    }
}

impl RpcLedger {
    fn direction_matches(&self, direction: Direction, actual: &[Value]) -> bool {
        self.frames
            .iter()
            .filter(|(candidate, _)| *candidate == direction)
            .map(|(_, capture)| match capture {
                Capture::Parsed(value) => Some(value.clone()),
                Capture::Raw(raw) => serde_json::from_slice(raw).ok(),
            })
            .eq(actual.iter().cloned().map(Some))
    }

    fn selected_exchange(
        &self,
        method: &MethodKey,
        id: &RpcId,
    ) -> Result<(Value, Value), EvidenceError> {
        let mut requests = Vec::new();
        let mut responses = Vec::new();
        for (direction, capture) in &self.frames {
            let value = match capture {
                Capture::Parsed(value) => value.clone(),
                Capture::Raw(raw) => match serde_json::from_slice(raw) {
                    Ok(value) => value,
                    Err(_) => continue,
                },
            };
            let entries = match value {
                Value::Array(entries) => entries,
                value => vec![value],
            };
            for entry in entries {
                if entry.get("id") != Some(&id.value()) {
                    continue;
                }
                if *direction == Direction::ClientToAgent
                    && entry.get("method").and_then(Value::as_str) == Some(method.method.as_str())
                {
                    requests.push(entry);
                } else if *direction == Direction::AgentToClient
                    && (entry.get("result").is_some() || entry.get("error").is_some())
                {
                    responses.push(entry);
                }
            }
        }
        if requests.len() != 1 {
            return Err(EvidenceError::MissingOrRepeatedRequest);
        }
        if responses.len() != 1 {
            return Err(EvidenceError::MissingOrRepeatedResponse);
        }
        Ok((requests.remove(0), responses.remove(0)))
    }
}

#[derive(Clone, Debug)]
pub enum LockedNaContract {
    /// schema 1.11.0 src/v1/agent.rs::InitializeRequest has no session field.
    V1InitializeNoSession,
    /// schema 1.11.0 src/v2/agent.rs::InitializeRequest has no session field.
    V2InitializeNoSession,
    /// Logout has no selector for a session, account, or provider.
    V1LogoutNoResource,
    V2LogoutNoResource,
    /// schema 1.11.0 src/v1/agent.rs::ListProvidersRequest schema defines no resource selector.
    V1ListProvidersNoResource,
    /// schema 1.11.0 src/v2/agent.rs::ListProvidersRequest schema defines no resource selector.
    V2ListProvidersNoResource,
}

#[derive(Clone, Debug)]
enum NaProbe {
    Observed(Box<Observed>),
    ExtensionResponse {
        id: RpcId,
        outcome: ResponseExpectation,
        written: WrittenProof,
    },
}

impl NaProbe {
    fn report(&self) -> Value {
        match self {
            Self::Observed(probe) => probe.report(),
            Self::ExtensionResponse {
                id,
                outcome,
                written,
            } => json!({
                "id":id.value(), "outcome":format!("{outcome:?}"), "proof_kind":"outbox_written",
                "connection":format!("{:?}",written.connection),
                "ticket":format!("{:?}",written.ticket), "physical_flush":written.flush
            }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct NotApplicable {
    method: MethodKey,
    dimension: Dimension,
    contract: &'static str,
    probe: Option<NaProbe>,
}

/// Resolve the pinned identity only among the package entries of the lockfile.
pub fn has_locked_schema(lock: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct CargoLock {
        package: Vec<Package>,
    }

    #[derive(serde::Deserialize)]
    struct Package {
        name: String,
        version: String,
        source: Option<String>,
        checksum: Option<String>,
    }

    let Ok(parsed) = toml::from_str::<CargoLock>(lock) else {
        return false;
    };
    let mut schemas = parsed
        .package
        .iter()
        .filter(|p| p.name == "agent-client-protocol-schema");
    let Some(schema) = schemas.next() else {
        return false;
    };
    schemas.next().is_none()
        && schema.version == "1.11.0"
        && schema.source.as_deref() == Some("registry+https://github.com/rust-lang/crates.io-index")
        && schema.checksum.as_deref()
            == Some("3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823")
}

/// Match the extension advertisement at the wire coordinates for this version.
pub fn extension_negotiated(
    sent: &[Value],
    received: &[Value],
    version: u32,
    capability: &str,
) -> bool {
    if negotiated_protocol(sent, received) != Some(version) {
        return false;
    }
    let Some(initialized) = received
        .iter()
        .find(|frame| frame.get("id") == sent[0].get("id") && frame.get("result").is_some())
    else {
        return false;
    };
    let (client, agent) = match version {
        1 => (
            &sent[0]["params"]["clientCapabilities"],
            &initialized["result"]["agentCapabilities"],
        ),
        2 => (&sent[0]["params"]["capabilities"], &initialized["result"]),
        _ => return false,
    };
    [client, agent].iter().all(|side| {
        let extension = &side["_meta"]["tandrio"];
        extension["version"] == 1 && extension[capability].is_object()
    })
}

impl NotApplicable {
    const REQUEST_REQUIRES_RESPONSE: &'static str =
        "schema 1.11.0 rpc.rs::Request/RequestId versus Notification: present id requires a response";

    /// The extension's response proves only that ZeroResponse does not apply.
    /// Keep this proof separate from observations of state or side effects.
    pub fn extension_response(
        rig: &crate::common::runtime::AcpTestRig,
        key: &MethodKey,
        id: &RpcId,
        receipt: &WrittenProof,
    ) -> Result<Self, EvidenceError> {
        Self::extension_response_with_lock(
            include_str!("../../../../Cargo.lock"),
            rig,
            key,
            id,
            receipt,
        )
    }

    /// A substituted lock may only be used by rejection controls. No resulting
    /// exemption escapes to the report through this entry point.
    pub fn assert_extension_rejects_lock(
        lock: &str,
        rig: &crate::common::runtime::AcpTestRig,
        key: &MethodKey,
        id: &RpcId,
        receipt: &WrittenProof,
    ) {
        assert!(matches!(
            Self::extension_response_with_lock(lock, rig, key, id, receipt),
            Err(EvidenceError::InvalidDimension)
        ));
    }

    fn extension_response_with_lock(
        lock: &str,
        rig: &crate::common::runtime::AcpTestRig,
        key: &MethodKey,
        id: &RpcId,
        receipt: &WrittenProof,
    ) -> Result<Self, EvidenceError> {
        if !has_locked_schema(lock) {
            return Err(EvidenceError::InvalidDimension);
        }
        let capability = match key.method.as_str() {
            "_tandrio/queue" => "queue",
            "_tandrio/steer" => "steer",
            "_tandrio/tasks/kill" => "taskKill",
            _ => return Err(EvidenceError::UndeclaredMethod),
        };
        if key.side != "agent" || key.message != "request" {
            return Err(EvidenceError::UnsupportedDirection);
        }
        if key.version != rig.protocol_flavor().version() {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if !rig.observed_complete_frames()
            || !extension_negotiated(&sent, received, key.version, capability)
        {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        let mut ledger = RpcLedger::default();
        for (direction, frames) in [
            (Direction::ClientToAgent, sent.as_slice()),
            (Direction::AgentToClient, received.as_slice()),
        ] {
            for frame in frames {
                ledger.observe(direction, frame.clone());
            }
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        let (request, response) = ledger.selected_exchange(key, id)?;
        let outcome = match capability {
            "queue"
                if request["params"]["text"]
                    .as_str()
                    .is_some_and(|text| text.trim().is_empty())
                    && response["error"]["code"] == -32602
                    && response["error"]["data"] == "queue text is empty" =>
            {
                ResponseExpectation::Error(-32602)
            }
            "steer"
                if response["error"]["code"] == -32602
                    && response["error"]["data"] == "steer target is not active" =>
            {
                ResponseExpectation::Error(-32602)
            }
            "taskKill" if response["result"]["outcome"] == "notFound" => {
                ResponseExpectation::Success
            }
            _ => return Err(EvidenceError::WrongOutcome),
        };
        if !legacy_receipt_matches(&rig.gateway(), id, receipt) {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        Ok(Self {
            method: key.clone(),
            dimension: Dimension::ZeroResponse,
            contract: Self::REQUEST_REQUIRES_RESPONSE,
            probe: Some(NaProbe::ExtensionResponse {
                id: id.clone(),
                outcome,
                written: receipt.clone(),
            }),
        })
    }

    pub fn from_locked_contract(
        method: MethodKey,
        dimension: Dimension,
        contract: Option<LockedNaContract>,
    ) -> Result<Self, EvidenceError> {
        // This whitelist concerns only the specific absent target, not arbitrary
        // unknown resources or runtime success. Dependency changes must receive
        // a fresh source review before these specific exemptions can be reused.
        static SCHEMA_MATCHES: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| has_locked_schema(include_str!("../../../../Cargo.lock")));
        if !*SCHEMA_MATCHES {
            return Err(EvidenceError::InvalidDimension);
        }
        let (version, method_name, source) = match contract {
            Some(LockedNaContract::V1InitializeNoSession) => (1, "initialize",
                "Cargo.lock agent-client-protocol-schema 1.11.0 sha256:3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823 src/v1/agent.rs::InitializeRequest: no session target"),
            Some(LockedNaContract::V2InitializeNoSession) => (2, "initialize",
                "Cargo.lock agent-client-protocol-schema 1.11.0 sha256:3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823 src/v2/agent.rs::InitializeRequest: no session target"),
            Some(LockedNaContract::V1LogoutNoResource) => (1, "logout",
                "Cargo.lock agent-client-protocol-schema 1.11.0 sha256:3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823 src/v1/agent.rs::LogoutRequest: only reserved _meta; no caller-selected resource"),
            Some(LockedNaContract::V2LogoutNoResource) => (2, "auth/logout",
                "Cargo.lock agent-client-protocol-schema 1.11.0 sha256:3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823 src/v2/agent.rs::LogoutAuthRequest: only reserved _meta; no caller-selected resource"),
            Some(LockedNaContract::V1ListProvidersNoResource) => (1, "providers/list",
                "Cargo.lock agent-client-protocol-schema 1.11.0 sha256:3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823 src/v1/agent.rs::ListProvidersRequest: schema defines no resource selector"),
            Some(LockedNaContract::V2ListProvidersNoResource) => (2, "providers/list",
                "Cargo.lock agent-client-protocol-schema 1.11.0 sha256:3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823 src/v2/agent.rs::ListProvidersRequest: schema defines no resource selector"),
            None => return Err(EvidenceError::InvalidDimension),
        };
        if method != MethodKey::new(version, "agent", method_name, "request")
            || dimension != Dimension::UnknownResource
        {
            return Err(EvidenceError::InvalidDimension);
        }
        Ok(Self {
            method,
            dimension,
            contract: source,
            probe: None,
        })
    }

    /// Request zero-response is inapplicable because this exact request has a
    /// physically observed response. No free-form N/A API is provided.
    pub fn request_zero_response(probe: &Observed) -> Result<Self, EvidenceError> {
        if probe.method.message != "request" {
            return Err(EvidenceError::InvalidDimension);
        }
        if matches!(&probe.proof, ResponseProof::StartupPeerEof { .. }) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        Ok(Self {
            method: probe.method.clone(),
            dimension: Dimension::ZeroResponse,
            contract: Self::REQUEST_REQUIRES_RESPONSE,
            probe: Some(NaProbe::Observed(Box::new(probe.clone()))),
        })
    }
}

#[derive(Clone, Debug)]
enum DimensionEvidence {
    Observed(Observed),
    NotApplicable(NotApplicable),
}

impl ExecutionCoverage {
    pub fn record(&mut self, observed: Observed) -> Result<(), CoverageError> {
        let method = observed.method.clone();
        let dimension = observed.dimension;
        if !self.registered.contains(&method) {
            return Err(CoverageError::EvidenceForUnregisteredMethod(method));
        }
        if method == MethodKey::new(2, "agent", "session/prompt", "request")
            && dimension == Dimension::Cancel
        {
            return Err(CoverageError::PromptCancelPairRequired);
        }
        if matches!(&observed.proof, ResponseProof::StartupPeerEof { .. }) {
            return Err(CoverageError::UnnegotiatedProtocol(method));
        }
        self.evidence
            .entry((method, dimension))
            .or_default()
            .push(DimensionEvidence::Observed(observed));
        Ok(())
    }

    fn validate_v2_prompt_cancel_pair(
        before: &BeforeInsertEvidence,
        after: &AfterCommitEvidence,
    ) -> Result<(), CoverageError> {
        if before.reply.id != RpcId::Number(i64::MIN)
            || after.reply.id != RpcId::Number(i64::MAX)
            || after.prefix.id != after.reply.id
        {
            return Err(CoverageError::PromptCancelPairInvalidId);
        }
        if before.reply.connection == after.reply.connection {
            return Err(CoverageError::PromptCancelPairSharedConnection);
        }
        if before.reply.written.connection != before.reply.connection
            || after.prefix.connection != after.reply.connection
            || after.reply.written.connection != after.reply.connection
            || before.reply.written.flush == 0
            || after.reply.written.flush == 0
        {
            return Err(CoverageError::PromptCancelPairInvalidReceipt);
        }
        Ok(())
    }

    /// Each opaque input was validated against its own real rig; neither can
    /// become an observation alone. Publish the pair with one map insertion
    /// only after every identity and registration check has succeeded.
    pub fn record_v2_prompt_cancel_pair(
        &mut self,
        before: Option<&BeforeInsertEvidence>,
        after: Option<&AfterCommitEvidence>,
    ) -> Result<(), CoverageError> {
        let method = MethodKey::new(2, "agent", "session/prompt", "request");
        if !self.registered.contains(&method) {
            return Err(CoverageError::EvidenceForUnregisteredMethod(method));
        }
        let key = (method.clone(), Dimension::Cancel);
        if self.evidence.contains_key(&key) {
            return Err(CoverageError::PromptCancelPairAlreadyRecorded);
        }
        let (Some(before), Some(after)) = (before, after) else {
            return Err(CoverageError::PromptCancelPairIncomplete);
        };
        Self::validate_v2_prompt_cancel_pair(before, after)?;
        let before_observed = Self::v2_prompt_cancel_before_observed(before);
        let after_observed = Observed {
            method,
            dimension: Dimension::Cancel,
            case_id: "v2-prompt-cancel-after-commit".into(),
            id: after.reply.id.clone(),
            outcome: ResponseExpectation::Success,
            proof: ResponseProof::Written(after.reply.written.clone()),
            effect: ObservedEffect::PromptCancelAfterCommit {
                submits: after.submits,
            },
            sessions_before: after.sessions_before,
            sessions_after: after.sessions_after,
            histories_before: after.histories_before,
            histories_after: after.histories_after,
        };
        self.evidence.insert(
            key,
            vec![
                DimensionEvidence::Observed(before_observed),
                DimensionEvidence::Observed(after_observed),
            ],
        );
        Ok(())
    }

    fn v2_prompt_cancel_before_observed(before: &BeforeInsertEvidence) -> Observed {
        Observed {
            method: MethodKey::new(2, "agent", "session/prompt", "request"),
            dimension: Dimension::Cancel,
            case_id: "v2-prompt-cancel-before-insert".into(),
            id: before.reply.id.clone(),
            outcome: ResponseExpectation::Error(-32800),
            proof: ResponseProof::Written(before.reply.written.clone()),
            effect: ObservedEffect::PromptCancelBeforeInsert {
                submits: before.submits,
            },
            sessions_before: before.sessions_before,
            sessions_after: before.sessions_after,
            histories_before: before.histories_before,
            histories_after: before.histories_after,
        }
    }

    /// Exercise the ordinary route in a disposable coverage map. The helper
    /// neither returns an Observed nor mutates the caller's coverage.
    pub fn v2_prompt_cancel_single_record_is_rejected(
        &self,
        before: &BeforeInsertEvidence,
    ) -> bool {
        let method = MethodKey::new(2, "agent", "session/prompt", "request");
        let mut disposable = Self::from_manifest(&self.manifest);
        disposable.register(method.clone());
        matches!(
            disposable.record(Self::v2_prompt_cancel_before_observed(before)),
            Err(CoverageError::PromptCancelPairRequired)
        ) && !disposable.has_dimension(&method, Dimension::Cancel)
    }

    /// Rejection-only controls use a disposable coverage map. Changed copies
    /// cannot escape this helper, including if an assertion later fails.
    pub fn v2_prompt_cancel_pair_rejects_identity_controls(
        &self,
        before: &BeforeInsertEvidence,
        after: &AfterCommitEvidence,
    ) -> bool {
        let mut disposable = Self::from_manifest(&self.manifest);
        disposable.register(MethodKey::new(2, "agent", "session/prompt", "request"));
        let Ok(unchanged) = disposable.report() else {
            return false;
        };
        let mut wrong_before_id = before.clone();
        wrong_before_id.reply.id = RpcId::String(i64::MIN.to_string());
        let mut wrong_id = after.clone();
        wrong_id.prefix.id = RpcId::String(i64::MAX.to_string());
        wrong_id.reply.id = wrong_id.prefix.id.clone();
        let mut same_connection = after.clone();
        same_connection.prefix.connection = before.reply.connection;
        same_connection.reply.connection = before.reply.connection;
        same_connection.reply.written.connection = before.reply.connection;
        let mut other_receipt = after.clone();
        other_receipt.reply.written = before.reply.written.clone();
        let mut no_flush = after.clone();
        no_flush.reply.written.flush = 0;
        for (candidate_before, candidate_after, expected) in [
            (
                &wrong_before_id,
                after,
                CoverageError::PromptCancelPairInvalidId,
            ),
            (before, &wrong_id, CoverageError::PromptCancelPairInvalidId),
            (
                before,
                &same_connection,
                CoverageError::PromptCancelPairSharedConnection,
            ),
            (
                before,
                &other_receipt,
                CoverageError::PromptCancelPairInvalidReceipt,
            ),
            (
                before,
                &no_flush,
                CoverageError::PromptCancelPairInvalidReceipt,
            ),
        ] {
            if disposable
                .record_v2_prompt_cancel_pair(Some(candidate_before), Some(candidate_after))
                != Err(expected)
                || disposable.report().ok().as_ref() != Some(&unchanged)
            {
                return false;
            }
        }
        true
    }

    pub fn record_not_applicable(&mut self, reason: NotApplicable) -> Result<(), CoverageError> {
        if !self.registered.contains(&reason.method) {
            return Err(CoverageError::EvidenceForUnregisteredMethod(reason.method));
        }
        if reason
            .probe
            .as_ref()
            .is_some_and(|probe| matches!(probe, NaProbe::Observed(observed) if matches!(observed.proof, ResponseProof::StartupPeerEof { .. })))
        {
            return Err(CoverageError::UnnegotiatedProtocol(reason.method));
        }
        self.evidence
            .entry((reason.method.clone(), reason.dimension))
            .or_default()
            .push(DimensionEvidence::NotApplicable(reason));
        Ok(())
    }

    pub fn has_dimension(&self, method: &MethodKey, dimension: Dimension) -> bool {
        self.evidence
            .get(&(method.clone(), dimension))
            .is_some_and(|records| !records.is_empty())
    }

    pub fn observed_methods(&self) -> BTreeSet<MethodKey> {
        self.evidence
            .iter()
            .filter(|(_, records)| {
                records
                    .iter()
                    .any(|record| matches!(record, DimensionEvidence::Observed(_)))
            })
            .map(|((method, _), _)| method.clone())
            .collect()
    }

    pub fn report(&self) -> Result<Value, CoverageError> {
        let declared = manifest_keys(&self.manifest).map_err(CoverageError::InvalidManifest)?;
        let rows = declared.into_iter().map(|method| {
            let dimensions = Dimension::unresolved().into_iter().map(|dimension| {
                let records = self.evidence.get(&(method.clone(), dimension));
                let evidence = records.into_iter().flatten().map(|record| match record {
                    DimensionEvidence::Observed(observed) => {
                        json!({"status":"OBSERVED","proof":observed.report()})
                    }
                    DimensionEvidence::NotApplicable(reason) => {
                        json!({"status":"N/A","contract":reason.contract,"probe":reason.probe.as_ref().map(NaProbe::report)})
                    }
                }).collect::<Vec<_>>();
                json!({
                    "dimension":format!("{dimension:?}"),
                    "status":if evidence.is_empty() {"OPEN"} else {"RECORDED"},
                    "evidence":evidence,
                })
            }).collect::<Vec<_>>();
            json!({
                "version":method.version,"side":method.side,"method":method.method,
                "message":method.message,"registered":self.registered.contains(&method),
                "dimensions":dimensions,
            })
        }).collect::<Vec<_>>();
        Ok(json!({
            "complete":self.validate().is_ok(), "methods":rows,
            "strict_error":self.validate().err().map(|error| format!("{error:?}")),
        }))
    }
}

/// Immutable test evidence tied to this PromptRig's private sampler and bound
/// history root. Neither configuration nor retained history bodies are logged.
#[derive(Clone)]
pub struct BusyForkSnapshot {
    prompt: PromptSuccessSnapshot,
    config: shell::CommittedConfig,
    sidecar: Option<Vec<u8>>,
    storage: BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    response_written: Option<(RpcId, WrittenProof)>,
}

// Include empty directories as well as file bytes: an unpublished target must
// not hide behind an unchanged count of live sessions or parsed JSONL files.
fn busy_fork_storage(
    root: &std::path::Path,
) -> std::io::Result<BTreeMap<std::path::PathBuf, Option<Vec<u8>>>> {
    fn visit(
        path: &std::path::Path,
        entries: &mut BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                entries.insert(entry.path(), None);
                visit(&entry.path(), entries)?;
            } else if kind.is_file() {
                entries.insert(entry.path(), Some(std::fs::read(entry.path())?));
            } else {
                return Err(std::io::Error::other("unexpected busy-fork fixture entry"));
            }
        }
        Ok(())
    }
    let mut entries = BTreeMap::new();
    visit(root, &mut entries)?;
    Ok(entries)
}

fn busy_fork_storage_settled(
    prompt: &PromptSuccessSnapshot,
    storage: &BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
) -> bool {
    if storage
        .keys()
        .any(|path| path.extension().and_then(|ext| ext.to_str()) == Some("tmp"))
    {
        return false;
    }
    let Some(turn) = &prompt.turn else {
        return true;
    };
    let Some(base_name) = prompt.path.file_name() else {
        return false;
    };
    let mut projection_name = base_name.to_os_string();
    projection_name.push(".projection");
    let Some(Some(bytes)) = storage.iter().find_map(|(path, content)| {
        (path.file_name() == Some(projection_name.as_os_str())).then_some(content)
    }) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    text.lines().any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|row| {
            row["type"] == "record"
                && row["kind"] == "user"
                && row["source"]["owner"]["turn_id"] == turn.prompt_id.as_str()
        })
    })
}

fn busy_fork_config_matches(
    a: &shell::CommittedConfig,
    b: &shell::CommittedConfig,
    include_active_turn: bool,
) -> bool {
    a.revision == b.revision
        && a.mode == b.mode
        && (!include_active_turn || a.active_turn == b.active_turn)
        && same_route(&a.route, &b.route)
        && a.routes.len() == b.routes.len()
        && a.routes
            .iter()
            .zip(&b.routes)
            .all(|(a, b)| same_route(a, b))
        && a.effort == b.effort
        && a.context_window == b.context_window
        && a.max_output == b.max_output
        && a.compact_threshold == b.compact_threshold
        && a.unavailable_providers == b.unavailable_providers
}

impl PromptRig {
    /// The response proof is measured before the state snapshot; callers supply
    /// only a typed request ID, never a ticket, flush, counter or owner state.
    pub async fn busy_fork_snapshot(
        &self,
        session: &str,
        response: Option<&RpcId>,
    ) -> Result<BusyForkSnapshot, EvidenceError> {
        let response_written = match response {
            Some(id) => Some((id.clone(), confirm_written(&self.gateway(), id).await?)),
            None => None,
        };
        let prompt = self.prompt_success_snapshot(session).await?;
        let cell = self
            .gateway()
            .lifecycle()
            .session(session)
            .ok_or(EvidenceError::LifecycleSnapshotUnavailable)?;
        let sidecar_path = prompt.path.with_extension("config.json");
        let sidecar = read_config_sidecar(&sidecar_path)
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let map_storage_error = |error: std::io::Error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                EvidenceError::UnsettledBoundary
            } else {
                EvidenceError::LifecycleSnapshotUnavailable
            }
        };
        let storage = busy_fork_storage(&self.history_root).map_err(map_storage_error)?;
        let config = cell
            .handle()
            .config_snapshot()
            .await
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let again = self.prompt_success_snapshot(session).await?;
        let config_again = cell
            .handle()
            .config_snapshot()
            .await
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        if !busy_fork_storage_settled(&prompt, &storage)
            || prompt != again
            || !busy_fork_config_matches(&config, &config_again, true)
            || sidecar
                != read_config_sidecar(&sidecar_path)
                    .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?
            || storage != busy_fork_storage(&self.history_root).map_err(map_storage_error)?
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        Ok(BusyForkSnapshot {
            prompt,
            config,
            sidecar,
            storage,
            response_written,
        })
    }
}

impl BusyForkSnapshot {
    /// Fixture polling only: the recorder independently requires all counters,
    /// TurnKey, config and Written identities at their actual boundaries.
    pub fn ready(&self, busy: bool) -> bool {
        let p = &self.prompt;
        p.active == u32::from(busy)
            && p.turn.is_some() == busy
            && p.lifecycle.negotiated.prompt_leases == usize::from(busy)
            && p.lifecycle.negotiated.reverse == 0
            && p.outbox_bytes == 0
            && p.queued_items == 0
            && p.queued_bytes == 0
            && p.dispatches == 0
            && self.config.active_turn.as_deref()
                == p.turn.as_ref().map(|turn| turn.prompt_id.as_str())
    }

    fn preserves_busy_owner(&self, after: &Self) -> bool {
        self.ready(true)
            && after.ready(true)
            && self.prompt.submits == 1
            && after.prompt.submits == 1
            && self.prompt.turn == after.prompt.turn
            && self.prompt.content_bytes == after.prompt.content_bytes
            && self.prompt.lifecycle.connection == after.prompt.lifecycle.connection
            && self.prompt.lifecycle.sessions == after.prompt.lifecycle.sessions
            && self.prompt.lifecycle.targets == after.prompt.lifecycle.targets
            && self.prompt.lifecycle.negotiated == after.prompt.lifecycle.negotiated
    }

    fn has_written(&self, id: &RpcId, proof: &WrittenProof) -> bool {
        self.response_written
            .as_ref()
            .is_some_and(|(actual_id, actual)| {
                actual_id == id
                    && actual.connection == proof.connection
                    && actual.ticket == proof.ticket
                    && actual.flush == proof.flush
            })
    }
}

/// The scenario chooses real immutable snapshots. No snapshot field is writable.
#[derive(Clone)]
pub struct BusyForkCase {
    pub method: MethodKey,
    pub id: RpcId,
    pub session: String,
    pub admission: RpcId,
    pub initial: BusyForkSnapshot,
    pub before: BusyForkSnapshot,
    pub after: BusyForkSnapshot,
    pub completed: BusyForkSnapshot,
    pub followup: RpcId,
    pub next: BusyForkSnapshot,
    pub close: RpcId,
    pub retired: PromptRetiredSnapshot,
}

fn busy_fork_admitted_user(
    snapshot: &PromptSuccessSnapshot,
    request: &Value,
    response: &Value,
) -> bool {
    let text = &request["params"]["prompt"][0]["text"];
    let users: Vec<_> = snapshot
        .items
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::User(user)
                if text.as_str() == Some(user.content.as_str()) =>
            {
                Some(user)
            }
            _ => None,
        })
        .collect();
    let Some(rows) = snapshot.lifecycle.histories.get(&snapshot.path) else {
        return false;
    };
    let durable: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] == "user" && &row["content"] == text)
        .collect();
    users.len() == 1
        && users[0]
            .client_message
            .as_ref()
            .is_some_and(|message| response["result"]["messageId"] == message.message_id)
        && durable.len() == 1
        && durable[0]["client_message"]["message_id"] == response["result"]["messageId"]
}

fn busy_fork_history_matches(
    before: &PromptSuccessSnapshot,
    after: &PromptSuccessSnapshot,
    request: &Value,
    response: &Value,
) -> bool {
    let Some(text) = request["params"]["prompt"]
        .as_array()
        .filter(|blocks| blocks.len() == 1 && blocks[0]["type"] == "text")
        .and_then(|blocks| blocks[0]["text"].as_str())
        .filter(|text| !text.is_empty())
    else {
        return false;
    };
    if !after.items.starts_with(&before.items) {
        return false;
    }
    let appended = &after.items[before.items.len()..];
    let users: Vec<_> = appended
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::User(user) => Some(user),
            _ => None,
        })
        .collect();
    let assistants: Vec<_> = appended
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .collect();
    let Some(old) = before.lifecycle.histories.get(&before.path) else {
        return false;
    };
    let Some(new) = after.lifecycle.histories.get(&after.path) else {
        return false;
    };
    if !new.starts_with(old) {
        return false;
    }
    let durable_users: Vec<_> = new[old.len()..]
        .iter()
        .filter(|row| row["type"] == "user")
        .collect();
    let durable_assistants: Vec<_> = new[old.len()..]
        .iter()
        .filter(|row| row["type"] == "assistant")
        .collect();
    users.len() == 1
        && users[0].content == text
        && users[0]
            .client_message
            .as_ref()
            .is_some_and(|message| response["result"]["messageId"] == message.message_id)
        && assistants.len() == 1
        && !assistants[0].content.is_empty()
        && assistants[0].tool_calls.is_empty()
        && durable_users.len() == 1
        && durable_users[0]["content"] == text
        && durable_users[0]["client_message"]["message_id"] == response["result"]["messageId"]
        && durable_assistants.len() == 1
        && durable_assistants[0]["content"] == assistants[0].content
}

fn busy_v1_admitted_user(snapshot: &PromptSuccessSnapshot, request: &Value) -> bool {
    let text = &request["params"]["prompt"][0]["text"];
    let users: Vec<_> = snapshot
        .items
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::User(user)
                if text.as_str() == Some(user.content.as_str()) =>
            {
                Some(user)
            }
            _ => None,
        })
        .collect();
    let Some(rows) = snapshot.lifecycle.histories.get(&snapshot.path) else {
        return false;
    };
    let durable: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] == "user" && &row["content"] == text)
        .collect();
    users.len() == 1
        && durable.len() == 1
        && users[0].client_message.as_ref().is_some_and(|msg| {
            durable[0]["client_message"]["message_id"] == msg.message_id
                && snapshot
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.prompt_id == msg.message_id)
        })
}

impl Observed {
    /// Negative control only: keep the real fork bracket and substitute only
    /// the measured completed sampler/turn owner into its after snapshot.
    /// Never returns an Observed value and therefore cannot record coverage.
    pub async fn busy_v1_completed_owner_control(
        rig: &PromptRig,
        ledger: &RpcLedger,
        mut case: BusyForkCase,
    ) -> Result<(), EvidenceError> {
        if !case.before.ready(true) || !case.after.ready(true) || !case.completed.ready(false) {
            return Err(EvidenceError::UnsettledBoundary);
        }
        case.after.prompt.active = case.completed.prompt.active;
        case.after.prompt.turn = case.completed.prompt.turn.clone();
        match Self::busy_v1_fork_written(rig, ledger, case).await {
            Err(error) => Err(error),
            Ok(_) => Err(EvidenceError::UnsupportedEffectProof),
        }
    }

    pub async fn busy_v1_fork_written(
        rig: &PromptRig,
        ledger: &RpcLedger,
        case: BusyForkCase,
    ) -> Result<Self, EvidenceError> {
        let method = MethodKey::new(1, "agent", "session/fork", "request");
        if rig.protocol_flavor() != acp::ProtocolFlavor::V1 || case.method != method {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let gateway = rig.gateway();
        let snapshots = [
            &case.initial,
            &case.before,
            &case.after,
            &case.completed,
            &case.next,
        ];
        if snapshots
            .iter()
            .any(|s| s.prompt.lifecycle.connection != gateway.connection_id())
            || case.retired.lifecycle.connection != gateway.connection_id()
        {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if negotiated_protocol(&sent, received) != Some(1) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let prompt_method = MethodKey::new(1, "agent", "session/prompt", "request");
        let (request, response) = ledger.selected_exchange(&method, &case.id)?;
        let (admission, admitted) = ledger.selected_exchange(&prompt_method, &case.admission)?;
        let (followup, followed) = ledger.selected_exchange(&prompt_method, &case.followup)?;
        let (close, closed) = ledger.selected_exchange(
            &MethodKey::new(1, "agent", "session/close", "request"),
            &case.close,
        )?;
        let position = |frames: &[Value], frame: &Value| {
            frames
                .iter()
                .position(|f| f == frame)
                .ok_or(EvidenceError::LiveSequenceNotProven)
        };
        let a = position(&sent, &admission)?;
        let f = position(&sent, &request)?;
        let n = position(&sent, &followup)?;
        let c = position(&sent, &close)?;
        let ar = position(received, &admitted)?;
        let fr = position(received, &response)?;
        let nr = position(received, &followed)?;
        let cr = position(received, &closed)?;
        let initial = &case.initial.prompt;
        let before = &case.before.prompt;
        let after = &case.after.prompt;
        let completed = &case.completed.prompt;
        let next = &case.next.prompt;
        let retired = &case.retired;
        if initial.lifecycle.sent_frames != a
            || a + 1 != f
            || before.lifecycle.sent_frames != f
            || after.lifecycle.sent_frames != f + 1
            || completed.lifecycle.sent_frames != f + 1
            || n != f + 1
            || next.lifecycle.sent_frames != n + 1
            || c != n + 1
            || retired.lifecycle.sent_frames != c + 1
            || c + 1 != sent.len()
            || initial.lifecycle.received_frames > before.lifecycle.received_frames
            || before.lifecycle.received_frames > fr
            || fr >= after.lifecycle.received_frames
            || after.lifecycle.received_frames > ar
            || ar >= completed.lifecycle.received_frames
            || completed.lifecycle.received_frames > nr
            || nr >= next.lifecycle.received_frames
            || next.lifecycle.received_frames > cr
            || cr >= retired.lifecycle.received_frames
            || retired.lifecycle.received_frames != received.len()
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        if v1::ClientRequest::parse_message("session/fork", &request["params"]).is_err()
            || request["params"]["sessionId"] != case.session
            || request["params"]["cwd"] != json!(rig.cwd())
            || response.get("result").is_some()
            || response["error"]["code"] != -32600
        {
            return Err(EvidenceError::WrongOutcome);
        }
        for (request, response) in [(&admission, &admitted), (&followup, &followed)] {
            if v1::ClientRequest::parse_message("session/prompt", &request["params"]).is_err()
                || request["params"]["sessionId"] != case.session
                || response.get("error").is_some()
                || serde_json::from_value::<v1::PromptResponse>(response["result"].clone())
                    .map_or(true, |typed| typed.stop_reason != v1::StopReason::EndTurn)
            {
                return Err(EvidenceError::WrongOutcome);
            }
        }
        let wrong_effect = || EvidenceError::WrongEffect {
            effect: "BusyForkRejected".into(),
            sessions_before: before.lifecycle.sessions,
            sessions_after: after.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: after.lifecycle.histories.len(),
        };
        // Distinct classification lets the completed-owner control verify this
        // exact guard, even if a later continuation check also rejects it.
        if !case.before.preserves_busy_owner(&case.after) {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkOwner".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if !busy_fork_config_matches(&case.before.config, &case.after.config, true)
            || case.before.sidecar != case.after.sidecar
        {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkConfig".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if before.items != after.items
            || !before.lifecycle.same_state(&after.lifecycle)
            || case.before.storage != case.after.storage
        {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkHistory".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if snapshots.iter().any(|s| {
            s.prompt.session != case.session
                || s.prompt.native != initial.native
                || s.prompt.path != initial.path
                || s.prompt.lifecycle.sessions != 1
                || s.prompt.lifecycle.native(&case.session) != Some(initial.native.as_str())
                || s.prompt.lifecycle.histories.len() != 1
                || s.prompt.lifecycle.history_for(&initial.native) != Some(&initial.path)
                || s.prompt.lifecycle.negotiated.generation
                    != initial.lifecycle.negotiated.generation
                || s.prompt.lifecycle.negotiated.capabilities
                    != initial.lifecycle.negotiated.capabilities
        }) || !case.initial.ready(false)
            || !case.completed.ready(false)
            || !case.next.ready(false)
            || initial.submits != 0
            || completed.submits != 1
            || next.submits != 2
            || !busy_fork_config_matches(&case.initial.config, &case.before.config, false)
            || !busy_fork_config_matches(&case.initial.config, &case.completed.config, true)
            || !busy_fork_config_matches(&case.initial.config, &case.next.config, true)
            || snapshots.iter().any(|s| s.sidecar != case.initial.sidecar)
            || !prompt_success_history_matches(
                initial,
                completed,
                &admission,
                &received[initial.lifecycle.received_frames..ar],
            )
            || !prompt_success_history_matches(
                completed,
                next,
                &followup,
                &received[completed.lifecycle.received_frames..nr],
            )
            || !before.items.starts_with(&initial.items)
            || !completed.items.starts_with(&after.items)
            || !busy_v1_admitted_user(before, &admission)
        {
            return Err(wrong_effect());
        }
        let Some(before_rows) = before.lifecycle.histories.get(&before.path) else {
            return Err(wrong_effect());
        };
        let Some(after_rows) = completed.lifecycle.histories.get(&completed.path) else {
            return Err(wrong_effect());
        };
        if !after_rows.starts_with(before_rows) {
            return Err(wrong_effect());
        }
        let observer = rig.observer_retirement;
        if observer.is_none() {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkObserver".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if !retired.all_owners_and_credits_retired()
            || retired.submits != 2
            || rig.prompt_retired_snapshot(&case.session)? != *retired
            || retired.lifecycle.histories != next.lifecycle.histories
            || retired.lifecycle.native(&case.session).is_some()
            || retired.lifecycle.negotiated != next.lifecycle.negotiated
            || observer.is_none_or(|observer| {
                observer.connection != gateway.connection_id()
                    || observer.counts
                        != (PromptSamplerCounts {
                            submits: 2,
                            active_requests: 0,
                        })
                    || observer.content_before_drop == 0
                    || observer.content_after_drop != 0
            })
            || read_config_sidecar(&next.path.with_extension("config.json"))
                .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?
                != case.next.sidecar
            || close["params"]["sessionId"] != case.session
            || closed.get("error").is_some()
            || !closed["result"].is_object()
        {
            return Err(wrong_effect());
        }
        if !rig.observed_clean_eof()
            || gateway.control().termination()
                != Some(agent_client_protocol::TransportTermination::Closed)
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let admission_written = confirm_written(&gateway, &case.admission).await?;
        let written = confirm_written(&gateway, &case.id).await?;
        let followup_written = confirm_written(&gateway, &case.followup).await?;
        let close_written = confirm_written(&gateway, &case.close).await?;
        if case.initial.response_written.is_some()
            || case.before.response_written.is_some()
            || !case.after.has_written(&case.id, &written)
            || !case
                .completed
                .has_written(&case.admission, &admission_written)
            || !case.next.has_written(&case.followup, &followup_written)
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        Ok(Self {
            method,
            dimension: Dimension::IllegalState,
            case_id: "same-rig-v1-busy-fork".into(),
            id: case.id,
            outcome: ResponseExpectation::Error(-32600),
            proof: ResponseProof::Written(written),
            effect: ObservedEffect::BusyV1ForkRejected {
                completion_written: admission_written,
                followup_written,
                close_written,
                submits: [before.submits, after.submits, next.submits],
            },
            sessions_before: before.lifecycle.sessions,
            sessions_after: after.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: after.lifecycle.histories.len(),
        })
    }

    pub async fn busy_fork_written(
        rig: &PromptRig,
        ledger: &RpcLedger,
        case: BusyForkCase,
    ) -> Result<Self, EvidenceError> {
        let method = MethodKey::new(2, "agent", "session/fork", "request");
        if rig.protocol_flavor() != acp::ProtocolFlavor::V2 || case.method != method {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let gateway = rig.gateway();
        let snapshots = [
            &case.initial,
            &case.before,
            &case.after,
            &case.completed,
            &case.next,
        ];
        if snapshots
            .iter()
            .any(|s| s.prompt.lifecycle.connection != gateway.connection_id())
            || case.retired.lifecycle.connection != gateway.connection_id()
        {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if negotiated_protocol(&sent, received) != Some(2) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let prompt_method = MethodKey::new(2, "agent", "session/prompt", "request");
        let (request, response) = ledger.selected_exchange(&method, &case.id)?;
        let (admission, admitted) = ledger.selected_exchange(&prompt_method, &case.admission)?;
        let (followup, followed) = ledger.selected_exchange(&prompt_method, &case.followup)?;
        let (close, closed) = ledger.selected_exchange(
            &MethodKey::new(2, "agent", "session/close", "request"),
            &case.close,
        )?;
        let position = |frames: &[Value], frame: &Value| {
            frames
                .iter()
                .position(|f| f == frame)
                .ok_or(EvidenceError::LiveSequenceNotProven)
        };
        let a = position(&sent, &admission)?;
        let f = position(&sent, &request)?;
        let n = position(&sent, &followup)?;
        let c = position(&sent, &close)?;
        let ar = position(received, &admitted)?;
        let fr = position(received, &response)?;
        let nr = position(received, &followed)?;
        let cr = position(received, &closed)?;
        let initial = &case.initial.prompt;
        let before = &case.before.prompt;
        let after = &case.after.prompt;
        let completed = &case.completed.prompt;
        let next = &case.next.prompt;
        let retired = &case.retired;
        if initial.lifecycle.sent_frames != a
            || a + 1 != f
            || before.lifecycle.sent_frames != f
            || after.lifecycle.sent_frames != f + 1
            || completed.lifecycle.sent_frames != f + 1
            || n != f + 1
            || next.lifecycle.sent_frames != n + 1
            || c != n + 1
            || retired.lifecycle.sent_frames != c + 1
            || c + 1 != sent.len()
            || initial.lifecycle.received_frames > ar
            || ar >= before.lifecycle.received_frames
            || before.lifecycle.received_frames > fr
            || fr >= after.lifecycle.received_frames
            || after.lifecycle.received_frames > completed.lifecycle.received_frames
            || completed.lifecycle.received_frames > nr
            || nr >= next.lifecycle.received_frames
            || next.lifecycle.received_frames > cr
            || cr >= retired.lifecycle.received_frames
            || retired.lifecycle.received_frames != received.len()
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        if v2::ClientRequest::parse_message("session/fork", &request["params"]).is_err()
            || request["params"]["sessionId"] != case.session
            || request["params"]["cwd"] != json!(rig.cwd())
            || request["params"]["mcpServers"] != json!([])
            || response.get("result").is_some()
            || response["error"]["code"] != -32600
        {
            return Err(EvidenceError::WrongOutcome);
        }
        for (request, response) in [(&admission, &admitted), (&followup, &followed)] {
            if v2::ClientRequest::parse_message("session/prompt", &request["params"]).is_err()
                || request["params"]["sessionId"] != case.session
                || response.get("error").is_some()
                || serde_json::from_value::<v2::PromptResponse>(response["result"].clone()).is_err()
                || response["result"]["messageId"]
                    .as_str()
                    .is_none_or(|id| id.is_empty())
            {
                return Err(EvidenceError::WrongOutcome);
            }
        }
        let wrong_effect = || EvidenceError::WrongEffect {
            effect: "BusyForkRejected".into(),
            sessions_before: before.lifecycle.sessions,
            sessions_after: after.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: after.lifecycle.histories.len(),
        };
        // Distinct classification lets the completed-owner control verify this
        // exact guard, even if a later continuation check also rejects it.
        if !case.before.preserves_busy_owner(&case.after) {
            eprintln!(
                "V2 busy fork owner changed: content_bytes={} -> {}, active={} -> {}, submits={} -> {}",
                before.content_bytes, after.content_bytes, before.active, after.active,
                before.submits, after.submits,
            );
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkOwner".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if !busy_fork_config_matches(&case.before.config, &case.after.config, true)
            || case.before.sidecar != case.after.sidecar
        {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkConfig".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if before.items != after.items
            || !before.lifecycle.same_state(&after.lifecycle)
            || case.before.storage != case.after.storage
        {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkHistory".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if snapshots.iter().any(|s| {
            s.prompt.session != case.session
                || s.prompt.native != initial.native
                || s.prompt.path != initial.path
                || s.prompt.lifecycle.sessions != 1
                || s.prompt.lifecycle.native(&case.session) != Some(initial.native.as_str())
                || s.prompt.lifecycle.histories.len() != 1
                || s.prompt.lifecycle.history_for(&initial.native) != Some(&initial.path)
                || s.prompt.lifecycle.negotiated.generation
                    != initial.lifecycle.negotiated.generation
                || s.prompt.lifecycle.negotiated.capabilities
                    != initial.lifecycle.negotiated.capabilities
        }) || !case.initial.ready(false)
            || !case.completed.ready(false)
            || !case.next.ready(false)
            || initial.submits != 0
            || completed.submits != 1
            || next.submits != 2
            || !busy_fork_config_matches(&case.initial.config, &case.before.config, false)
            || !busy_fork_config_matches(&case.initial.config, &case.completed.config, true)
            || !busy_fork_config_matches(&case.initial.config, &case.next.config, true)
            || snapshots.iter().any(|s| s.sidecar != case.initial.sidecar)
            || !busy_fork_history_matches(initial, completed, &admission, &admitted)
            || !busy_fork_history_matches(completed, next, &followup, &followed)
            || !before.items.starts_with(&initial.items)
            || !completed.items.starts_with(&after.items)
            || !busy_fork_admitted_user(before, &admission, &admitted)
            || before
                .turn
                .as_ref()
                .is_none_or(|turn| admitted["result"]["messageId"] != turn.prompt_id)
        {
            return Err(wrong_effect());
        }
        let Some(before_rows) = before.lifecycle.histories.get(&before.path) else {
            return Err(wrong_effect());
        };
        let Some(after_rows) = completed.lifecycle.histories.get(&completed.path) else {
            return Err(wrong_effect());
        };
        if !after_rows.starts_with(before_rows) {
            return Err(wrong_effect());
        }
        // Real idle observations establish termination, never notification Written.
        for (start, end) in [
            (
                after.lifecycle.received_frames,
                completed.lifecycle.received_frames,
            ),
            (nr + 1, next.lifecycle.received_frames),
        ] {
            if !received[start..end].iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["sessionId"] == case.session
                    && frame["params"]["update"]["sessionUpdate"] == "state_update"
                    && frame["params"]["update"]["state"] == "idle"
                    && frame["params"]["update"]["stopReason"] == "end_turn"
            }) {
                return Err(wrong_effect());
            }
        }
        let observer = rig.observer_retirement;
        if observer.is_none() {
            return Err(EvidenceError::WrongEffect {
                effect: "BusyForkObserver".into(),
                sessions_before: before.lifecycle.sessions,
                sessions_after: after.lifecycle.sessions,
                histories_before: before.lifecycle.histories.len(),
                histories_after: after.lifecycle.histories.len(),
            });
        }
        if !retired.all_owners_and_credits_retired()
            || retired.submits != 2
            || rig.prompt_retired_snapshot(&case.session)? != *retired
            || retired.lifecycle.histories != next.lifecycle.histories
            || retired.lifecycle.native(&case.session).is_some()
            || retired.lifecycle.negotiated != next.lifecycle.negotiated
            || observer.is_none_or(|observer| {
                observer.connection != gateway.connection_id()
                    || observer.counts
                        != (PromptSamplerCounts {
                            submits: 2,
                            active_requests: 0,
                        })
                    || observer.content_before_drop == 0
                    || observer.content_after_drop != 0
            })
            || read_config_sidecar(&next.path.with_extension("config.json"))
                .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?
                != case.next.sidecar
            || close["params"]["sessionId"] != case.session
            || closed.get("error").is_some()
            || !closed["result"].is_object()
        {
            return Err(wrong_effect());
        }
        if !rig.observed_clean_eof()
            || gateway.control().termination()
                != Some(agent_client_protocol::TransportTermination::Closed)
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let admission_written = confirm_written(&gateway, &case.admission).await?;
        let written = confirm_written(&gateway, &case.id).await?;
        let followup_written = confirm_written(&gateway, &case.followup).await?;
        let close_written = confirm_written(&gateway, &case.close).await?;
        if case.initial.response_written.is_some()
            || !case.before.has_written(&case.admission, &admission_written)
            || !case.after.has_written(&case.id, &written)
            || !case.completed.has_written(&case.id, &written)
            || !case.next.has_written(&case.followup, &followup_written)
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        Ok(Self {
            method,
            dimension: Dimension::IllegalState,
            case_id: "same-rig-v2-busy-fork".into(),
            id: case.id,
            outcome: ResponseExpectation::Error(-32600),
            proof: ResponseProof::Written(written),
            effect: ObservedEffect::BusyForkRejected {
                admission_written,
                followup_written,
                close_written,
                submits: [before.submits, after.submits, next.submits],
            },
            sessions_before: before.lifecycle.sessions,
            sessions_after: after.lifecycle.sessions,
            histories_before: before.lifecycle.histories.len(),
            histories_after: after.lifecycle.histories.len(),
        })
    }
}

// Check the actual live v2 assistant update against the one assistant item
// appended to this same session's immutable history. The notification is an
// observation, not a claim that its individual Written ticket was attributed.
fn busy_fork_v2_live_assistant_matches(
    before: &PromptSuccessSnapshot,
    after: &PromptSuccessSnapshot,
    frames: &[Value],
) -> bool {
    if !after.items.starts_with(&before.items) {
        return false;
    }
    let mut assistants = after.items[before.items.len()..]
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::Assistant(assistant) => Some(assistant),
            _ => None,
        });
    let Some(assistant) = assistants.next() else {
        return false;
    };
    if assistants.next().is_some()
        || assistant.content.is_empty()
        || !assistant.tool_calls.is_empty()
    {
        return false;
    }
    frames.iter().any(|frame| {
        let update = &frame["params"]["update"];
        frame["method"] == "session/update"
            && frame["params"]["sessionId"] == before.session
            && update["sessionUpdate"] == "agent_message"
            && update["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && update["content"].as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block["type"] == "text" && block["text"] == assistant.content)
            })
    })
}

/// Evaluate only the actual live assistant guard at two real snapshots from
/// this rig. A false result is not an Observed or a coverage registration.
pub fn busy_v2_prompt_live_assistant_matches(
    rig: &PromptRig,
    before: &BusyForkSnapshot,
    after: &BusyForkSnapshot,
) -> bool {
    let first = &before.prompt;
    let last = &after.prompt;
    let connection = rig.gateway().connection_id();
    if rig.protocol_flavor() != acp::ProtocolFlavor::V2
        || first.lifecycle.connection != connection
        || last.lifecycle.connection != connection
        || first.session != last.session
    {
        return false;
    }
    let Some(frames) = rig
        .trace()
        .frames
        .get(first.lifecycle.received_frames..last.lifecycle.received_frames)
    else {
        return false;
    };
    busy_fork_v2_live_assistant_matches(first, last, frames)
}

/// Synthetic sensitivity control only. It starts from an actual successful
/// same-rig window and its immutable history, then removes exactly the unique
/// matching frame from a copy. The copy is never used to create an Observed.
pub fn busy_v2_prompt_live_assistant_removed_frame_control(
    rig: &PromptRig,
    before: &BusyForkSnapshot,
    after: &BusyForkSnapshot,
) -> Option<bool> {
    if !busy_v2_prompt_live_assistant_matches(rig, before, after) {
        return None;
    }
    let first = &before.prompt;
    let last = &after.prompt;
    let start = first.lifecycle.received_frames;
    let end = last.lifecycle.received_frames;
    let frames = &rig.trace().frames;
    let window = frames.get(start..end)?;
    let mut matching = window.iter().enumerate().filter_map(|(index, frame)| {
        busy_fork_v2_live_assistant_matches(first, last, std::slice::from_ref(frame))
            .then_some(index)
    });
    let index = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    let mut synthetic_trace = frames.to_vec();
    synthetic_trace.remove(start + index);
    let synthetic_window = synthetic_trace.get(start..end.checked_sub(1)?)?;
    Some(!busy_fork_v2_live_assistant_matches(
        first,
        last,
        synthetic_window,
    ))
}

impl Observed {
    /// Reuses the same actual busy-fork scene, but returns a separately
    /// correlated prompt observation using that prompt's own response ticket.
    pub async fn busy_v2_prompt_written(
        rig: &PromptRig,
        ledger: &RpcLedger,
        case: BusyForkCase,
    ) -> Result<Self, EvidenceError> {
        let method = MethodKey::new(2, "agent", "session/prompt", "request");
        if rig.protocol_flavor() != acp::ProtocolFlavor::V2 {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        // This independently validates the entire same-connection transcript,
        // typed prompt responses, immutable session/history boundaries, sampler
        // counts, idle observations, follow-up, EOF and owner retirement. Its
        // fork ticket is not used as the prompt's response proof below.
        Self::busy_fork_written(rig, ledger, case.clone()).await?;
        let (request, response) = ledger.selected_exchange(&method, &case.admission)?;
        if v2::ClientRequest::parse_message("session/prompt", &request["params"]).is_err()
            || request["params"]["sessionId"] != case.session
            || response.get("error").is_some()
            || serde_json::from_value::<v2::PromptResponse>(response["result"].clone()).is_err()
            || response["result"]["messageId"]
                .as_str()
                .is_none_or(|id| id.is_empty())
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let wrong_effect = || EvidenceError::WrongEffect {
            effect: "PromptSucceeded".into(),
            sessions_before: case.initial.prompt.lifecycle.sessions,
            sessions_after: case.completed.prompt.lifecycle.sessions,
            histories_before: case.initial.prompt.lifecycle.histories.len(),
            histories_after: case.completed.prompt.lifecycle.histories.len(),
        };
        if !busy_v2_prompt_live_assistant_matches(rig, &case.after, &case.completed)
            || !busy_v2_prompt_live_assistant_matches(rig, &case.completed, &case.next)
        {
            return Err(wrong_effect());
        }
        let gateway = rig.gateway();
        let written = confirm_written(&gateway, &case.admission).await?;
        let followup_written = confirm_written(&gateway, &case.followup).await?;
        let close_written = confirm_written(&gateway, &case.close).await?;
        if !case.before.has_written(&case.admission, &written)
            || !case.next.has_written(&case.followup, &followup_written)
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        let observer = rig
            .observer_retirement
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        Ok(Self {
            method,
            dimension: Dimension::Success,
            case_id: "same-rig-v2-prompt-success".into(),
            id: case.admission,
            outcome: ResponseExpectation::Success,
            proof: ResponseProof::Written(written),
            effect: ObservedEffect::PromptSucceeded {
                followup: case.followup,
                followup_written,
                close_written,
                content_bytes: [
                    case.initial.prompt.content_bytes,
                    case.completed.prompt.content_bytes,
                    case.next.prompt.content_bytes,
                    observer.content_before_drop,
                    case.retired.content_bytes,
                ],
            },
            sessions_before: case.initial.prompt.lifecycle.sessions,
            sessions_after: case.completed.prompt.lifecycle.sessions,
            histories_before: case.initial.prompt.lifecycle.histories.len(),
            histories_after: case.completed.prompt.lifecycle.histories.len(),
        })
    }
}

// Private measurements of the ConnectionAuth actually installed in one rig.
// No credential state or provider name is included in a report.
#[derive(Clone, PartialEq, Eq)]
struct AuthState {
    target: String,
    target_grant: bool,
    any_grant: bool,
    generation: u64,
}

fn read_auth_state(auth: &acp::ConnectionAuth) -> Result<AuthState, EvidenceError> {
    let generation = auth.generation();
    let target = auth.target().to_owned();
    let target_grant = auth.has_grant(&target);
    let any_grant = auth.has_any_grant();
    if generation != auth.generation() {
        return Err(EvidenceError::UnsettledBoundary);
    }
    Ok(AuthState {
        target,
        target_grant,
        any_grant,
        generation,
    })
}

/// Measurements originate from a live rig. The test-only negative control below
/// can substitute individual receipt components without constructing evidence.
#[derive(Clone)]
pub struct AuthSnapshot {
    lifecycle: LifecycleSnapshot,
    auth: std::sync::Arc<acp::ConnectionAuth>,
    state: AuthState,
    response_written: Option<(RpcId, WrittenProof)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermitOutcome {
    Issued,
    AuthRequired,
}

/// The outcome is measured by ConnectionAuth::begin_turn, never caller supplied.
#[derive(Clone)]
pub struct AuthPermitProof {
    connection: acp::ConnectionId,
    auth: std::sync::Arc<acp::ConnectionAuth>,
    state_before_probe: AuthState,
    sent_frames: usize,
    received_frames: usize,
    outcome: PermitOutcome,
}

fn check_v1_auth_advertisement(
    init_response: &Value,
    request: &Value,
) -> Result<(), EvidenceError> {
    let raw_methods = init_response["result"]["authMethods"]
        .as_array()
        .ok_or(EvidenceError::AuthMethodNotAdvertised)?;
    if raw_methods.len() > 128 {
        return Err(EvidenceError::UnsupportedEffectProof);
    }
    let initialized: v1::InitializeResponse =
        serde_json::from_value(init_response["result"].clone())
            .map_err(|_| EvidenceError::WrongOutcome)?;
    let requested: v1::AuthenticateRequest = serde_json::from_value(request["params"].clone())
        .map_err(|_| EvidenceError::WrongOutcome)?;
    let raw_matches = raw_methods
        .iter()
        .filter(|method| method.get("id") == request["params"].get("methodId"))
        .count();
    let mut matches = initialized
        .auth_methods
        .iter()
        .filter(|method| method.id() == &requested.method_id);
    if raw_matches != 1
        || !matches!(matches.next(), Some(v1::AuthMethod::Agent(_)))
        || matches.next().is_some()
    {
        return Err(EvidenceError::AuthMethodNotAdvertised);
    }
    Ok(())
}

impl AuthSnapshot {
    pub async fn capture(
        rig: &crate::common::runtime::AcpTestRig,
        response: Option<&RpcId>,
    ) -> Result<Self, EvidenceError> {
        let gateway = rig.gateway();
        let response_written = match response {
            Some(id) => Some((id.clone(), confirm_written(&gateway, id).await?)),
            None => None,
        };
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        let initial = read_auth_state(&auth)?;
        let lifecycle = LifecycleSnapshot::capture(rig, &[])
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        let current = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        if !std::sync::Arc::ptr_eq(&auth, &current)
            || initial != read_auth_state(&current)?
            || lifecycle.sent_frames != rig.sent_frame_count()
            || lifecycle.received_frames != rig.trace().frames.len()
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        Ok(Self {
            lifecycle,
            auth,
            state: initial,
            response_written,
        })
    }

    /// Synthesize negative controls from two real receipts on the same rig.
    /// Only one component is replaced in each clone; the target ID, connection,
    /// state and boundary stay identical to the original snapshot. The clones
    /// are for rejection tests and must never be recorded as observations.
    #[cfg(test)]
    pub fn synthetic_mismatched_written_components(&self, alternate: &Self) -> (Self, Self) {
        assert!(std::sync::Arc::ptr_eq(&self.auth, &alternate.auth));
        assert!(self.state == alternate.state);
        assert_eq!(self.lifecycle, alternate.lifecycle);
        let (id, written) = self
            .response_written
            .as_ref()
            .expect("target response Written");
        let (other_id, other) = alternate
            .response_written
            .as_ref()
            .expect("alternate response Written");
        assert_ne!(id, other_id);
        assert_eq!(written.connection, other.connection);
        assert_ne!(written.ticket, other.ticket);
        assert_ne!(written.flush, other.flush);

        let mut wrong_ticket = self.clone();
        wrong_ticket.response_written.as_mut().unwrap().1.ticket = other.ticket;
        let mut wrong_flush = self.clone();
        wrong_flush.response_written.as_mut().unwrap().1.flush = other.flush;
        (wrong_ticket, wrong_flush)
    }

    /// Inspect only the actual rig's initialize response and actual selected
    /// authenticate request. This is a validator, not an evidence constructor.
    pub async fn require_v1_advertised_method(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        id: &RpcId,
    ) -> Result<(), EvidenceError> {
        if rig.protocol_flavor() != acp::ProtocolFlavor::V1 {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let gateway = rig.gateway();
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        if self.lifecycle.connection != gateway.connection_id()
            || !std::sync::Arc::ptr_eq(&self.auth, &auth)
        {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if negotiated_protocol(&sent, received) != Some(1) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let first = sent.first().ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let init_id = first
            .get("id")
            .and_then(rpc_id)
            .ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let (init_request, init_response) = ledger.selected_exchange(
            &MethodKey::new(1, "agent", "initialize", "request"),
            &init_id,
        )?;
        let (request, _) =
            ledger.selected_exchange(&MethodKey::new(1, "agent", "authenticate", "request"), id)?;
        let request_index = sent
            .iter()
            .position(|frame| frame == &request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let init_response_index = received
            .iter()
            .position(|frame| frame == &init_response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        if init_request != *first
            || request_index != self.lifecycle.sent_frames
            || init_response_index >= self.lifecycle.received_frames
            || !ledger.prefix_is_settled(self.lifecycle.sent_frames, self.lifecycle.received_frames)
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        let _: v1::InitializeRequest = serde_json::from_value(init_request["params"].clone())
            .map_err(|_| EvidenceError::WrongOutcome)?;
        confirm_written(&gateway, &init_id).await?;
        check_v1_auth_advertisement(&init_response, &request)
    }

    /// Validate the actual v2 initialize exchange on this connection. Login
    /// binds the advertised method to its own typed request; logout requires
    /// the same configured Agent capability and independently validates its
    /// own typed exchange in `auth_success`.
    async fn require_v2_advertised_method(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        login_id: Option<&RpcId>,
    ) -> Result<(), EvidenceError> {
        if rig.protocol_flavor() != acp::ProtocolFlavor::V2 {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let gateway = rig.gateway();
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        if self.lifecycle.connection != gateway.connection_id()
            || !std::sync::Arc::ptr_eq(&self.auth, &auth)
        {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if negotiated_protocol(&sent, received) != Some(2) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let first = sent.first().ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let init_id = first
            .get("id")
            .and_then(rpc_id)
            .ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let (init_request, init_response) = ledger.selected_exchange(
            &MethodKey::new(2, "agent", "initialize", "request"),
            &init_id,
        )?;
        let init_response_index = received
            .iter()
            .position(|frame| frame == &init_response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        if init_request != *first
            || init_response_index >= self.lifecycle.received_frames
            || !ledger.prefix_is_settled(self.lifecycle.sent_frames, self.lifecycle.received_frames)
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        let _: v2::InitializeRequest = serde_json::from_value(init_request["params"].clone())
            .map_err(|_| EvidenceError::WrongOutcome)?;
        confirm_written(&gateway, &init_id).await?;
        let method_id = if let Some(id) = login_id {
            let (request, _) = ledger
                .selected_exchange(&MethodKey::new(2, "agent", "auth/login", "request"), id)?;
            let request_index = sent
                .iter()
                .position(|frame| frame == &request)
                .ok_or(EvidenceError::LiveSequenceNotProven)?;
            if request_index != self.lifecycle.sent_frames {
                return Err(EvidenceError::LiveSequenceNotProven);
            }
            let requested: v2::LoginAuthRequest = serde_json::from_value(request["params"].clone())
                .map_err(|_| EvidenceError::WrongOutcome)?;
            requested.method_id
        } else {
            v2::AuthMethodId::new(acp::CONFIGURED_CREDENTIALS)
        };
        check_v2_auth_advertisement(&init_response, &method_id)
    }

    /// Take a pure snapshot first: begin_turn may reload credentials and advance
    /// generation. Its own outcome is kept as a distinct real measurement.
    pub fn probe_permit(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        scope: &protocol::ProviderScope,
    ) -> Result<AuthPermitProof, EvidenceError> {
        use sampler::SamplingAccess;

        let gateway = rig.gateway();
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        let current = LifecycleSnapshot::capture(rig, &[])
            .map_err(|_| EvidenceError::LifecycleSnapshotUnavailable)?;
        if gateway.connection_id() != self.lifecycle.connection
            || !std::sync::Arc::ptr_eq(&auth, &self.auth)
            || read_auth_state(&auth)? != self.state
            || scope.provider_id != self.state.target
            || !self.lifecycle.same_state(&current)
            || self.lifecycle.negotiated != current.negotiated
            || self.lifecycle.sent_frames != current.sent_frames
            || self.lifecycle.received_frames != current.received_frames
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let outcome = match auth.begin_turn(scope) {
            Ok(permit) if permit.scope() == scope => PermitOutcome::Issued,
            Err(sampler::SamplingAccessError::AuthRequired) => PermitOutcome::AuthRequired,
            _ => return Err(EvidenceError::UnsupportedEffectProof),
        };
        Ok(AuthPermitProof {
            connection: gateway.connection_id(),
            auth,
            state_before_probe: self.state.clone(),
            sent_frames: self.lifecycle.sent_frames,
            received_frames: self.lifecycle.received_frames,
            outcome,
        })
    }
}

#[derive(Clone)]
pub struct AuthCase {
    pub method: MethodKey,
    pub id: RpcId,
    pub before: AuthSnapshot,
    pub after: AuthSnapshot,
    pub permit: AuthPermitProof,
}

// Only a real, nonempty typed advertisement can prove a selected method absent.
// Checking the raw list as well prevents skipped malformed entries from creating
// an apparent absence in the schema's tolerant auth-method decoder.
fn check_unadvertised_auth_method(
    version: u32,
    init_response: &Value,
    request: &Value,
) -> Result<(), EvidenceError> {
    let raw = init_response["result"]["authMethods"]
        .as_array()
        .filter(|methods| !methods.is_empty() && methods.len() <= 128)
        .ok_or(EvidenceError::AuthMethodNotAdvertised)?;
    let absent = match version {
        1 => {
            let requested: v1::AuthenticateRequest =
                serde_json::from_value(request["params"].clone())
                    .map_err(|_| EvidenceError::WrongOutcome)?;
            let initialized: v1::InitializeResponse =
                serde_json::from_value(init_response["result"].clone())
                    .map_err(|_| EvidenceError::WrongOutcome)?;
            raw.len() == initialized.auth_methods.len()
                && initialized
                    .auth_methods
                    .iter()
                    .any(|method| matches!(method, v1::AuthMethod::Agent(_)))
                && raw
                    .iter()
                    .all(|method| method.get("id") != request["params"].get("methodId"))
                && initialized
                    .auth_methods
                    .iter()
                    .all(|method| method.id() != &requested.method_id)
        }
        2 => {
            let requested: v2::LoginAuthRequest = serde_json::from_value(request["params"].clone())
                .map_err(|_| EvidenceError::WrongOutcome)?;
            let initialized: v2::InitializeResponse =
                serde_json::from_value(init_response["result"].clone())
                    .map_err(|_| EvidenceError::WrongOutcome)?;
            raw.len() == initialized.auth_methods.len()
                && initialized
                    .auth_methods
                    .iter()
                    .any(|method| matches!(method, v2::AuthMethod::Agent(_)))
                && raw
                    .iter()
                    .all(|method| method.get("methodId") != request["params"].get("methodId"))
                && initialized
                    .auth_methods
                    .iter()
                    .all(|method| method.method_id() != &requested.method_id)
        }
        _ => return Err(EvidenceError::WrongProtocolFlavor),
    };
    if !absent {
        return Err(EvidenceError::AuthMethodNotAdvertised);
    }
    Ok(())
}

impl Observed {
    /// Prove a typed login for an unadvertised method was rejected on this
    /// connection, left auth unchanged, and cannot issue a subsequent permit.
    pub async fn auth_invalid_params(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: AuthCase,
    ) -> Result<Self, EvidenceError> {
        let version = rig.protocol_flavor().version();
        if case.method.version != version {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let name = if version == 1 {
            "authenticate"
        } else {
            "auth/login"
        };
        if case.method != MethodKey::new(version, "agent", name, "request") {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        let gateway = rig.gateway();
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        if case.before.lifecycle.connection != gateway.connection_id()
            || case.after.lifecycle.connection != gateway.connection_id()
            || case.permit.connection != gateway.connection_id()
            || !std::sync::Arc::ptr_eq(&case.before.auth, &auth)
            || !std::sync::Arc::ptr_eq(&case.after.auth, &auth)
            || !std::sync::Arc::ptr_eq(&case.permit.auth, &auth)
        {
            return Err(EvidenceError::WrongConnection);
        }
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: format!("same-rig-v{version}-auth-invalid-params"),
                method: case.method.clone(),
                dimension: Dimension::InvalidParams,
                id: case.id.clone(),
                expectation: ResponseExpectation::Error(-32602),
                before: case.before.lifecycle.clone(),
                after: case.after.lifecycle.clone(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await?;
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let first = sent.first().ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let init_id = first
            .get("id")
            .and_then(rpc_id)
            .ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let (init_request, init_response) = ledger.selected_exchange(
            &MethodKey::new(version, "agent", "initialize", "request"),
            &init_id,
        )?;
        let typed_init = if version == 1 {
            serde_json::from_value::<v1::InitializeRequest>(init_request["params"].clone()).is_ok()
        } else {
            serde_json::from_value::<v2::InitializeRequest>(init_request["params"].clone()).is_ok()
        };
        if !typed_init
            || &init_request != first
            || rig
                .trace()
                .frames
                .iter()
                .position(|frame| frame == &init_response)
                .is_none_or(|index| index >= case.before.lifecycle.received_frames)
        {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        confirm_written(&gateway, &init_id).await?;
        let (request, _) = ledger.selected_exchange(&case.method, &case.id)?;
        check_unadvertised_auth_method(version, &init_response, &request)?;
        let before = &case.before.state;
        let after = &case.after.state;
        let permit = &case.permit;
        if before != after
            || before.target_grant
            || before.any_grant
            || case.before.lifecycle.negotiated.generation == 0
            || case.before.lifecycle.negotiated != case.after.lifecycle.negotiated
            || permit.outcome != PermitOutcome::AuthRequired
            || permit.state_before_probe != *after
            || permit.sent_frames != case.after.lifecycle.sent_frames
            || permit.received_frames != case.after.lifecycle.received_frames
        {
            return Err(EvidenceError::WrongEffect {
                effect: "AuthUnchanged".into(),
                sessions_before: case.before.lifecycle.sessions,
                sessions_after: case.after.lifecycle.sessions,
                histories_before: case.before.lifecycle.histories.len(),
                histories_after: case.after.lifecycle.histories.len(),
            });
        }
        let ResponseProof::Written(written) = &observed.proof else {
            return Err(EvidenceError::WrittenNotConfirmed);
        };
        if !case
            .after
            .response_written
            .as_ref()
            .is_some_and(|(id, proof)| {
                id == &case.id
                    && proof.connection == written.connection
                    && proof.ticket == written.ticket
                    && proof.flush == written.flush
            })
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        observed.effect = ObservedEffect::AuthUnchanged {
            generation: after.generation,
        };
        Ok(observed)
    }
}

impl Observed {
    /// A malformed logout must preserve this connection's active grant and a
    /// real next permit. This is separate from rejected login's no-grant proof.
    pub async fn logout_invalid_params(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: AuthCase,
    ) -> Result<Self, EvidenceError> {
        let version = rig.protocol_flavor().version();
        if case.method.version != version {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let name = if version == 1 {
            "logout"
        } else {
            "auth/logout"
        };
        if case.method != MethodKey::new(version, "agent", name, "request") {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        let gateway = rig.gateway();
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        if case.before.lifecycle.connection != gateway.connection_id()
            || case.after.lifecycle.connection != gateway.connection_id()
            || case.permit.connection != gateway.connection_id()
            || !std::sync::Arc::ptr_eq(&case.before.auth, &auth)
            || !std::sync::Arc::ptr_eq(&case.after.auth, &auth)
            || !std::sync::Arc::ptr_eq(&case.permit.auth, &auth)
        {
            return Err(EvidenceError::WrongConnection);
        }
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: format!("same-rig-v{version}-logout-invalid-params"),
                method: case.method.clone(),
                dimension: Dimension::InvalidParams,
                id: case.id.clone(),
                expectation: ResponseExpectation::Error(-32602),
                before: case.before.lifecycle.clone(),
                after: case.after.lifecycle.clone(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await?;
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let first = sent.first().ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let init_id = first
            .get("id")
            .and_then(rpc_id)
            .ok_or(EvidenceError::UnnegotiatedProtocol)?;
        let (init_request, init_response) = ledger.selected_exchange(
            &MethodKey::new(version, "agent", "initialize", "request"),
            &init_id,
        )?;
        let typed_init = if version == 1 {
            serde_json::from_value::<v1::InitializeRequest>(init_request["params"].clone()).is_ok()
        } else {
            serde_json::from_value::<v2::InitializeRequest>(init_request["params"].clone()).is_ok()
        };
        if !typed_init
            || &init_request != first
            || rig
                .trace()
                .frames
                .iter()
                .position(|frame| frame == &init_response)
                .is_none_or(|index| index >= case.before.lifecycle.received_frames)
        {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        confirm_written(&gateway, &init_id).await?;
        let (request, _) = ledger.selected_exchange(&case.method, &case.id)?;
        let invalid = if version == 1 {
            matches!(v1::ClientRequest::parse_message(name, &request["params"]),
                Err(error) if error.code == agent_client_protocol::ErrorCode::InvalidParams)
        } else {
            matches!(v2::ClientRequest::parse_message(name, &request["params"]),
                Err(error) if error.code == agent_client_protocol::ErrorCode::InvalidParams)
        };
        if !invalid {
            return Err(EvidenceError::WrongOutcome);
        }
        let before = &case.before.state;
        let after = &case.after.state;
        let permit = &case.permit;
        if before != after
            || !before.target_grant
            || !before.any_grant
            || case.before.lifecycle.negotiated.generation == 0
            || case.before.lifecycle.negotiated != case.after.lifecycle.negotiated
            || permit.outcome != PermitOutcome::Issued
            || permit.state_before_probe != *after
            || permit.sent_frames != case.after.lifecycle.sent_frames
            || permit.received_frames != case.after.lifecycle.received_frames
        {
            return Err(EvidenceError::WrongEffect {
                effect: "AuthGrantPreserved".into(),
                sessions_before: case.before.lifecycle.sessions,
                sessions_after: case.after.lifecycle.sessions,
                histories_before: case.before.lifecycle.histories.len(),
                histories_after: case.after.lifecycle.histories.len(),
            });
        }
        let ResponseProof::Written(written) = &observed.proof else {
            return Err(EvidenceError::WrittenNotConfirmed);
        };
        if !case
            .after
            .response_written
            .as_ref()
            .is_some_and(|(id, proof)| {
                id == &case.id
                    && proof.connection == written.connection
                    && proof.ticket == written.ticket
                    && proof.flush == written.flush
            })
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        observed.effect = ObservedEffect::AuthGrantPreserved {
            generation: after.generation,
        };
        Ok(observed)
    }
}

impl Observed {
    /// A narrow v1/v2 grant or revoke proof: actual typed exchange, same Gateway
    /// auth instance, private state brackets and an actual new permit check.
    pub async fn auth_success(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: AuthCase,
    ) -> Result<Self, EvidenceError> {
        let (version, login_name, logout_name) = match rig.protocol_flavor() {
            acp::ProtocolFlavor::V1 => (1, "authenticate", "logout"),
            acp::ProtocolFlavor::V2 => (2, "auth/login", "auth/logout"),
        };
        if case.method.version != version {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        let login = MethodKey::new(version, "agent", login_name, "request");
        let logout = MethodKey::new(version, "agent", logout_name, "request");
        let is_login = if case.method == login {
            true
        } else if case.method == logout {
            false
        } else {
            return Err(EvidenceError::UnsupportedEffectProof);
        };
        let gateway = rig.gateway();
        let current_auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        if case.before.lifecycle.connection != gateway.connection_id()
            || case.after.lifecycle.connection != gateway.connection_id()
            || case.permit.connection != gateway.connection_id()
            || !std::sync::Arc::ptr_eq(&case.before.auth, &current_auth)
            || !std::sync::Arc::ptr_eq(&case.after.auth, &current_auth)
            || !std::sync::Arc::ptr_eq(&case.permit.auth, &current_auth)
        {
            return Err(EvidenceError::WrongConnection);
        }
        let sent = rig
            .captured_sent_frames()
            .ok_or(EvidenceError::LiveInputNotProven)?;
        let received = &rig.trace().frames;
        if negotiated_protocol(&sent, received) != Some(version) {
            return Err(EvidenceError::UnnegotiatedProtocol);
        }
        ledger.validate().map_err(EvidenceError::InvalidCapture)?;
        if !ledger.direction_matches(Direction::ClientToAgent, &sent) {
            return Err(EvidenceError::LiveInputNotProven);
        }
        if !rig.observed_complete_frames()
            || !ledger.direction_matches(Direction::AgentToClient, received)
        {
            return Err(EvidenceError::LivePeerResponseNotProven);
        }
        let (request, response) = ledger.selected_exchange(&case.method, &case.id)?;
        let request_index = sent
            .iter()
            .position(|frame| frame == &request)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        let response_index = received
            .iter()
            .position(|frame| frame == &response)
            .ok_or(EvidenceError::LiveSequenceNotProven)?;
        if case.before.lifecycle.sent_frames != request_index
            || case.after.lifecycle.sent_frames != request_index + 1
            || case.before.lifecycle.received_frames > response_index
            || case.after.lifecycle.received_frames <= response_index
            || case.after.lifecycle.received_frames > received.len()
        {
            return Err(EvidenceError::LiveSequenceNotProven);
        }
        if !ledger.prefix_is_settled(
            case.before.lifecycle.sent_frames,
            case.before.lifecycle.received_frames,
        ) || !ledger.prefix_is_settled(
            case.after.lifecycle.sent_frames,
            case.after.lifecycle.received_frames,
        ) {
            return Err(EvidenceError::UnsettledBoundary);
        }
        match (version, is_login) {
            (1, true) => {
                case.before
                    .require_v1_advertised_method(rig, ledger, &case.id)
                    .await?;
            }
            (2, _) => {
                case.before
                    .require_v2_advertised_method(rig, ledger, is_login.then_some(&case.id))
                    .await?;
            }
            _ => {}
        }
        let typed = match (version, is_login) {
            (1, true) => {
                serde_json::from_value::<v1::AuthenticateRequest>(request["params"].clone()).is_ok()
                    && request["params"]["methodId"] == acp::CONFIGURED_CREDENTIALS
                    && serde_json::from_value::<v1::AuthenticateResponse>(
                        response["result"].clone(),
                    )
                    .is_ok()
            }
            (1, false) => {
                serde_json::from_value::<v1::LogoutRequest>(request["params"].clone()).is_ok()
                    && serde_json::from_value::<v1::LogoutResponse>(response["result"].clone())
                        .is_ok()
            }
            (2, true) => {
                serde_json::from_value::<v2::LoginAuthRequest>(request["params"].clone()).is_ok()
                    && request["params"]["methodId"] == acp::CONFIGURED_CREDENTIALS
                    && serde_json::from_value::<v2::LoginAuthResponse>(response["result"].clone())
                        .is_ok()
            }
            (2, false) => {
                serde_json::from_value::<v2::LogoutAuthRequest>(request["params"].clone()).is_ok()
                    && serde_json::from_value::<v2::LogoutAuthResponse>(response["result"].clone())
                        .is_ok()
            }
            _ => false,
        };
        if !typed || response.get("error").is_some() || !response["result"].is_object() {
            return Err(EvidenceError::WrongOutcome);
        }
        let before = &case.before.state;
        let after = &case.after.state;
        let permit = &case.permit;
        let changed = if is_login {
            !before.target_grant
                && !before.any_grant
                && after.target_grant
                && after.any_grant
                && permit.outcome == PermitOutcome::Issued
        } else {
            before.target_grant
                && before.any_grant
                && !after.target_grant
                && !after.any_grant
                && permit.outcome == PermitOutcome::AuthRequired
        };
        if !changed
            || before.target != after.target
            || after.generation <= before.generation
            || !case.before.lifecycle.same_state(&case.after.lifecycle)
            || case.before.lifecycle.negotiated != case.after.lifecycle.negotiated
            || case.before.lifecycle.negotiated.generation == 0
            || permit.state_before_probe != *after
            || permit.sent_frames != case.after.lifecycle.sent_frames
            || permit.received_frames != case.after.lifecycle.received_frames
        {
            return Err(EvidenceError::WrongEffect {
                effect: "AuthTransition".into(),
                sessions_before: case.before.lifecycle.sessions,
                sessions_after: case.after.lifecycle.sessions,
                histories_before: case.before.lifecycle.histories.len(),
                histories_after: case.after.lifecycle.histories.len(),
            });
        }
        let written = confirm_written(&gateway, &case.id).await?;
        let matching = case
            .after
            .response_written
            .as_ref()
            .is_some_and(|(id, proof)| {
                id == &case.id
                    && proof.connection == written.connection
                    && proof.ticket == written.ticket
                    && proof.flush == written.flush
            });
        if !matching {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        let effect = if is_login {
            ObservedEffect::AuthGranted {
                generation_before: before.generation,
                generation_after: after.generation,
            }
        } else {
            ObservedEffect::AuthRevoked {
                generation_before: before.generation,
                generation_after: after.generation,
            }
        };
        Ok(Self {
            method: case.method,
            dimension: Dimension::Success,
            case_id: match (version, is_login) {
                (1, true) => "same-rig-v1-authenticate",
                (1, false) => "same-rig-v1-logout",
                (2, true) => "same-rig-v2-auth-login",
                (2, false) => "same-rig-v2-auth-logout",
                _ => unreachable!(),
            }
            .into(),
            id: case.id,
            outcome: ResponseExpectation::Success,
            proof: ResponseProof::Written(written),
            effect,
            sessions_before: case.before.lifecycle.sessions,
            sessions_after: case.after.lifecycle.sessions,
            histories_before: case.before.lifecycle.histories.len(),
            histories_after: case.after.lifecycle.histories.len(),
        })
    }
}

// The schema intentionally skips malformed advertised entries. Check the raw
// list too, so an invalid duplicate cannot disappear during deserialization.
fn check_v2_auth_advertisement(
    init_response: &Value,
    method_id: &v2::AuthMethodId,
) -> Result<(), EvidenceError> {
    let raw_methods = init_response["result"]["authMethods"]
        .as_array()
        .ok_or(EvidenceError::AuthMethodNotAdvertised)?;
    if raw_methods.len() > 128 {
        return Err(EvidenceError::UnsupportedEffectProof);
    }
    let initialized: v2::InitializeResponse =
        serde_json::from_value(init_response["result"].clone())
            .map_err(|_| EvidenceError::WrongOutcome)?;
    let mut raw_matches = raw_methods.iter().filter(|method| {
        method.get("methodId").and_then(Value::as_str) == Some(method_id.0.as_ref())
    });
    let mut typed_matches = initialized
        .auth_methods
        .iter()
        .filter(|method| method.method_id() == method_id);
    if !matches!(raw_matches.next(), Some(method)
        if method.get("type").and_then(Value::as_str) == Some("agent"))
        || raw_matches.next().is_some()
        || !matches!(typed_matches.next(), Some(v2::AuthMethod::Agent(_)))
        || typed_matches.next().is_some()
    {
        return Err(EvidenceError::AuthMethodNotAdvertised);
    }
    Ok(())
}

#[cfg(test)]
mod v2_auth_advertisement_tests {
    use super::*;

    fn advertisement() -> Value {
        json!({"result": {
            "protocolVersion": 2,
            "info": {"name": "fixture", "version": "0"},
            "authMethods": [{
                "type": "agent", "methodId": "configured_credentials", "name": "fixture"
            }]
        }})
    }

    #[test]
    fn v2_advertisement_requires_unique_raw_and_typed_agent_method() {
        let id = v2::AuthMethodId::new("configured_credentials");
        let valid = advertisement();
        assert!(check_v2_auth_advertisement(&valid, &id).is_ok());

        // A malformed matching item is skipped by the typed decoder; raw
        // uniqueness must still reject it.
        let mut duplicate = valid.clone();
        duplicate["result"]["authMethods"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"agent", "methodId":"configured_credentials"}));
        assert!(matches!(
            check_v2_auth_advertisement(&duplicate, &id),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        // The raw item is a unique Agent with the right methodId, but the
        // typed schema skips it because its required name is missing. This
        // isolates the typed guard from all raw-list guard conditions.
        let mut missing_name = valid.clone();
        missing_name["result"]["authMethods"][0]
            .as_object_mut()
            .unwrap()
            .remove("name");
        let raw = missing_name["result"]["authMethods"].as_array().unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0]["type"], "agent");
        assert_eq!(raw[0]["methodId"], "configured_credentials");
        let typed: v2::InitializeResponse =
            serde_json::from_value(missing_name["result"].clone()).unwrap();
        assert!(typed.auth_methods.is_empty());
        assert!(matches!(
            check_v2_auth_advertisement(&missing_name, &id),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        let mut terminal = valid.clone();
        terminal["result"]["authMethods"][0]["type"] = json!("terminal");
        assert!(matches!(
            check_v2_auth_advertisement(&terminal, &id),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        let mut v1_field = valid;
        v1_field["result"]["authMethods"][0]
            .as_object_mut()
            .unwrap()
            .remove("methodId");
        v1_field["result"]["authMethods"][0]["id"] = json!("configured_credentials");
        assert!(matches!(
            check_v2_auth_advertisement(&v1_field, &id),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        let absent = v2::AuthMethodId::new("not-advertised");
        assert!(matches!(
            check_v2_auth_advertisement(&advertisement(), &absent),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
    }
}

#[cfg(test)]
impl AuthCase {
    /// Rejection controls only: substituted private measurements never escape
    /// this assertion helper and are never returned as Observed evidence.
    pub async fn assert_invalid_params_controls(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        alternate: &AuthSnapshot,
        foreign: &AuthCase,
        successful_login: &AuthCase,
    ) {
        let mut wrong = self.clone();
        wrong.method.version = if self.method.version == 1 { 2 } else { 1 };
        assert!(matches!(
            Observed::auth_invalid_params(rig, ledger, wrong).await,
            Err(EvidenceError::WrongProtocolFlavor)
        ));
        let mut wrong = self.clone();
        wrong.method.method = if self.method.version == 1 {
            "logout"
        } else {
            "auth/logout"
        }
        .into();
        assert!(matches!(
            Observed::auth_invalid_params(rig, ledger, wrong).await,
            Err(EvidenceError::UnsupportedEffectProof)
        ));
        // The real login used string "41" and logout used number 41. Only
        // changing that login's ID type must fail before inspecting its result.
        let mut wrong = successful_login.clone();
        wrong.id = RpcId::Number(41);
        assert!(matches!(
            Observed::auth_invalid_params(rig, ledger, wrong).await,
            Err(EvidenceError::MissingOrRepeatedRequest)
        ));
        assert!(matches!(
            Observed::auth_invalid_params(rig, ledger, successful_login.clone()).await,
            Err(EvidenceError::WrongOutcome)
        ));

        for field in 0..3 {
            let mut wrong = self.clone();
            match field {
                0 => wrong.before = foreign.before.clone(),
                1 => wrong.after = foreign.after.clone(),
                _ => wrong.permit = foreign.permit.clone(),
            }
            assert!(matches!(
                Observed::auth_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrongConnection)
            ));
            // Isolate the auth-instance guard from the connection-id guard.
            let mut wrong = self.clone();
            match field {
                0 => wrong.before.auth = foreign.before.auth.clone(),
                1 => wrong.after.auth = foreign.after.auth.clone(),
                _ => wrong.permit.auth = foreign.permit.auth.clone(),
            }
            assert!(matches!(
                Observed::auth_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrongConnection)
            ));
        }
        let (ticket, flush) = self
            .after
            .synthetic_mismatched_written_components(alternate);
        let mut wrong_id = self.after.clone();
        wrong_id.response_written.as_mut().unwrap().0 = RpcId::Number(41);
        let mut absent = self.after.clone();
        absent.response_written = None;
        for after in [ticket, flush, wrong_id, absent] {
            let mut wrong = self.clone();
            wrong.after = after;
            assert!(matches!(
                Observed::auth_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrittenNotConfirmed)
            ));
        }
        for field in 0..10 {
            let mut wrong = self.clone();
            match field {
                0 => {
                    wrong.after.state.target.push_str("-other");
                    wrong.permit.state_before_probe = wrong.after.state.clone();
                }
                1 => {
                    wrong.after.state.generation += 1;
                    wrong.permit.state_before_probe = wrong.after.state.clone();
                }
                // Keep equality and the permit binding; these isolate the two
                // independent no-grant assertions from the equality assertion.
                2 => {
                    wrong.before.state.target_grant = true;
                    wrong.after.state.target_grant = true;
                    wrong.permit.state_before_probe.target_grant = true;
                }
                3 => {
                    wrong.before.state.any_grant = true;
                    wrong.after.state.any_grant = true;
                    wrong.permit.state_before_probe.any_grant = true;
                }
                4 => wrong.permit.outcome = PermitOutcome::Issued,
                5 => wrong.permit.state_before_probe.generation += 1,
                6 => wrong.permit.received_frames += 1,
                7 => wrong.permit.sent_frames += 1,
                8 => wrong.after.lifecycle.negotiated.generation += 1,
                _ => {
                    wrong.before.lifecycle.negotiated.generation = 0;
                    wrong.after.lifecycle.negotiated.generation = 0;
                }
            }
            assert!(
                matches!(Observed::auth_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthUnchanged")
            );
        }
        let sent = rig.captured_sent_frames().unwrap();
        let init_id = rpc_id(&sent[0]["id"]).unwrap();
        let (_, initialized) = ledger
            .selected_exchange(
                &MethodKey::new(self.method.version, "agent", "initialize", "request"),
                &init_id,
            )
            .unwrap();
        let (request, _) = ledger.selected_exchange(&self.method, &self.id).unwrap();
        let mut missing = initialized.clone();
        missing["result"]
            .as_object_mut()
            .unwrap()
            .remove("authMethods");
        assert!(matches!(
            check_unadvertised_auth_method(self.method.version, &missing, &request),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        let mut empty = initialized.clone();
        empty["result"]["authMethods"] = json!([]);
        assert!(matches!(
            check_unadvertised_auth_method(self.method.version, &empty, &request),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        let mut advertised = request.clone();
        advertised["params"]["methodId"] = json!(acp::CONFIGURED_CREDENTIALS);
        assert!(matches!(
            check_unadvertised_auth_method(self.method.version, &initialized, &advertised),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        let mut malformed = initialized.clone();
        let id_field = if self.method.version == 1 {
            "id"
        } else {
            "methodId"
        };
        malformed["result"]["authMethods"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"agent", (id_field): request["params"]["methodId"]}));
        assert!(matches!(
            check_unadvertised_auth_method(self.method.version, &malformed, &request),
            Err(EvidenceError::AuthMethodNotAdvertised)
        ));
        // A fabricated wrong-code or success response cannot stand in for the
        // actual received -32602 frame. These are capture rejection controls.
        for response in [
            json!({"error":{"code":-32603,"message":"control"}}),
            json!({"result":{}}),
        ] {
            let mut altered = RpcLedger::default();
            for frame in &sent {
                altered.observe(Direction::ClientToAgent, frame.clone());
            }
            for frame in &rig.trace().frames {
                let substituted = if frame.get("id") == Some(&self.id.value()) {
                    let mut value = response.clone();
                    value["jsonrpc"] = json!("2.0");
                    value["id"] = self.id.value();
                    value
                } else {
                    frame.clone()
                };
                altered.observe(Direction::AgentToClient, substituted);
            }
            assert!(matches!(
                Observed::auth_invalid_params(rig, &altered, self.clone()).await,
                Err(EvidenceError::LivePeerResponseNotProven)
            ));
        }
    }
}

#[cfg(test)]
pub struct LogoutInvalidControls<'a> {
    pub alternate: &'a AuthSnapshot,
    pub foreign: &'a AuthCase,
    pub successful_login: &'a AuthCase,
    pub successful_logout: &'a AuthCase,
    pub ungranted_logout: &'a AuthCase,
    pub unadvertised_login: &'a AuthCase,
    pub active_login: &'a AuthCase,
    pub typed_string_logout: &'a AuthCase,
    pub typed_number_logout: &'a AuthCase,
}

#[cfg(test)]
impl AuthCase {
    /// Test-only substitutions are refusal controls, never returned observations.
    pub async fn assert_logout_invalid_params_controls(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        controls: LogoutInvalidControls<'_>,
    ) {
        // Establish each real control's state independently before asking the
        // observer to refuse it; an unrelated state mismatch cannot satisfy it.
        for case in [
            controls.active_login,
            controls.typed_string_logout,
            controls.typed_number_logout,
        ] {
            assert!(case.before.state == case.after.state);
            assert!(case.after.state.target_grant && case.after.state.any_grant);
            assert!(case.permit.state_before_probe == case.after.state);
            assert!(case.permit.outcome == PermitOutcome::Issued);
        }
        assert!(controls.ungranted_logout.before.state == controls.ungranted_logout.after.state);
        assert!(!controls.ungranted_logout.after.state.target_grant);
        assert!(!controls.ungranted_logout.after.state.any_grant);
        assert!(controls.ungranted_logout.permit.outcome == PermitOutcome::AuthRequired);
        assert_eq!(controls.typed_string_logout.id, RpcId::String("52".into()));
        assert_eq!(controls.typed_number_logout.id, RpcId::Number(52));
        let mut wrong = self.clone();
        wrong.method.version = if self.method.version == 1 { 2 } else { 1 };
        assert!(matches!(
            Observed::logout_invalid_params(rig, ledger, wrong).await,
            Err(EvidenceError::WrongProtocolFlavor)
        ));
        for method in [
            if self.method.version == 1 {
                "authenticate"
            } else {
                "auth/login"
            },
            "providers/list",
            if self.method.version == 1 {
                "auth/logout"
            } else {
                "logout"
            },
        ] {
            let mut wrong = self.clone();
            wrong.method.method = method.into();
            assert!(matches!(
                Observed::logout_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::UnsupportedEffectProof)
            ));
        }
        let mut wrong = self.clone();
        wrong.id = RpcId::Number(9_999);
        assert!(matches!(
            Observed::logout_invalid_params(rig, ledger, wrong).await,
            Err(EvidenceError::MissingOrRepeatedRequest)
        ));
        // Both actual same-method -32602 exchanges had active grants and Issued
        // probes. Only replacing the ID's type selects the other's real exchange.
        for (original, other) in [
            (controls.typed_string_logout, controls.typed_number_logout),
            (controls.typed_number_logout, controls.typed_string_logout),
        ] {
            let mut wrong = original.clone();
            wrong.id = other.id.clone();
            assert!(matches!(
                Observed::logout_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::LiveSequenceNotProven)
            ));
        }
        assert!(matches!(
            Observed::logout_invalid_params(rig, ledger, controls.foreign.clone()).await,
            Err(EvidenceError::WrongConnection)
        ));
        for field in 0..3 {
            let mut wrong = self.clone();
            match field {
                0 => wrong.before = controls.foreign.before.clone(),
                1 => wrong.after = controls.foreign.after.clone(),
                _ => wrong.permit = controls.foreign.permit.clone(),
            }
            assert!(matches!(
                Observed::logout_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrongConnection)
            ));
            // Keep the connection IDs and boundaries; isolate the foreign Arc.
            let mut wrong = self.clone();
            match field {
                0 => wrong.before.auth = controls.foreign.before.auth.clone(),
                1 => wrong.after.auth = controls.foreign.after.auth.clone(),
                _ => wrong.permit.auth = controls.foreign.permit.auth.clone(),
            }
            assert!(matches!(
                Observed::logout_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrongConnection)
            ));
        }
        let (ticket, flush) = self
            .after
            .synthetic_mismatched_written_components(controls.alternate);
        let mut response_id = self.after.clone();
        response_id.response_written.as_mut().unwrap().0 = RpcId::Number(9_999);
        let mut missing = self.after.clone();
        missing.response_written = None;
        for after in [ticket, flush, response_id, missing] {
            let mut wrong = self.clone();
            wrong.after = after;
            assert!(matches!(
                Observed::logout_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrittenNotConfirmed)
            ));
        }
        for field in 0..10 {
            let mut wrong = self.clone();
            match field {
                0 => {
                    wrong.after.state.target.push_str("-other");
                    wrong.permit.state_before_probe = wrong.after.state.clone();
                }
                1 => {
                    wrong.after.state.generation += 1;
                    wrong.permit.state_before_probe = wrong.after.state.clone();
                }
                2 => {
                    wrong.before.state.target_grant = false;
                    wrong.after.state.target_grant = false;
                    wrong.permit.state_before_probe.target_grant = false;
                }
                3 => {
                    wrong.before.state.any_grant = false;
                    wrong.after.state.any_grant = false;
                    wrong.permit.state_before_probe.any_grant = false;
                }
                4 => wrong.permit.outcome = PermitOutcome::AuthRequired,
                5 => wrong.permit.state_before_probe.generation += 1,
                6 => wrong.permit.sent_frames += 1,
                7 => wrong.permit.received_frames += 1,
                8 => wrong.after.lifecycle.negotiated.generation += 1,
                _ => {
                    wrong.before.lifecycle.negotiated.generation = 0;
                    wrong.after.lifecycle.negotiated.generation = 0;
                }
            }
            assert!(
                matches!(Observed::logout_invalid_params(rig, ledger, wrong).await,
                Err(EvidenceError::WrongEffect { ref effect, .. })
                    if effect == "AuthGrantPreserved")
            );
        }
        assert!(matches!(
            Observed::logout_invalid_params(rig, ledger, controls.successful_logout.clone()).await,
            Err(EvidenceError::WrongOutcome)
        ));
        for rejected in [
            controls.successful_login,
            controls.unadvertised_login,
            controls.active_login,
        ] {
            assert!(matches!(
                Observed::logout_invalid_params(rig, ledger, rejected.clone()).await,
                Err(EvidenceError::UnsupportedEffectProof)
            ));
        }
        assert!(matches!(Observed::logout_invalid_params(
            rig, ledger, controls.ungranted_logout.clone()).await,
            Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthGrantPreserved"));
        assert!(matches!(Observed::auth_invalid_params(
            rig, ledger, controls.active_login.clone()).await,
            Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthUnchanged"));
        assert!(matches!(
            Observed::auth_invalid_params(rig, ledger, self.clone()).await,
            Err(EvidenceError::UnsupportedEffectProof)
        ));
        let sent = rig.captured_sent_frames().unwrap();
        for response in [
            json!({"error":{"code":-32603,"message":"control"}}),
            json!({"result":{}}),
        ] {
            let mut altered = RpcLedger::default();
            for frame in &sent {
                altered.observe(Direction::ClientToAgent, frame.clone());
            }
            for frame in &rig.trace().frames {
                let substituted = if frame.get("id") == Some(&self.id.value()) {
                    let mut value = response.clone();
                    value["jsonrpc"] = json!("2.0");
                    value["id"] = self.id.value();
                    value
                } else {
                    frame.clone()
                };
                altered.observe(Direction::AgentToClient, substituted);
            }
            assert!(matches!(
                Observed::logout_invalid_params(rig, &altered, self.clone()).await,
                Err(EvidenceError::LivePeerResponseNotProven)
            ));
        }
    }
}

// Task7AE: narrow provider measurements. Private snapshots contain the complete
// catalog; no endpoint/header value is rendered into the resulting evidence.
#[derive(Clone)]
pub struct ProviderSnapshot {
    auth: AuthSnapshot,
    catalog: acp::ProviderOverlaySnapshot,
}

fn provider_catalog_equal(
    a: &acp::ProviderOverlaySnapshot,
    b: &acp::ProviderOverlaySnapshot,
) -> bool {
    a.disabled == b.disabled
        && a.models == b.models
        && a.overrides.len() == b.overrides.len()
        && a.overrides.iter().all(|(id, x)| {
            b.overrides.get(id).is_some_and(|y| {
                x.api_type == y.api_type
                    && x.base_url == y.base_url
                    && x.headers.pairs() == y.headers.pairs()
            })
        })
}

impl ProviderSnapshot {
    pub async fn capture(
        rig: &crate::common::runtime::AcpTestRig,
        response: &RpcId,
    ) -> Result<Self, EvidenceError> {
        let gateway = rig.gateway();
        let catalog = gateway.catalog().snapshot();
        let auth = AuthSnapshot::capture(rig, Some(response)).await?;
        if !provider_catalog_equal(&catalog, &gateway.catalog().snapshot())
            || read_auth_state(&auth.auth)? != auth.state
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        Ok(Self { auth, catalog })
    }
    pub fn probe_permit(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        scope: &protocol::ProviderScope,
    ) -> Result<AuthPermitProof, EvidenceError> {
        if !provider_catalog_equal(&self.catalog, &rig.gateway().catalog().snapshot()) {
            return Err(EvidenceError::UnsettledBoundary);
        }
        let proof = self.auth.probe_permit(rig, scope)?;
        if !provider_catalog_equal(&self.catalog, &rig.gateway().catalog().snapshot())
            || read_auth_state(&self.auth.auth)? != self.auth.state
        {
            return Err(EvidenceError::UnsettledBoundary);
        }
        Ok(proof)
    }
}

#[derive(Clone)]
pub struct ProviderCase {
    pub method: MethodKey,
    pub dimension: Dimension,
    pub id: RpcId,
    pub before: ProviderSnapshot,
    pub after: ProviderSnapshot,
    pub permit: AuthPermitProof,
    pub followup: Option<Box<ProviderCase>>,
}

fn provider_public_list_matches(
    version: u32,
    response: &Value,
    target: &str,
    enabled: bool,
) -> bool {
    let typed =
        match version {
            1 => serde_json::from_value::<v1::ListProvidersResponse>(response["result"].clone())
                .is_ok(),
            2 => serde_json::from_value::<v2::ListProvidersResponse>(response["result"].clone())
                .is_ok(),
            _ => false,
        };
    let mut row = json!({"providerId":target,"supported":["openai"],"required":false});
    if enabled {
        row["current"] = json!({"apiType":"openai","baseUrl":acp::REDACTED_BASE_URL});
    } else if response["result"]["providers"][0].get("current").is_some() {
        row["current"] = Value::Null;
    }
    typed && response.get("error").is_none() && response["result"] == json!({"providers":[row]})
}

impl Observed {
    /// Only the five audited network-free provider contracts are accepted here.
    /// The generic lifecycle public observer still rejects provider methods.
    pub async fn provider_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: ProviderCase,
    ) -> Result<Self, EvidenceError> {
        let is_disable =
            case.method.method == "providers/disable" && case.dimension == Dimension::Success;
        let mut observed = Self::provider_single_written(rig, ledger, &case).await?;
        if is_disable {
            let next = case
                .followup
                .as_ref()
                .ok_or(EvidenceError::UnsupportedEffectProof)?;
            if next.method
                != MethodKey::new(case.method.version, "agent", "providers/list", "request")
                || next.dimension != Dimension::Success
                || next.followup.is_some()
                || case.after.auth.lifecycle != next.before.auth.lifecycle
                || case.after.auth.state != next.before.auth.state
                || !provider_catalog_equal(&case.after.catalog, &next.before.catalog)
            {
                return Err(EvidenceError::LiveSequenceNotProven);
            }
            let followup = Self::provider_single_written(rig, ledger, next).await?;
            let ResponseProof::Written(followup_written) = followup.proof else {
                return Err(EvidenceError::WrittenNotConfirmed);
            };
            let ResponseProof::Written(written) = &observed.proof else {
                return Err(EvidenceError::WrittenNotConfirmed);
            };
            if written.ticket == followup_written.ticket || written.flush == followup_written.flush
            {
                return Err(EvidenceError::WrittenNotConfirmed);
            }
            observed.effect = ObservedEffect::ProviderDisabled {
                generation_before: case.before.auth.state.generation,
                generation_after: case.after.auth.state.generation,
                followup_written,
            };
        } else if case.followup.is_some() {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        Ok(observed)
    }

    async fn provider_single_written(
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        case: &ProviderCase,
    ) -> Result<Self, EvidenceError> {
        let version = rig.protocol_flavor().version();
        if case.method.version != version {
            return Err(EvidenceError::WrongProtocolFlavor);
        }
        if case.method.side != "agent" || case.method.message != "request" {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        let supported = matches!(
            (case.method.method.as_str(), case.dimension),
            (
                "providers/list",
                Dimension::Success | Dimension::InvalidParams
            ) | ("providers/set", Dimension::InvalidParams)
                | (
                    "providers/disable",
                    Dimension::Success | Dimension::InvalidParams
                )
        );
        if !supported {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        let gateway = rig.gateway();
        let auth = gateway
            .auth()
            .ok_or(EvidenceError::UnsupportedEffectProof)?;
        for snapshot in [&case.before, &case.after] {
            if snapshot.auth.lifecycle.connection != gateway.connection_id()
                || !std::sync::Arc::ptr_eq(&snapshot.auth.auth, &auth)
            {
                return Err(EvidenceError::WrongConnection);
            }
        }
        if case.permit.connection != gateway.connection_id()
            || !std::sync::Arc::ptr_eq(&case.permit.auth, &auth)
        {
            return Err(EvidenceError::WrongConnection);
        }
        let is_disable =
            case.method.method == "providers/disable" && case.dimension == Dimension::Success;
        let expectation = if case.dimension == Dimension::Success {
            ResponseExpectation::Success
        } else {
            ResponseExpectation::Error(-32602)
        };
        let mut observed = Self::request_written_for_effect(
            rig,
            ledger,
            RequestCase {
                case_id: format!(
                    "same-rig-v{version}-{}-{:?}",
                    case.method.method, case.dimension
                ),
                method: case.method.clone(),
                dimension: case.dimension,
                id: case.id.clone(),
                expectation,
                before: case.before.auth.lifecycle.clone(),
                after: case.after.auth.lifecycle.clone(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await?;
        let (request, response) = ledger.selected_exchange(&case.method, &case.id)?;
        let params = &request["params"];
        let target = &case.before.auth.state.target;
        let typed_ok = if version == 1 {
            v1::ClientRequest::parse_message(&case.method.method, params).is_ok()
        } else {
            v2::ClientRequest::parse_message(&case.method.method, params).is_ok()
        };
        let typed_invalid = if version == 1 {
            matches!(v1::ClientRequest::parse_message(&case.method.method, params), Err(error) if error.code == agent_client_protocol::ErrorCode::InvalidParams)
        } else {
            matches!(v2::ClientRequest::parse_message(&case.method.method, params), Err(error) if error.code == agent_client_protocol::ErrorCode::InvalidParams)
        };
        // Requests are checked by the appropriate version, including the exact
        // malformed list shape and the supported schema Azure enum rejected by ACP.
        let request_matches = match (case.method.method.as_str(), case.dimension) {
            ("providers/list", Dimension::InvalidParams) => {
                params == &json!([{}, {}]) && typed_invalid
            }
            ("providers/list", Dimension::Success) => params == &json!({}) && typed_ok,
            ("providers/set", Dimension::InvalidParams) => {
                typed_ok
                    && params["providerId"] == "overlay"
                    && params["apiType"] == "azure"
                    && params["baseUrl"].is_string()
                    && params.as_object().is_some_and(|fields| fields.len() == 3)
            }
            ("providers/disable", Dimension::InvalidParams) => {
                params == &json!({"providerId":""}) && typed_ok
            }
            ("providers/disable", Dimension::Success) => {
                params == &json!({"providerId":target}) && typed_ok
            }
            _ => false,
        };
        if !request_matches {
            return Err(EvidenceError::WrongOutcome);
        }
        if is_disable {
            let typed_response = if version == 1 {
                serde_json::from_value::<v1::DisableProviderResponse>(response["result"].clone())
                    .is_ok()
            } else {
                serde_json::from_value::<v2::DisableProviderResponse>(response["result"].clone())
                    .is_ok()
            };
            if !typed_response || response["result"] != json!({}) {
                return Err(EvidenceError::WrongOutcome);
            }
        }
        let before = &case.before.auth.state;
        let after = &case.after.auth.state;
        let target_set = BTreeSet::from([target.clone()]);
        let catalog_clean = [&case.before.catalog, &case.after.catalog]
            .iter()
            .all(|catalog| {
                catalog.overrides.is_empty()
                    && catalog.models.is_empty()
                    && catalog.disabled.is_subset(&target_set)
            });
        let disabled_after = case.after.catalog.disabled.contains(target);
        let state_matches = if is_disable {
            before.target == after.target
                && after.generation > before.generation
                && case.before.catalog.disabled.is_empty()
                && case.after.catalog.disabled == target_set
        } else {
            before == after
                && provider_catalog_equal(&case.before.catalog, &case.after.catalog)
                && (case.dimension == Dimension::Success || case.before.catalog.disabled.is_empty())
        };
        let expected_permit = if disabled_after {
            PermitOutcome::AuthRequired
        } else {
            PermitOutcome::Issued
        };
        if !catalog_clean
            || !state_matches
            || !before.target_grant
            || !before.any_grant
            || !after.target_grant
            || !after.any_grant
            || case.before.auth.lifecycle.negotiated.generation == 0
            || case.before.auth.lifecycle.negotiated != case.after.auth.lifecycle.negotiated
            || case.before.auth.lifecycle.sessions != 0
            || case.after.auth.lifecycle.sessions != 0
            || !case.before.auth.lifecycle.history_scope_empty
            || !case.after.auth.lifecycle.history_scope_empty
            || case.permit.outcome != expected_permit
            || case.permit.state_before_probe != *after
            || case.permit.sent_frames != case.after.auth.lifecycle.sent_frames
            || case.permit.received_frames != case.after.auth.lifecycle.received_frames
        {
            return Err(EvidenceError::UnsupportedEffectProof);
        }
        if case.method.method == "providers/list"
            && case.dimension == Dimension::Success
            && !provider_public_list_matches(version, &response, target, !disabled_after)
        {
            return Err(EvidenceError::WrongOutcome);
        }
        let ResponseProof::Written(written) = &observed.proof else {
            return Err(EvidenceError::WrittenNotConfirmed);
        };
        if !case
            .after
            .auth
            .response_written
            .as_ref()
            .is_some_and(|(id, proof)| {
                id == &case.id
                    && proof.connection == written.connection
                    && proof.ticket == written.ticket
                    && proof.flush == written.flush
            })
        {
            return Err(EvidenceError::WrittenNotConfirmed);
        }
        observed.effect = ObservedEffect::ProviderUnchanged {
            generation: after.generation,
            permit_issued: !disabled_after,
        };
        Ok(observed)
    }
}

impl ProviderCase {
    /// One representative case checks the shared binding guard. Replacements
    /// derive from real alternate receipts/rigs; only rejection is asserted.
    pub async fn assert_binding_controls(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        other_id: &Self,
        foreign: &Self,
    ) {
        let mut wrong = self.clone();
        wrong.method.version = if self.method.version == 1 { 2 } else { 1 };
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.method.method = "providers/disable".into();
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.id = other_id.id.clone();
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.after = foreign.after.clone();
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let original = &self.after.auth.response_written.as_ref().unwrap().1;
        let alternate = &other_id.after.auth.response_written.as_ref().unwrap().1;
        assert_ne!(original.ticket, alternate.ticket);
        assert_ne!(original.flush, alternate.flush);
        let mut wrong = self.clone();
        wrong.after.auth.response_written.as_mut().unwrap().1.ticket = alternate.ticket;
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.after.auth.response_written.as_mut().unwrap().1.flush = alternate.flush;
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.before = self.after.clone();
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.after = other_id.after.clone();
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
    }

    /// Each accepted method contract checks its own state/permit guard once.
    pub async fn assert_effect_controls(
        &self,
        rig: &crate::common::runtime::AcpTestRig,
        ledger: &RpcLedger,
        no_grant: &AuthPermitProof,
        issued: &AuthPermitProof,
    ) {
        assert!(issued.outcome == PermitOutcome::Issued);
        assert!(issued.state_before_probe.target_grant);
        assert!(no_grant.outcome == PermitOutcome::AuthRequired);
        assert!(!no_grant.state_before_probe.any_grant);
        let mut wrong = self.clone();
        // Synthetic negative contradiction, using a real no-grant measurement's
        // outcome while preserving this case's actual identity/boundary.
        wrong.permit.outcome =
            if self.dimension == Dimension::Success && self.method.method == "providers/disable" {
                PermitOutcome::Issued
            } else {
                no_grant.outcome
            };
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.after.auth.state.any_grant = false;
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong.after.catalog.overrides.insert(
            "unexpected".into(),
            acp::ProviderEndpointOverride {
                api_type: "chat_completions".into(),
                base_url: "https://synthetic.invalid/v1".into(),
                headers: acp::SecretHeaders::from_pairs([("synthetic".into(), "synthetic".into())]),
            },
        );
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        let mut wrong = self.clone();
        wrong
            .after
            .catalog
            .models
            .insert("unexpected".into(), vec!["unexpected".into()]);
        assert!(Observed::provider_written(rig, ledger, wrong)
            .await
            .is_err());
        if self.method.method == "providers/list" && self.dimension == Dimension::Success {
            let (_, response) = ledger.selected_exchange(&self.method, &self.id).unwrap();
            let target = &self.before.auth.state.target;
            assert!(provider_public_list_matches(
                self.method.version,
                &response,
                target,
                true
            ));
            let mut wrong = response.clone();
            wrong["result"]["providers"][0]["current"]["baseUrl"] =
                json!("https://synthetic.invalid/private");
            assert!(!provider_public_list_matches(
                self.method.version,
                &wrong,
                target,
                true
            ));
            let mut wrong = response.clone();
            wrong["result"]["providers"][0]["supported"] = json!("openai");
            assert!(!provider_public_list_matches(
                self.method.version,
                &wrong,
                target,
                true
            ));
            let mut wrong = response;
            wrong["error"] = json!({"code":-32602});
            assert!(!provider_public_list_matches(
                self.method.version,
                &wrong,
                target,
                true
            ));
        }
        if let Some(next) = &self.followup {
            let mut wrong = self.clone();
            wrong.after.auth.response_written = next.after.auth.response_written.clone();
            assert!(Observed::provider_written(rig, ledger, wrong)
                .await
                .is_err());
            let mut wrong = self.clone();
            wrong.followup.as_mut().unwrap().before = self.before.clone();
            assert!(Observed::provider_written(rig, ledger, wrong)
                .await
                .is_err());
        }
    }
}
