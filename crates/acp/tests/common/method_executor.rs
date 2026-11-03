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
            for method in [
                "_nanobuild/queue",
                "_nanobuild/steer",
                "_nanobuild/tasks/kill",
            ] {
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

enum Capture {
    Parsed(Value),
    Raw(Vec<u8>),
}

#[derive(Default)]
pub struct RpcLedger {
    frames: Vec<(Direction, Capture)>,
}

impl RpcLedger {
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

/// Captured from the actual gateway and its isolated history directory. Private
/// fields prevent a caller from supplying "effects_passed" as evidence.
#[derive(Clone, Debug, PartialEq)]
pub struct LifecycleSnapshot {
    connection: acp::ConnectionId,
    sessions: usize,
    targets: BTreeMap<String, Option<String>>,
    histories: BTreeMap<std::path::PathBuf, Vec<Value>>,
}

impl LifecycleSnapshot {
    pub fn capture(
        gateway: &acp::Gateway,
        root: &std::path::Path,
        targets: &[String],
    ) -> std::io::Result<Self> {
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
                    sessions: lifecycle.session_count(),
                    targets,
                    histories,
                });
            }
            Err(error) => return Err(error),
        };
        for directory in directories {
            let directory = directory?;
            if !directory.file_type()?.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(directory.path())? {
                let entry = entry?;
                if !entry.file_type()?.is_file()
                    || entry.path().extension().and_then(|ext| ext.to_str()) != Some("jsonl")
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
            sessions: lifecycle.session_count(),
            targets,
            histories,
        })
    }

    fn native(&self, id: &str) -> Option<&str> {
        self.targets.get(id).and_then(Option::as_deref)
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
    Created { session_id: String },
    Closed { session_id: String },
    Resumed { session_id: String },
    Deleted { session_id: String },
}

impl LifecycleEffect {
    fn verify(&self, before: &LifecycleSnapshot, after: &LifecycleSnapshot) -> bool {
        match self {
            Self::Unchanged => {
                before.sessions == after.sessions
                    && before.targets == after.targets
                    && before.histories == after.histories
            }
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
        }
    }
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
}

#[derive(Clone, Debug)]
struct WrittenProof {
    connection: acp::ConnectionId,
    ticket: acp::WriteTicket,
    flush: u64,
}

/// Only constructed after matching a real gateway response ticket and awaiting
/// physical Written. There is intentionally no "mark passed" or bool constructor.
#[derive(Clone, Debug)]
pub struct Observed {
    method: MethodKey,
    dimension: Dimension,
    case_id: String,
    id: RpcId,
    outcome: ResponseExpectation,
    written: WrittenProof,
    effect: LifecycleEffect,
    sessions_before: usize,
    sessions_after: usize,
    histories_before: usize,
    histories_after: usize,
}

impl Observed {
    pub async fn request_written(
        gateway: &acp::Gateway,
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
        let (request, response) = ledger.selected_exchange(&case.method, &case.id)?;
        if case.dimension == Dimension::UnknownResource
            && request
                .get("params")
                .and_then(|params| params.get("sessionId"))
                .and_then(Value::as_str)
                .is_none()
        {
            return Err(EvidenceError::InvalidDimension);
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
        let written = confirm_written(gateway, &case.id).await?;
        Ok(Self {
            method: case.method,
            dimension: case.dimension,
            case_id: case.case_id,
            id: case.id,
            outcome: case.expectation,
            written,
            effect: case.effect,
            sessions_before: case.before.sessions,
            sessions_after: case.after.sessions,
            histories_before: case.before.histories.len(),
            histories_after: case.after.histories.len(),
        })
    }

    pub fn response_id(&self) -> &RpcId {
        &self.id
    }

    fn report(&self) -> Value {
        json!({
            "case":self.case_id, "id":self.id.value(),
            "outcome":format!("{:?}",self.outcome),
            "connection":format!("{:?}",self.written.connection),
            "ticket":format!("{:?}",self.written.ticket), "physical_flush":self.written.flush,
            "effect":format!("{:?}",self.effect),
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

async fn confirm_written(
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
pub struct NotApplicable {
    method: MethodKey,
    dimension: Dimension,
    contract: &'static str,
    probe: Observed,
}

impl NotApplicable {
    /// Request zero-response is inapplicable because this exact request has an
    /// observed response and its physical Written receipt. No free-form N/A API.
    pub fn request_zero_response(probe: &Observed) -> Result<Self, EvidenceError> {
        if probe.method.message != "request" {
            return Err(EvidenceError::InvalidDimension);
        }
        Ok(Self {
            method: probe.method.clone(), dimension: Dimension::ZeroResponse,
            contract: "schema 1.11.0 rpc.rs::Request/RequestId versus Notification: present id requires a response",
            probe: probe.clone(),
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
        self.evidence
            .entry((method, dimension))
            .or_default()
            .push(DimensionEvidence::Observed(observed));
        Ok(())
    }

    pub fn record_not_applicable(&mut self, reason: NotApplicable) -> Result<(), CoverageError> {
        if !self.registered.contains(&reason.method) {
            return Err(CoverageError::EvidenceForUnregisteredMethod(reason.method));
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
                        json!({"status":"N/A","contract":reason.contract,"probe":reason.probe.report()})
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
