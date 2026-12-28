//! Session-local diagnostics for the stable portion of an encoded provider request.
use crate::{
    ApiBackend, ConversationItem, ConversationRequest, PromptCacheWireOptions, ToolChoice,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

type Fingerprint = [u8; 32];

/// One active route per session. Switching away and back starts a fresh epoch.
/// Keep only digests, never a copy of the prompt, schemas, or conversation.
#[derive(Clone, Default)]
pub struct PrefixEpochGuard(
    Arc<Mutex<Option<Baseline>>>,
    Arc<Mutex<Option<WireHistory>>>,
);

impl std::fmt::Debug for PrefixEpochGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrefixEpochGuard")
    }
}

/// Safe event fields only. A reset is informational even if multiple parts changed.
/// Byte counts sum the serialized model, system and tools values (no history).
#[derive(Debug, PartialEq, Eq)]
pub struct PrefixDiagnostic {
    pub reset_reason: Option<&'static str>,
    pub changed: &'static str,
    pub changed_sections: &'static str,
    pub previous_bytes: usize,
    pub current_bytes: usize,
    pub previous_tool_count: usize,
    pub current_tool_count: usize,
    pub previous_epoch: u64,
    pub epoch: u64,
}

/// Match complete JSON history items against the last completed main
/// request. Counts exclude array punctuation and do not represent KV tokens.
#[derive(Debug, PartialEq, Eq)]
pub struct HistoryPrefixDiagnostic {
    pub previous_items: usize,
    pub current_items: usize,
    pub matched_items: usize,
    pub matched_json_bytes: usize,
    pub comparison_truncated: bool,
    pub same_route: bool,
    pub same_epoch: bool,
    pub same_system: bool,
    pub same_tools: bool,
    pub same_cache_key: bool,
    pub same_tool_choice: bool,
    pub same_output_limit: bool,
}

const MAX_HISTORY_FINGERPRINTS: usize = 2048;
// Use the length of the already serialized HTTP body. Even counting a huge
// base64 string through serde would scan it on the async runtime.
const MAX_HISTORY_JSON_BYTES: usize = 256 * 1024;

/// Owned by one compaction operation, independent of the session's main
/// baseline. Stores only the previous successful attempt's bounded digests.
#[derive(Clone, Default)]
pub struct SummaryHistory(Arc<Mutex<Option<CompletedSummary>>>);

struct CompletedSummary {
    request_id: String,
    attempt: u32,
    history: WireHistory,
}

impl SummaryHistory {
    pub fn compare(
        &self,
        observation: &HistoryObservation,
    ) -> Option<(String, u32, HistoryPrefixDiagnostic)> {
        if observation.main {
            return None;
        }
        let current = observation.candidate.as_ref()?;
        let guard = self.0.try_lock().ok()?;
        let previous = guard.as_ref()?;
        Some((
            previous.request_id.clone(),
            previous.attempt,
            previous.history.compare(current),
        ))
    }

    pub fn commit(&self, observation: HistoryObservation, attempt: u32, request_id: &str) {
        if !observation.main {
            if let Ok(mut previous) = self.0.try_lock() {
                *previous = observation.candidate.map(|history| CompletedSummary {
                    request_id: request_id.to_owned(),
                    attempt,
                    history,
                });
            }
        }
    }
}

/// A physical attempt cannot replace the main baseline until the SSE stream
/// completes. Dropping a failed attempt leaves the previous baseline intact.
pub struct HistoryObservation {
    guard: PrefixEpochGuard,
    candidate: Option<WireHistory>,
    main: bool,
}

impl HistoryObservation {
    /// Counts encoded blocks, not historical DTO rows. Chat Completions
    /// can merge multiple fragments into one reasoning_content field.
    pub fn encoded_reasoning_blocks(&self) -> Option<usize> {
        self.candidate.as_ref()?.reasoning_blocks
    }

    pub fn skipped(&self) -> bool {
        self.candidate.is_none()
    }

    pub fn diagnostic(&self) -> Option<HistoryPrefixDiagnostic> {
        let current = self.candidate.as_ref()?;
        self.guard
            .1
            .try_lock()
            .ok()?
            .as_ref()
            .map(|prev| prev.compare(current))
    }

    pub fn commit(self) {
        if self.main {
            if let Ok(mut previous) = self.guard.1.try_lock() {
                // Also invalidate stale history when a completed main was too large.
                *previous = self.candidate;
            }
        }
    }
}

struct WireHistory {
    epoch: u64,
    route: Fingerprint,
    system: Fingerprint,
    tools: Fingerprint,
    key: Fingerprint,
    choice: Fingerprint,
    limit: Fingerprint,
    count: usize,
    rows: Vec<(Fingerprint, usize)>,
    reasoning_blocks: Option<usize>,
}

