//! Compaction lifecycle, usage, and session info projected from neutral facts.
//!
//! Wire updates are a versioned view. Neutral compaction rows stay in the
//! existing projection journal and do not store SDK envelopes or credentials.

use std::collections::HashMap;

use serde_json::{json, Value};

const SUMMARY_CHUNK_BYTES: usize = 4096;

/// No product setting is boolean. Negotiated boolean capability must not invent one.
pub const BOOLEAN_PRODUCT_SETTING: Option<&'static str> = None;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionPhase {
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

impl CompactionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::InProgress)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryPatch {
    Unchanged,
    Clear,
    Replace(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorPatch {
    Unchanged,
    Clear,
    Set(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionEffect {
    Chunk {
        id: String,
        text: String,
    },
    Update {
        id: String,
        status: CompactionPhase,
        summary: SummaryPatch,
        error: ErrorPatch,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum CompactionReject {
    /// A summary or second terminal arrived after the operation finished.
    Late,
    /// `finish` named an id that was never started.
    Unknown,
    /// `start` reused an id that already belongs to an operation.
    DuplicateStart,
}

#[derive(Clone, Debug)]
struct OpState {
    terminal: bool,
}

/// Stable compaction id across snapshot, chunk, and terminal updates.
#[derive(Debug, Default)]
pub struct CompactionProjection {
    ops: HashMap<String, OpState>,
}

/// HashBrown's backing allocation has a power-of-two bucket array plus one
/// control byte per bucket and a trailing SIMD group. Capacity excludes spare
/// buckets, so charging capacity * element size alone misses real storage.
pub(crate) fn hash_storage<K, V>(capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let buckets = capacity.checked_next_power_of_two().unwrap_or(usize::MAX);
    buckets
        .saturating_mul(std::mem::size_of::<(K, V)>())
        .saturating_add(buckets)
        .saturating_add(16)
        .saturating_add(std::mem::align_of::<(K, V)>().saturating_sub(1))
}

impl CompactionProjection {
    pub(crate) fn is_terminal(&self, id: &str) -> bool {
        self.ops.get(id).is_some_and(|operation| operation.terminal)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        hash_storage::<String, OpState>(self.ops.capacity()).saturating_add(
            self.ops
                .keys()
                .fold(0usize, |n, key| n.saturating_add(key.capacity())),
        )
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(
        &mut self,
        id: impl Into<String>,
    ) -> Result<Vec<CompactionEffect>, CompactionReject> {
        let id = id.into();
        if self.ops.contains_key(&id) {
            return Err(CompactionReject::DuplicateStart);
        }
        self.ops.insert(id.clone(), OpState { terminal: false });
        Ok(vec![in_progress(id)])
    }

    pub fn append_summary(
        &mut self,
        id: &str,
        text: &str,
    ) -> Result<Vec<CompactionEffect>, CompactionReject> {
        let created = self.ensure_open(id)?;
        let mut effects = Vec::new();
        if created {
            effects.push(in_progress(id.to_string()));
        }
        effects.push(CompactionEffect::Chunk {
            id: id.to_string(),
            text: text.to_string(),
        });
        Ok(effects)
    }

    pub fn replace_summary(
        &mut self,
        id: &str,
        text: &str,
    ) -> Result<Vec<CompactionEffect>, CompactionReject> {
        self.ensure_open(id)?;
        Ok(vec![CompactionEffect::Update {
            id: id.to_string(),
            status: CompactionPhase::InProgress,
            summary: SummaryPatch::Replace(text.to_string()),
            error: ErrorPatch::Unchanged,
        }])
    }

    pub fn clear_summary(&mut self, id: &str) -> Result<Vec<CompactionEffect>, CompactionReject> {
        self.ensure_open(id)?;
        Ok(vec![CompactionEffect::Update {
            id: id.to_string(),
            status: CompactionPhase::InProgress,
            summary: SummaryPatch::Clear,
            error: ErrorPatch::Unchanged,
        }])
    }

    /// Chunk the retained body, then replace the snapshot with that same body.
    pub fn publish_retained(
        &mut self,
        id: &str,
        text: &str,
    ) -> Result<Vec<CompactionEffect>, CompactionReject> {
        let mut effects = Vec::new();
        for chunk in split_summary(text, SUMMARY_CHUNK_BYTES) {
            effects.extend(self.append_summary(id, &chunk)?);
        }
        effects.extend(self.replace_summary(id, text)?);
        Ok(effects)
    }

    pub fn finish(
        &mut self,
        id: &str,
        status: CompactionPhase,
        error: Option<String>,
    ) -> Result<Vec<CompactionEffect>, CompactionReject> {
        if !status.is_terminal() {
            return Err(CompactionReject::Late);
        }
        let Some(op) = self.ops.get_mut(id) else {
            return Err(CompactionReject::Unknown);
        };
        if op.terminal {
            return Err(CompactionReject::Late);
        }
        op.terminal = true;
        Ok(vec![CompactionEffect::Update {
            id: id.to_string(),
            status,
            summary: SummaryPatch::Unchanged,
            error: match error {
                Some(message) => ErrorPatch::Set(message),
                None => ErrorPatch::Unchanged,
            },
        }])
    }

    fn ensure_open(&mut self, id: &str) -> Result<bool, CompactionReject> {
        if let Some(op) = self.ops.get(id) {
            if op.terminal {
                return Err(CompactionReject::Late);
            }
            return Ok(false);
        }
        self.ops.insert(id.to_string(), OpState { terminal: false });
        Ok(true)
    }
}

fn in_progress(id: String) -> CompactionEffect {
    CompactionEffect::Update {
        id,
        status: CompactionPhase::InProgress,
        summary: SummaryPatch::Unchanged,
        error: ErrorPatch::Unchanged,
    }
}

pub fn split_summary(text: &str, max_bytes: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_bytes = max_bytes.max(1);
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.len() <= max_bytes {
            out.push(rest.to_string());
            break;
        }
        let mut end = max_bytes.min(rest.len());
        while end > 0 && !rest.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            end = rest
                .chars()
                .next()
                .map(|ch| ch.len_utf8())
                .unwrap_or(rest.len());
        }
        out.push(rest[..end].to_string());
        rest = &rest[end..];
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedCost {
    pub amount: f64,
    pub currency: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CostReject {
    Amount,
    Currency,
}

impl VerifiedCost {
    /// Finite amount and a three-letter currency. Unknown provider cost is `None`, not zero.
    pub fn try_new(amount: f64, currency: impl Into<String>) -> Result<Self, CostReject> {
        if !amount.is_finite() {
            return Err(CostReject::Amount);
        }
        let currency = currency.into();
        if currency.len() != 3 || !currency.chars().all(|ch| ch.is_ascii_alphabetic()) {
            return Err(CostReject::Currency);
        }
        Ok(Self {
            amount,
            currency: currency.to_ascii_uppercase(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageRecord {
    pub used: u64,
    pub size: u64,
    pub cost: Option<VerifiedCost>,
}

impl UsageRecord {
    pub fn to_json(&self) -> Value {
        let mut value = json!({"used": self.used, "size": self.size});
        if let Some(cost) = &self.cost {
            value["cost"] = json!({"amount": cost.amount, "currency": cost.currency});
        }
        value
    }
}

/// Pairs root context occupancy with the committed model window.
/// A changed window does not publish until a fresh used value arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsagePair {
    used: Option<u64>,
    window: Option<u64>,
    stale: bool,
}

impl UsagePair {
    pub(crate) fn observe_route_window(&mut self, window: u64) {
        self.window = Some(window);
        self.used = None;
        self.stale = true;
    }

    pub(crate) fn observe_route_used(&mut self, used: u64, window: u64) -> (u64, u64) {
        self.window = Some(window);
        self.used = Some(used);
        self.stale = false;
        (used, window)
    }

    pub fn observe_used(&mut self, used: u64) -> Option<(u64, u64)> {
        self.used = Some(used);
        self.stale = false;
        self.ready()
    }

    pub fn observe_window(&mut self, window: u64) -> Option<(u64, u64)> {
        let changed = self.window.is_some() && self.window != Some(window);
        self.window = Some(window);
        if changed {
            self.stale = true;
            return None;
        }
        self.ready()
    }

    fn ready(&self) -> Option<(u64, u64)> {
        if self.stale {
            return None;
        }
        Some((self.used?, self.window?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InfoPatch<T> {
    Omit,
    Clear,
    Set(T),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfoRecord {
    pub title: InfoPatch<String>,
    pub updated_at: InfoPatch<String>,
}

impl SessionInfoRecord {
    pub fn to_json(&self) -> Value {
        let mut value = serde_json::Map::new();
        write_patch(&mut value, "title", &self.title);
        write_patch(&mut value, "updatedAt", &self.updated_at);
        Value::Object(value)
    }
}

fn write_patch(object: &mut serde_json::Map<String, Value>, key: &str, patch: &InfoPatch<String>) {
    match patch {
        InfoPatch::Omit => {}
        InfoPatch::Clear => {
            object.insert(key.to_string(), Value::Null);
        }
        InfoPatch::Set(value) => {
            object.insert(key.to_string(), Value::String(value.clone()));
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionObservability {
    usage: UsagePair,
    cache: shell::CacheUsageSnapshot,
}

impl SessionObservability {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cache counters from the latest delivered root usage event.
    pub fn cache_usage(&self) -> shell::CacheUsageSnapshot {
        self.cache
    }

    pub(crate) fn observe_event(&mut self, event: &shell::SessionEvent) -> Option<UsageRecord> {
        // Ordinary wire pairing advances at translation. Cache observers advance
        // only after the packet's output and pending journal have been admitted.
        if let shell::SessionEvent::Usage {
            used_tokens,
            used_known,
            ..
        } = event
        {
            used_known
                .then(|| self.observe_used(*used_tokens, None))
                .flatten()
        } else if let shell::SessionEvent::ModelWindows { context_window, .. } = event {
            self.observe_window(*context_window)
        } else {
            None
        }
    }

    pub(crate) fn commit_usage(
        &mut self,
        event: &shell::SessionEvent,
        origin: Option<shell::session::RouteUsageOrigin>,
    ) {
        if let Some(origin) = origin {
            self.observe_route(event, origin)
                .expect("validated route usage origin");
        } else {
            self.cache = event.cache_usage().expect("prepared ordinary usage")
        }
    }

    pub(crate) fn observe_route(
        &mut self,
        event: &shell::SessionEvent,
        origin: shell::session::RouteUsageOrigin,
    ) -> crate::AcpResult<Option<UsageRecord>> {
        use shell::session::RouteUsageOrigin;
        match (event, origin) {
            (
                shell::SessionEvent::ModelWindows { context_window, .. },
                RouteUsageOrigin::Window,
            ) => {
                self.usage.observe_route_window(*context_window);
                Ok(None)
            }
            (_, RouteUsageOrigin::Usage { context_window }) => {
                let cache = event
                    .cache_usage()
                    .ok_or_else(|| crate::ProtocolError::internal("route usage origin mismatch"))?;
                self.cache = cache;
                let shell::SessionEvent::Usage {
                    used_tokens,
                    used_known,
                    ..
                } = event
                else {
                    return Err(crate::ProtocolError::internal(
                        "route usage origin mismatch",
                    ));
                };
                if !used_known {
                    return Ok(None);
                }
                let used = *used_tokens;
                let (used, size) = self.usage.observe_route_used(used, context_window);
                Ok(Some(self.update_usage(used, size, None)))
            }
            _ => Err(crate::ProtocolError::internal(
                "route usage origin mismatch",
            )),
        }
    }

    pub fn update_usage(&self, used: u64, size: u64, cost: Option<VerifiedCost>) -> UsageRecord {
        UsageRecord { used, size, cost }
    }

    pub fn update_info(
        &self,
        title: InfoPatch<String>,
        updated_at: InfoPatch<String>,
    ) -> SessionInfoRecord {
        SessionInfoRecord { title, updated_at }
    }

    pub fn observe_used(&mut self, used: u64, cost: Option<VerifiedCost>) -> Option<UsageRecord> {
        self.usage
            .observe_used(used)
            .map(|(used, size)| self.update_usage(used, size, cost))
    }

    pub fn observe_window(&mut self, window: u64) -> Option<UsageRecord> {
        self.usage
            .observe_window(window)
            .map(|(used, size)| self.update_usage(used, size, None))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientObservability {
    pub compaction: bool,
    pub notices: bool,
    pub boolean_config: bool,
}

impl ClientObservability {
    pub fn from_capabilities(protocol_v2: bool, capabilities: &Value) -> Self {
        let boolean_config = capabilities
            .pointer("/session/configOptions/boolean")
            .is_some_and(Value::is_object);
        if protocol_v2 {
            return Self {
                compaction: true,
                notices: true,
                boolean_config,
            };
        }
        Self {
            compaction: capabilities
                .pointer("/session/compaction")
                .is_some_and(Value::is_object),
            notices: capabilities
                .pointer("/session/notices")
                .is_some_and(Value::is_object),
            boolean_config,
        }
    }
}

pub fn neutral_compaction(effect_source: &Value) -> Vec<Value> {
    let Some(body) = effect_source.as_object() else {
        return Vec::new();
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or_default();
    if id.is_empty() {
        return Vec::new();
    }
    match body.get("op").and_then(Value::as_str) {
        Some("start") => vec![update_json(
            id,
            "in_progress",
            SummaryPatch::Unchanged,
            ErrorPatch::Unchanged,
        )],
        Some("chunk") => {
            let text = body.get("text").and_then(Value::as_str).unwrap_or_default();
            vec![chunk_json(id, text)]
        }
        Some("replace") => {
            let text = body.get("text").and_then(Value::as_str).unwrap_or_default();
            let mut updates: Vec<_> = split_summary(text, SUMMARY_CHUNK_BYTES)
                .into_iter()
                .map(|chunk| chunk_json(id, &chunk))
                .collect();
            updates.push(update_json(
                id,
                "in_progress",
                SummaryPatch::Replace(text.to_string()),
                ErrorPatch::Unchanged,
            ));
            updates
        }
        Some("clear") => vec![update_json(
            id,
            "in_progress",
            SummaryPatch::Clear,
            ErrorPatch::Unchanged,
        )],
        Some("finish") => {
            let status = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("failed");
            let error = match body.get("error") {
                Some(Value::Null) | None => ErrorPatch::Unchanged,
                Some(Value::String(message)) => ErrorPatch::Set(message.clone()),
                Some(_) => ErrorPatch::Unchanged,
            };
            vec![update_json(id, status, SummaryPatch::Unchanged, error)]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
fn effect_json(effect: &CompactionEffect) -> Value {
    match effect {
        CompactionEffect::Chunk { id, text } => chunk_json(id, text),
        CompactionEffect::Update {
            id,
            status,
            summary,
            error,
        } => update_json(id, status.as_str(), summary.clone(), error.clone()),
    }
}

fn chunk_json(id: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "compaction_summary_chunk",
        "compactionId": id,
        "content": {"type": "text", "text": text},
    })
}

fn update_json(id: &str, status: &str, summary: SummaryPatch, error: ErrorPatch) -> Value {
    let mut value = json!({
        "sessionUpdate": "compaction_update",
        "compactionId": id,
        "status": status,
    });
    match summary {
        SummaryPatch::Unchanged => {}
        SummaryPatch::Clear => value["summary"] = Value::Null,
        SummaryPatch::Replace(text) => {
            value["summary"] = json!([{"type": "text", "text": text}]);
        }
    }
    match error {
        ErrorPatch::Unchanged => {}
        ErrorPatch::Clear => value["error"] = Value::Null,
        ErrorPatch::Set(message) => value["error"] = Value::String(message),
    }
    value
}

pub fn is_compaction_update(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some("compaction_update" | "compaction_summary_chunk")
    )
}

pub fn is_notice_update(update: &Value) -> bool {
    update["sessionUpdate"].as_str() == Some("notice")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_chunks_append_twice_and_late_summary_is_rejected() {
        let mut projection = CompactionProjection::new();
        projection.start("op").unwrap();
        let first = projection.append_summary("op", "same").unwrap();
        let second = projection.append_summary("op", "same").unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first, second);
        projection
            .finish("op", CompactionPhase::Completed, None)
            .unwrap();
        assert_eq!(
            projection.append_summary("op", "same"),
            Err(CompactionReject::Late)
        );
        assert_eq!(
            projection.finish("op", CompactionPhase::Failed, None),
            Err(CompactionReject::Late)
        );
    }

    #[test]
    fn clear_nulls_summary_and_unknown_cost_omits_the_key() {
        let mut projection = CompactionProjection::new();
        projection.start("op").unwrap();
        let cleared = projection.clear_summary("op").unwrap();
        let wire = effect_json(&cleared[0]);
        assert!(wire["summary"].is_null());
        assert!(wire.get("error").is_none());
        let usage = SessionObservability::new().update_usage(12, 256, None);
        assert!(usage.to_json().get("cost").is_none());
        let cost = VerifiedCost::try_new(1.5, "usd").unwrap();
        let priced = SessionObservability::new().update_usage(12, 256, Some(cost));
        assert_eq!(priced.to_json()["cost"]["amount"], 1.5);
        assert_eq!(priced.to_json()["cost"]["currency"], "USD");
        assert!(VerifiedCost::try_new(f64::NAN, "USD").is_err());
        assert!(VerifiedCost::try_new(1.0, "US").is_err());
    }

    #[test]
    fn info_patch_distinguishes_omit_clear_and_value() {
        let info = SessionObservability::new().update_info(
            InfoPatch::Clear,
            InfoPatch::Set("2026-10-21T00:00:00Z".into()),
        );
        let wire = info.to_json();
        assert!(wire["title"].is_null());
        assert_eq!(wire["updatedAt"], "2026-10-21T00:00:00Z");
        let omitted = SessionObservability::new()
            .update_info(InfoPatch::Omit, InfoPatch::Omit)
            .to_json();
        assert!(omitted.get("title").is_none());
        assert!(omitted.get("updatedAt").is_none());
    }

    #[test]
    fn boolean_capability_does_not_invent_a_product_setting() {
        let caps = ClientObservability::from_capabilities(
            false,
            &json!({"session": {"compaction": {}, "notices": {}, "configOptions": {"boolean": {}}}}),
        );
        assert!(caps.compaction && caps.notices && caps.boolean_config);
        assert!(BOOLEAN_PRODUCT_SETTING.is_none());
        let rejected = [json!(null), json!(false), json!(true), json!("supported")];
        for value in rejected {
            let caps = ClientObservability::from_capabilities(
                false,
                &json!({"session": {"compaction": value}}),
            );
            assert!(!caps.compaction);
        }
        let v2 = ClientObservability::from_capabilities(true, &json!({}));
        assert!(v2.compaction && v2.notices);
        assert!(!v2.boolean_config);
    }

    #[test]
    fn used_before_first_window_pairs_when_window_arrives() {
        let mut pair = UsagePair::default();
        assert_eq!(pair.observe_used(40), None);
        assert_eq!(pair.observe_window(100), Some((40, 100)));
    }

    #[test]
    fn repeated_same_window_republishes_the_current_pair() {
        let mut pair = UsagePair::default();
        assert_eq!(pair.observe_window(100), None);
        assert_eq!(pair.observe_used(40), Some((40, 100)));
        assert_eq!(pair.observe_window(100), Some((40, 100)));
        assert_eq!(pair.observe_window(100), Some((40, 100)));
    }

    #[test]
    fn repeated_changed_window_waits_until_used_is_refreshed() {
        let mut pair = UsagePair::default();
        assert_eq!(pair.observe_window(100), None);
        assert_eq!(pair.observe_used(40), Some((40, 100)));
        assert_eq!(pair.observe_window(200), None);
        assert_eq!(pair.observe_window(200), None);
        assert_eq!(pair.observe_used(41), Some((41, 200)));
        assert_eq!(pair.observe_window(200), Some((41, 200)));
    }

    #[test]
    fn changed_window_waits_for_a_fresh_used_value() {
        let mut pair = UsagePair::default();
        assert!(pair.observe_window(100).is_none());
        assert_eq!(pair.observe_used(40), Some((40, 100)));
        assert!(pair.observe_window(200).is_none());
        assert_eq!(pair.observe_used(41), Some((41, 200)));
    }

    #[test]
    fn unknown_used_does_not_enter_acp_observability() {
        let mut observability = SessionObservability::new();
        let window = shell::SessionEvent::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 16,
        };
        observability.observe_event(&window);
        let event = shell::CacheUsageSnapshot {
            total_input_tokens: 10,
            total_cached_input_tokens: 4,
            cache_counts_incomplete: true,
            reported_zero: true,
            ..Default::default()
        }
        .event_for_display(None);
        assert_eq!(observability.observe_event(&event), None);
        observability.commit_usage(&event, None);
        assert_eq!(observability.cache_usage().total_input_tokens, 10);
        assert_eq!(observability.cache_usage().total_cached_input_tokens, 4);
        assert!(observability.cache_usage().cache_counts_incomplete);
        assert!(observability.cache_usage().reported_zero);
        assert_eq!(
            observability.usage,
            UsagePair {
                used: None,
                window: Some(100),
                stale: false,
            }
        );
    }
}