impl WireHistory {
    fn capture(
        request: &ConversationRequest,
        body: &Value,
        epoch: u64,
        summary: bool,
    ) -> Option<Self> {
        let (system, rows) = match request.provider_scope.backend {
            ApiBackend::Responses => (
                measure(&body.get("instructions"))?.0,
                body.get("input")?.as_array()?.as_slice(),
            ),
            ApiBackend::Messages => (
                measure(&body.get("system"))?.0,
                body.get("messages")?.as_array()?.as_slice(),
            ),
            ApiBackend::ChatCompletions => {
                let messages = body.get("messages")?.as_array()?;
                let count = messages
                    .iter()
                    .take_while(|m| {
                        matches!(
                            m.get("role").and_then(Value::as_str),
                            Some("system" | "developer")
                        )
                    })
                    .count();
                (measure(&messages[..count])?.0, &messages[count..])
            }
        };
        Some(Self {
            epoch,
            route: measure(&(&request.provider_scope, body.get("model")))?.0,
            system,
            tools: measure(&body.get("tools"))?.0,
            key: measure(&body.get("prompt_cache_key"))?.0,
            choice: measure(&body.get("tool_choice"))?.0,
            limit: measure(&(
                body.get("max_output_tokens"),
                body.get("max_tokens"),
                body.get("max_completion_tokens"),
            ))?
            .0,
            count: rows.len(),
            reasoning_blocks: (summary && rows.len() <= MAX_HISTORY_FINGERPRINTS).then(|| {
                rows.iter()
                    .map(|row| match request.provider_scope.backend {
                        ApiBackend::Responses => usize::from(
                            row.get("type").and_then(Value::as_str) == Some("reasoning"),
                        ),
                        ApiBackend::ChatCompletions => usize::from(
                            row.get("role").and_then(Value::as_str) == Some("assistant")
                                && row
                                    .get("reasoning_content")
                                    .and_then(Value::as_str)
                                    .is_some(),
                        ),
                        ApiBackend::Messages => row
                            .get("content")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|b| {
                                matches!(
                                    b.get("type").and_then(Value::as_str),
                                    Some("thinking" | "redacted_thinking")
                                )
                            })
                            .count(),
                    })
                    .sum()
            }),
            rows: rows
                .iter()
                .take(MAX_HISTORY_FINGERPRINTS)
                .map(measure)
                .collect::<Option<_>>()?,
        })
    }

    fn compare(&self, next: &Self) -> HistoryPrefixDiagnostic {
        let mut matched_items = 0;
        let mut matched_json_bytes = 0usize;
        for (a, b) in self.rows.iter().zip(&next.rows) {
            if a != b {
                break;
            }
            matched_items += 1;
            matched_json_bytes = matched_json_bytes.saturating_add(a.1);
        }
        HistoryPrefixDiagnostic {
            previous_items: self.count,
            current_items: next.count,
            matched_items,
            matched_json_bytes,
            comparison_truncated: matched_items == MAX_HISTORY_FINGERPRINTS
                && matched_items < self.count.min(next.count),
            same_route: self.route == next.route,
            same_epoch: self.epoch == next.epoch,
            same_system: self.system == next.system,
            same_tools: self.tools == next.tools,
            same_cache_key: self.key == next.key,
            same_tool_choice: self.choice == next.choice,
            same_output_limit: self.limit == next.limit,
        }
    }
}

struct Epoch {
    history: u64,
    provider: Fingerprint,
    model: Fingerprint,
    roster: Fingerprint,
    cache: Option<PromptCacheWireOptions>,
    cache_variant: u8,
    chat_image_notice: bool,
}

impl Epoch {
    // A model switch can also replace the provider and the tool roster.
    // Report the most specific cause rather than inferring why a tool was added.
    fn reset_reason(&self, next: &Self) -> Option<&'static str> {
        if self.model != next.model {
            Some("model")
        } else if self.provider != next.provider {
            Some("provider")
        } else if self.history != next.history {
            Some("history_epoch")
        } else if self.cache_variant != next.cache_variant {
            Some("cache_variant")
        } else if self.cache != next.cache {
            Some("cache_options")
        } else if self.roster != next.roster {
            Some("tool_roster")
        } else if self.chat_image_notice != next.chat_image_notice {
            Some("chat_image_notice")
        } else {
            None
        }
    }
}

struct Baseline {
    epoch: Epoch,
    model: Fingerprint,
    system: Fingerprint,
    tools: Fingerprint,
    bytes: usize,
    tool_count: usize,
    sections: Option<SectionHashes>,
    cache_block: bool,
}

// Count the JSON bytes in the same pass that hashes them, without allocating
// another copy of the prompt or the schemas.
#[derive(Default)]
struct WireHash {
    digest: Sha256,
    bytes: usize,
}

impl std::io::Write for WireHash {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.digest.update(buf);
        self.bytes = self.bytes.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn measure(value: &(impl Serialize + ?Sized)) -> Option<(Fingerprint, usize)> {
    let mut hash = WireHash::default();
    serde_json::to_writer(&mut hash, value).ok()?;
    Some((hash.digest.finalize().into(), hash.bytes))
}

#[derive(Clone, Copy)]
struct SectionHashes([Fingerprint; 4]);

impl SectionHashes {
    fn from_spans(
        request: &ConversationRequest,
        spans: impl IntoIterator<Item = (&'static str, std::ops::Range<usize>)>,
    ) -> Option<Self> {
        let ConversationItem::System(system) = request.items.first()? else {
            return None;
        };
        let mut hashes: [Sha256; 4] = Default::default();
        let mut cursor = 0;
        for (kind, range) in spans {
            if range.start != cursor {
                return None;
            }
            let hash = match kind {
                "system" => &mut hashes[0],
                "project" => &mut hashes[1],
                "extension" => &mut hashes[2],
                "unknown" => &mut hashes[3],
                _ => return None,
            };
            cursor = range.end;
            hash.update(system.content.get(range)?.as_bytes());
        }
        (cursor != 0 && cursor == system.content.len())
            .then(|| Self(hashes.map(|hash| hash.finalize().into())))
    }

    fn changed(self, next: Self) -> &'static str {
        // Repartitioning the same text can change several buckets at once.
        // Do not claim a source if the two sets of spans are ambiguous.
        let changed: [bool; 4] = std::array::from_fn(|i| self.0[i] != next.0[i]);
        match changed {
            [true, false, false, false] => "system",
            [false, true, false, false] => "project",
            [false, false, true, false] => "extension",
            _ => "unknown",
        }
    }
}

// Only recognize the exact single-text envelopes produced by our encoders.
// This is attribution evidence only; always hash the entire wire value below.
fn system_text(value: &Value, backend: ApiBackend) -> Option<(&str, bool)> {
    if let Some(text) = value.as_str() {
        return Some((text, false));
    }
    let [block] = value.as_array()?.as_slice() else {
        return None;
    };
    let (marker, key, expected) = match backend {
        ApiBackend::Messages => ("cache_control", "type", "ephemeral"),
        ApiBackend::ChatCompletions => ("prompt_cache_breakpoint", "mode", "explicit"),
        ApiBackend::Responses => return None,
    };
    let control = block.get(marker)?.as_object()?;
    if block.as_object()?.len() != 3
        || block.get("type")? != "text"
        || control.len() != 1
        || control.get(key)? != expected
    {
        return None;
    }
    Some((block.get("text")?.as_str()?, true))
}

pub(crate) struct PrefixBinding {
    guard: PrefixEpochGuard,
    history: u64,
    sections: Option<SectionHashes>,
}

impl std::fmt::Debug for PrefixBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrefixBinding")
    }
}

impl PrefixBinding {
    pub(crate) fn new(
        guard: &PrefixEpochGuard,
        history: u64,
        request: &ConversationRequest,
        spans: impl IntoIterator<Item = (&'static str, std::ops::Range<usize>)>,
    ) -> Self {
        Self {
            guard: guard.clone(),
            history,
            sections: SectionHashes::from_spans(request, spans),
        }
    }

    pub(crate) fn observe_history(
        &self,
        request: &ConversationRequest,
        backend: ApiBackend,
        body: &Value,
        kind: &str,
        encoded_bytes: Option<usize>,
    ) -> Option<HistoryObservation> {
        if backend != request.provider_scope.backend || !matches!(kind, "main" | "compaction") {
            return None;
        }
        let candidate = encoded_bytes
            .filter(|n| *n <= MAX_HISTORY_JSON_BYTES)
            .and_then(|_| WireHistory::capture(request, body, self.history, kind == "compaction"));
        Some(HistoryObservation {
            guard: self.guard.clone(),
            candidate,
            main: kind == "main",
        })
    }

    pub(crate) fn observe(
        &self,
        request: &ConversationRequest,
        backend: ApiBackend,
        body: &Value,
        cache_variant: u8,
    ) -> Option<PrefixDiagnostic> {
        if request.tool_choice != ToolChoice::Auto || backend != request.provider_scope.backend {
            return None;
        }
        if let Some(choice) = body.get("tool_choice") {
            if choice != "auto" && choice.get("type").and_then(Value::as_str) != Some("auto") {
                return None;
            }
        }

        let ((system, system_bytes), text) = match backend {
            ApiBackend::Responses | ApiBackend::Messages => {
                let key = if backend == ApiBackend::Responses {
                    "instructions"
                } else {
                    "system"
                };
                let value = body.get(key)?;
                (measure(value)?, system_text(value, backend))
            }
            ApiBackend::ChatCompletions => {
                let messages = body.get("messages")?.as_array()?;
                let count = messages
                    .iter()
                    .take_while(|m| {
                        matches!(
                            m.get("role").and_then(Value::as_str),
                            Some("system" | "developer")
                        )
                    })
                    .count();
                let prefix = &messages[..count];
                let text = match prefix {
                    [msg]
                        if msg.as_object().is_some_and(|m| m.len() == 2)
                            && msg["role"] == "system" =>
                    {
                        system_text(&msg["content"], backend)
                    }
                    _ => None,
                };
                (measure(prefix)?, text)
            }
        };
        let sections = self.sections.filter(|_| {
            matches!(
                (request.items.first(), text),
                (Some(ConversationItem::System(source)), Some((wire, _))) if source.content == wire
            )
        });
        // Subset transitions (tool_search, role restrictions) are legitimate. Order,
        // descriptions and schemas still participate in the full wire fingerprint.
        let mut names = Vec::new();
        if let Some(tools) = body.get("tools") {
            for tool in tools.as_array()? {
                let spec = match backend {
                    ApiBackend::ChatCompletions => tool.get("function")?,
                    _ => tool,
                };
                names.push(spec.get("name")?.as_str()?);
            }
        }
        names.sort_unstable();
        let (model, model_bytes) = measure(body.get("model")?.as_str()?)?;
        let (tools, tools_bytes) = match body.get("tools") {
            Some(tools) => measure(tools)?,
            None => ([0; 32], 0),
        };
        let current = Baseline {
            epoch: Epoch {
                history: self.history,
                provider: measure(&(backend, &request.provider_scope.provider_id))?.0,
                model: measure(&request.provider_scope.model)?.0,
                roster: measure(&names)?.0,
                cache: request.prompt_cache_options,
                cache_variant,
                // Chat can append a security notice when tool images first appear.
                chat_image_notice: backend == ApiBackend::ChatCompletions && request.items.iter()
                    .any(|item| matches!(item, ConversationItem::ToolResult(t) if !t.images.is_empty())),
            },
            model,
            system,
            tools,
            bytes: model_bytes.saturating_add(system_bytes).saturating_add(tools_bytes),
            tool_count: names.len(),
            sections,
            cache_block: text.is_some_and(|(_, block)| block),
        };

        // Never wait for another observer. Advance after a warning so persistent
        // drift produces one event, not one event per subsequent turn.
        let mut guard = self.guard.0.try_lock().ok()?;
        let previous = guard.replace(current)?;
        let current = guard.as_ref()?;
        let reset_reason = previous.epoch.reset_reason(&current.epoch);
        let changed = match (
            previous.model != current.model,
            previous.system != current.system,
            previous.tools != current.tools,
        ) {
            (false, false, false) if reset_reason.is_none() => return None,
            (false, false, false) => "none",
            (true, false, false) => "model",
            (false, true, false) => "system",
            (false, false, true) => "tools",
            (true, true, false) => "model,system",
            (true, false, true) => "model,tools",
            (false, true, true) => "system,tools",
            (true, true, true) => "model,system,tools",
        };
        let changed_sections = match (previous.sections, current.sections) {
            _ if previous.system == current.system => "none",
            (Some(a), Some(b)) if previous.cache_block == current.cache_block => a.changed(b),
            _ => "unknown",
        };
        Some(PrefixDiagnostic {
            reset_reason,
            changed,
            changed_sections,
            previous_bytes: previous.bytes,
            current_bytes: current.bytes,
            previous_tool_count: previous.tool_count,
            current_tool_count: current.tool_count,
            previous_epoch: previous.epoch.history,
            epoch: current.epoch.history,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{
        chat_completions::encode_chat_completions, messages::encode_messages,
        responses::encode_responses,
    };
    use crate::{ProviderScope, RequestPayload, ToolSpec};
    use serde_json::json;

    fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "private tool description".into(),
            parameters: json!({"type":"object", "properties":{}}),
        }
    }

    fn request(backend: ApiBackend) -> ConversationRequest {
        ConversationRequest::new(
            ProviderScope::new(backend, "provider", "model-a"),
            vec![
                ConversationItem::system("private system"),
                ConversationItem::user("first"),
            ],
            vec![tool("read"), tool("search")],
        )
    }

    fn encode(req: &ConversationRequest) -> Value {
        match req.provider_scope.backend {
            ApiBackend::Responses => encode_responses(req),
            ApiBackend::Messages => encode_messages(req),
            ApiBackend::ChatCompletions => encode_chat_completions(req),
        }
        .unwrap()
    }

    const BACKENDS: [ApiBackend; 3] = [
        ApiBackend::Responses,
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
    ];

    #[test]
    fn summary_prefix_counts_only_encoded_reasoning() {
        for (backend, body, expected) in [
            (
                ApiBackend::Responses,
                json!({"input":[{"type":"reasoning"},{"type":"message"}]}),
                1,
            ),
            (
                ApiBackend::ChatCompletions,
                json!({"messages":[{"role":"assistant","reasoning_content":"a\\nb"},{"role":"user","content":"b"}]}),
                1,
            ),
            (
                ApiBackend::Messages,
                json!({"messages":[{"role":"assistant","content":[{"type":"thinking"},{"type":"redacted_thinking"},{"type":"text"}]}]}),
                2,
            ),
        ] {
            let guard = PrefixEpochGuard::default();
            let payload = RequestPayload::from(request(backend)).with_prefix_guard(&guard, 1);
            let count = |size| {
                payload
                    .prepare_history_prefix(backend, &body, "compaction", Some(size))
                    .unwrap()
                    .encoded_reasoning_blocks()
            };
            assert_eq!(count(512), Some(expected));
            assert_eq!(count(MAX_HISTORY_JSON_BYTES + 1), None);
        }
    }

    #[test]
    fn summary_prefix_tracks_only_completed_attempts_in_one_compaction() {
        let backend = ApiBackend::Responses;
        let guard = PrefixEpochGuard::default();
        let payload = RequestPayload::from(request(backend)).with_prefix_guard(&guard, 1);
        let summaries = SummaryHistory::default();
        let observe = |kind, body: &Value| {
            payload
                .prepare_history_prefix(
                    backend,
                    body,
                    kind,
                    Some(serde_json::to_vec(body).unwrap().len()),
                )
                .unwrap()
        };
        observe("main", &json!({"input":["a"]})).commit();
        let first = observe("compaction", &json!({"input":["a","b","first"]}));
        assert!(summaries.compare(&first).is_none());
        summaries.commit(first, 2, "first-request");
        drop(observe("compaction", &json!({"input":["interrupted"]})));
        let next = observe("compaction", &json!({"input":["a","b","retry"]}));
        let (id, attempt, comparison) = summaries.compare(&next).unwrap();
        assert_eq!(id, "first-request");
        assert_eq!((attempt, comparison.matched_items), (2, 2));
        assert_eq!(next.diagnostic().unwrap().matched_items, 1);
        assert!(SummaryHistory::default().compare(&next).is_none());
        summaries.commit(
            observe(
                "compaction",
                &json!({"input":["x".repeat(MAX_HISTORY_JSON_BYTES)]}),
            ),
            1,
            "too-large",
        );
        assert!(summaries.compare(&next).is_none());
    }

    #[test]
    fn history_prefix_stream_retry_and_large_requests_do_not_corrupt_the_baseline() {
        let backend = ApiBackend::Responses;
        let guard = PrefixEpochGuard::default();
        let payload = RequestPayload::from(request(backend)).with_prefix_guard(&guard, 1);
        let observation = |body: &Value| {
            payload
                .prepare_history_prefix(
                    backend,
                    body,
                    "main",
                    Some(serde_json::to_vec(body).unwrap().len()),
                )
                .unwrap()
        };
        let initial = json!({"input":["initial"]});
        let changed = json!({"input":["next"]});
        observation(&initial).commit();
        let interrupted = observation(&changed);
        assert_eq!(interrupted.diagnostic().unwrap().matched_items, 0);
        drop(interrupted);
        let retry = observation(&changed);
        assert_eq!(retry.diagnostic().unwrap().matched_items, 0);
        retry.commit();
        assert_eq!(observation(&changed).diagnostic().unwrap().matched_items, 1);
        let huge = json!({"input":[{"image_url":"x".repeat(MAX_HISTORY_JSON_BYTES)}]});
        let skipped = observation(&huge);
        assert!(skipped.skipped());
        assert!(skipped.diagnostic().is_none());
        drop(skipped);
        assert_eq!(observation(&changed).diagnostic().unwrap().matched_items, 1);
        observation(&huge).commit();
        assert!(observation(&changed).diagnostic().is_none());
    }

    #[test]
    fn history_diagnostics_compare_compactions_to_main_without_mutating_the_wire() {
        for backend in BACKENDS {
            let guard = PrefixEpochGuard::default();
            let req = request(backend);
            let original = encode(&req);
            let payload = RequestPayload::from(req).with_prefix_guard(&guard, 7);
            let observe =
                |body: &Value, kind| payload.history_prefix_diagnostic(backend, body, kind);
            assert_eq!(observe(&original, "main"), None);
            let mut next = original.clone();
            let field = if backend == ApiBackend::Responses {
                "input"
            } else {
                "messages"
            };
            let first = next[field].as_array().unwrap().len() - 1;
            let bytes = serde_json::to_vec(&next[field][first]).unwrap().len();
            next[field]
                .as_array_mut()
                .unwrap()
                .push(json!({"role":"user","content":"private summary"}));
            next["tool_choice"] = json!("none");
            next["max_tokens"] = json!(1234);
            let unchanged = next.clone();
            let a = observe(&next, "compaction").unwrap();
            assert_eq!(a.matched_items, 1);
            assert_eq!(a.matched_json_bytes, bytes);
            assert_eq!(a.current_items, 2);
            assert!(
                a.same_tools && a.same_system && a.same_route && a.same_epoch && a.same_cache_key
            );
            assert!(!a.same_tool_choice && !a.same_output_limit && !a.comparison_truncated);
            assert!(!format!("{a:?}").contains("private"));
            assert_eq!(next, unchanged);
            next[field][first] = json!({"role":"user","content":"changed"});
            next["prompt_cache_key"] = json!("another");
            next["tools"] = json!([]);
            let b = observe(&next, "compaction").unwrap();
            assert_eq!(b.matched_items, 0);
            assert!(!b.same_cache_key && !b.same_tools);
            assert_eq!(observe(&original, "main").unwrap().matched_items, 1);
            assert_eq!(observe(&original, "other"), None);
        }
    }

    #[test]
    fn history_diagnostics_bound_storage_and_mark_incomplete_matches() {
        let backend = ApiBackend::Responses;
        let guard = PrefixEpochGuard::default();
        let payload = RequestPayload::from(request(backend)).with_prefix_guard(&guard, 1);
        let rows = vec![json!("x"); MAX_HISTORY_FINGERPRINTS + 1];
        let body = json!({"input":rows});
        assert_eq!(
            payload.history_prefix_diagnostic(backend, &body, "main"),
            None
        );
        let a = payload
            .history_prefix_diagnostic(backend, &body, "main")
            .unwrap();
        assert!(a.comparison_truncated);
        assert_eq!(a.matched_items, MAX_HISTORY_FINGERPRINTS);
        let lock = guard.1.lock().unwrap();
        assert_eq!(
            payload.history_prefix_diagnostic(backend, &body, "main"),
            None
        );
        drop(lock);
    }

    #[test]
    fn attributes_only_verified_wire_text_and_measures_encoded_bytes() {
        for backend in BACKENDS {
            let guard = PrefixEpochGuard::default();
            let observe = |text: &str, wire_override: Option<&str>| {
                let mut req = request(backend);
                req.items[0] = ConversationItem::system(text);
                let payload = RequestPayload::from(req.clone()).with_prefix_guard_and_sections(
                    &guard,
                    3,
                    [
                        ("system", 0..1),
                        ("project", 1..2),
                        ("extension", 2..text.len()),
                    ],
                );
                if let Some(other) = wire_override {
                    req.items[0] = ConversationItem::system(other);
                }
                let body = encode(&req);
                let system = match backend {
                    ApiBackend::Responses => body["instructions"].clone(),
                    ApiBackend::Messages => body["system"].clone(),
                    ApiBackend::ChatCompletions => json!([body["messages"][0]]),
                };
                let bytes: usize = [&body["model"], &system, &body["tools"]]
                    .into_iter()
                    .map(|v| serde_json::to_vec(v).unwrap().len())
                    .sum();
                (payload.prefix_diagnostic(backend, &body, 0), bytes)
            };
            let (first, size) = observe("ab中", None);
            assert_eq!(first, None);
            let (event, current) = observe("ab中\n\"private", None);
            let event = event.unwrap();
            assert_eq!(event.changed, "system");
            assert_eq!(event.changed_sections, "extension");
            assert_eq!((event.previous_bytes, event.current_bytes), (size, current));
            assert!(!format!("{event:?}").contains("private"));
            assert_eq!(
                observe("ac中\n\"private", None).0.unwrap().changed_sections,
                "project"
            );
            assert_eq!(
                observe("dc中\n\"private", None).0.unwrap().changed_sections,
                "system"
            );
            // A wire-only rewrite is a real drift, but its source cannot be inferred.
            let event = observe("dc中\n\"private", Some("rewritten")).0.unwrap();
            assert_eq!(event.changed_sections, "unknown");
            assert_eq!(event.changed, "system");
            assert_eq!(event.reset_reason, None);
        }
    }

    #[test]
    fn chat_cache_breakpoint_allows_attribution_only_for_known_envelope() {
        let backend = ApiBackend::ChatCompletions;
        let guard = PrefixEpochGuard::default();
        let observe = |text: &str, rewrite: bool| {
            let mut req = request(backend);
            req.items[0] = ConversationItem::system(text);
            req.prompt_cache_options = Some(PromptCacheWireOptions {
                enabled: true,
                send_prompt_cache_key: false,
                apply_messages_cache_control: false,
                openai_breakpoints: Some(crate::OpenAiPromptCacheOptions {
                    mode: crate::PromptCacheMode::Explicit,
                    ttl: crate::PromptCacheTtl::Minutes30,
                    breakpoint: crate::PromptCacheBreakpoint::Auto,
                }),
            });
            let mut body = encode(&req);
            if rewrite {
                body["messages"][0]["content"][0]["extra"] = json!(true);
            }
            RequestPayload::from(req)
                .with_prefix_guard_and_sections(&guard, 0, [("project", 0..text.len())])
                .prefix_diagnostic(backend, &body, 0)
        };
        assert_eq!(observe("first", false), None);
        assert_eq!(
            observe("second", false).unwrap().changed_sections,
            "project"
        );
        let event = observe("third", true).unwrap();
        assert_eq!(event.changed, "system");
        assert_eq!(event.changed_sections, "unknown");
    }

    #[test]
    fn invalid_or_ambiguous_spans_cannot_cause_or_suppress_drift() {
        let backend = ApiBackend::Responses;
        let guard = PrefixEpochGuard::default();
        let observe = |text: &str, kind, range| {
            let mut req = request(backend);
            req.items[0] = ConversationItem::system(text);
            let body = encode(&req);
            RequestPayload::from(req)
                .with_prefix_guard_and_sections(&guard, 0, [(kind, range)])
                .prefix_diagnostic(backend, &body, 0)
        };
        assert_eq!(observe("中", "project", 0..3), None);
        assert_eq!(observe("中", "extension", 0..3), None);
        assert_eq!(
            observe("文", "project", 0..3).unwrap().changed_sections,
            "unknown"
        );
        assert_eq!(
            observe("中", "project", 0..2).unwrap().changed_sections,
            "unknown"
        );
        assert_eq!(
            observe("文", "project", 0..3).unwrap().changed_sections,
            "unknown"
        );
        let event = observe("中", "private label", 0..3).unwrap();
        assert_eq!(event.changed_sections, "unknown");
        assert!(!format!("{event:?}").contains("private"));
    }

    #[test]
    fn changes_to_cache_policy_and_backend_reset_the_baseline() {
        let guard = PrefixEpochGuard::default();
        let observe = |req: &ConversationRequest| {
            RequestPayload::from(req.clone())
                .with_prefix_guard(&guard, 0)
                .prefix_diagnostic(req.provider_scope.backend, &encode(req), 0)
        };
        let mut req = request(ApiBackend::Messages);
        assert_eq!(observe(&req), None);
        req.prompt_cache_options = Some(PromptCacheWireOptions {
            enabled: false,
            send_prompt_cache_key: false,
            apply_messages_cache_control: false,
            openai_breakpoints: None,
        });
        assert_eq!(observe(&req).unwrap().reset_reason, Some("cache_options"));
        assert_eq!(observe(&req), None);
        req.provider_scope.backend = ApiBackend::ChatCompletions;
        assert_eq!(observe(&req).unwrap().reset_reason, Some("provider"));
    }

    #[test]
    fn compares_only_encoded_prefix_and_reports_each_change_once() {
        for backend in BACKENDS {
            let guard = PrefixEpochGuard::default();
            let req = request(backend);
            let payload = RequestPayload::from(req.clone()).with_prefix_guard(&guard, 0);
            assert_eq!(
                serde_json::to_value(&payload).unwrap(),
                serde_json::to_value(&req).unwrap()
            );
            let check = |body: &Value| payload.prefix_drift(backend, body, 0);
            let mut body = encode(&req);
            let original = body.clone();
            assert_eq!(check(&body), None);
            assert_eq!(check(&body), None);
            assert_eq!(body, original);
            body["temperature"] = json!(0.5);
            body["thinking"] = json!({"type":"disabled"});
            let history = if backend == ApiBackend::Responses {
                "input"
            } else {
                "messages"
            };
            body[history]
                .as_array_mut()
                .unwrap()
                .push(json!({"role":"user","content":"next"}));
            assert_eq!(check(&body), None);
            match backend {
                ApiBackend::Responses => body["instructions"] = json!("edited"),
                ApiBackend::Messages => body["system"] = json!([{"type":"text","text":"edited"}]),
                ApiBackend::ChatCompletions => body["messages"][0]["content"] = json!("edited"),
            }
            assert_eq!(check(&body), Some("system"));
            assert_eq!(check(&body), None);
            let spec = if backend == ApiBackend::ChatCompletions {
                &mut body["tools"][0]["function"]
            } else {
                &mut body["tools"][0]
            };
            spec["description"] = json!("dynamic");
            assert_eq!(check(&body), Some("tools"));
            body["tools"].as_array_mut().unwrap().reverse();
            assert_eq!(check(&body), Some("tools"));
            body["model"] = json!("unexpected-wire-model");
            assert_eq!(check(&body), Some("model"));
            assert_eq!(check(&original), Some("model,system,tools"));
        }
    }

    #[test]
    fn route_compaction_and_roster_changes_start_new_epochs() {
        for backend in BACKENDS {
            let guard = PrefixEpochGuard::default();
            let mut req = request(backend);
            let check = |req: &ConversationRequest, epoch| {
                RequestPayload::from(req.clone())
                    .with_prefix_guard(&guard, epoch)
                    .prefix_diagnostic(backend, &encode(req), 0)
            };
            assert_eq!(check(&req, 0), None);
            req.model = "model-b".into();
            req.provider_scope.model.clone_from(&req.model);
            req.items[0] = ConversationItem::system("new model prompt");
            assert_eq!(check(&req, 0).unwrap().reset_reason, Some("model"));
            req.provider_scope.provider_id = "other".into();
            let provider = check(&req, 0).unwrap();
            assert_eq!(provider.reset_reason, Some("provider"));
            assert_eq!(provider.changed, "none");
            req.items[0] = ConversationItem::system("compacted");
            let compact = check(&req, 1).unwrap();
            assert_eq!(compact.reset_reason, Some("history_epoch"));
            assert_eq!((compact.previous_epoch, compact.epoch), (0, 1));
            req.tools.push(tool("deferred"));
            let added = check(&req, 1).unwrap();
            assert_eq!(added.reset_reason, Some("tool_roster"));
            assert_eq!(
                (added.previous_tool_count, added.current_tool_count),
                (2, 3)
            );
            assert!(added.current_bytes > added.previous_bytes);
            req.tools.truncate(1);
            assert_eq!(check(&req, 1).unwrap().reset_reason, Some("tool_roster"));
            req.tools[0] = tool("replacement");
            assert_eq!(check(&req, 1).unwrap().reset_reason, Some("tool_roster"));
            req.tools[0].parameters["description"] = json!("changed schema");
            let drift = check(&req, 1).unwrap();
            assert_eq!(drift.reset_reason, None);
            assert_eq!(drift.changed, "tools");
            assert_eq!(drift.changed_sections, "none");
            req.tools.clear();
            assert_eq!(check(&req, 1).unwrap().reset_reason, Some("tool_roster"));
            assert_eq!(check(&req, 1), None);
        }
    }

    #[test]
    fn forced_requests_and_other_sessions_cannot_replace_the_baseline() {
        for backend in BACKENDS {
            let guard = PrefixEpochGuard::default();
            let req = request(backend);
            let body = encode(&req);
            let mut other = req.clone();
            other.items[0] = ConversationItem::system("unrelated");
            let payload = RequestPayload::from(req.clone()).with_prefix_guard(&guard, 0);
            let check = |req: &ConversationRequest| {
                RequestPayload::from(req.clone())
                    .with_prefix_guard(&guard, 0)
                    .prefix_drift(backend, &encode(req), 0)
            };
            other.tool_choice = ToolChoice::Named("read".into());
            assert_eq!(check(&other), None);
            assert_eq!(check(&req), None);
            other.tool_choice = ToolChoice::None;
            assert_eq!(check(&other), None);
            other.tool_choice = ToolChoice::Auto;
            assert_eq!(
                RequestPayload::from(other.clone())
                    .with_prefix_guard(&PrefixEpochGuard::default(), 0)
                    .prefix_diagnostic(backend, &encode(&other), 0),
                None
            );
            assert_eq!(payload.prefix_diagnostic(backend, &Value::Null, 0), None);
            let lock = guard.0.lock().unwrap();
            assert_eq!(check(&other), None);
            drop(lock);
            assert_eq!(check(&req), None);
            assert_eq!(check(&other), Some("system"));
            assert_eq!(
                payload
                    .prefix_diagnostic(backend, &body, 1)
                    .unwrap()
                    .reset_reason,
                Some("cache_variant")
            );
            assert_eq!(payload.prefix_drift(backend, &body, 0), None);
        }
    }
}
