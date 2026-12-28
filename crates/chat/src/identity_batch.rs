//! Persistent V4 tool-batch and tool-result identity planning and validation.

use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;

use protocol::{ContentBudget, ContentReservation, ConversationItem};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::projection::ProjectionJournal;
use crate::{ChatError, ChatResult, HistorySnapshot};

pub const IDENTITY_WATERMARK_VERSION: u32 = 1;
pub const TOOL_BATCH_IDENTITY_VERSION: u32 = 1;
pub const TOOL_RESULT_BINDING_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityWatermark {
    pub version: u32,
    pub namespace: String,
    pub history_epoch: u64,
    pub next_sequence: u64,
}

impl IdentityWatermark {
    pub(crate) fn fresh(history_epoch: u64) -> Self {
        Self::new(fresh_namespace(), history_epoch)
    }

    pub(crate) fn new(namespace: String, history_epoch: u64) -> Self {
        Self {
            version: IDENTITY_WATERMARK_VERSION,
            namespace,
            history_epoch,
            next_sequence: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolBatchMode {
    Normal,
    Truncated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBatchRequest {
    pub mode: ToolBatchMode,
    pub turn_id: String,
    pub executor_id: String,
    pub session_id: String,
}

/// Reliable delivery requires persistent identities. Native delivery can use
/// the same bindings while retaining an existing V4 transcript's format.
pub enum SampleToolBatch {
    Required(ToolBatchRequest),
    ExistingV4(ToolBatchRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolBatchCallEntry {
    pub assistant_offset: usize,
    pub raw_index: usize,
    pub provider_call_id: String,
    pub selected: bool,
    pub display_id: Option<String>,
    pub sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolBatchRecord {
    pub version: u32,
    pub batch_id: String,
    pub turn_id: String,
    pub executor_id: String,
    pub history_epoch: u64,
    pub mode: ToolBatchMode,
    pub assistant_count: usize,
    pub entries: Vec<ToolBatchCallEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultSource {
    Observed,
    Synthetic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultBinding {
    pub version: u32,
    pub batch_id: String,
    pub assistant_offset: usize,
    pub raw_index: usize,
    pub display_id: String,
    pub provider_call_id: String,
    pub source: ToolResultSource,
}

impl ToolBatchRecord {
    /// A compacted window may start after leading assistant commentary.
    /// Every actual call must still occupy the same slot counted from the end.
    pub(crate) fn same_call_slots(&self, retained: &Self) -> bool {
        let Some(shift) = self.assistant_count.checked_sub(retained.assistant_count) else {
            return false;
        };
        self.mode == retained.mode
            && self.entries.len() == retained.entries.len()
            && self.entries.iter().zip(&retained.entries).all(|(a, b)| {
                a.assistant_offset.checked_sub(shift) == Some(b.assistant_offset)
                    && a.raw_index == b.raw_index
                    && a.provider_call_id == b.provider_call_id
                    && a.selected == b.selected
            })
    }

    pub(crate) fn same_occurrence(&self, retained: &Self) -> bool {
        self.batch_id == retained.batch_id
            && self.version == retained.version
            && self.turn_id == retained.turn_id
            && self.executor_id == retained.executor_id
            && self.history_epoch == retained.history_epoch
            && self.same_call_slots(retained)
            && self
                .entries
                .iter()
                .zip(&retained.entries)
                .all(|(a, b)| a.display_id == b.display_id && a.sequence == b.sequence)
    }
}

impl ToolResultBinding {
    /// Both histories are validated independently. A selected display ID is
    /// unique and bound to one slot, even if its assistant window got shorter.
    pub(crate) fn same_occurrence(&self, retained: &Self) -> bool {
        self.batch_id == retained.batch_id
            && self.display_id == retained.display_id
            && self.version == retained.version
            && self.provider_call_id == retained.provider_call_id
            && self.raw_index == retained.raw_index
            && self.source == retained.source
            && self.assistant_offset >= retained.assistant_offset
    }
}

#[derive(Debug, Clone)]
pub struct CommittedSample {
    pub next_assistant_ordinal: u64,
    pub tool_batch: Option<ToolBatchRecord>,
}

#[derive(Debug, Clone)]
pub struct ReplayHistoryBundle {
    pub items: HistorySnapshot,
    pub is_v4: bool,
    pub tool_batches: Vec<(usize, ToolBatchRecord)>,
    pub tool_result_bindings: Vec<(usize, ToolResultBinding)>,
}

impl ReplayHistoryBundle {
    /// Returns `(assistant_row, raw_slot, observed_result_row)` triples.
    pub fn observed_calls(&self) -> Vec<(usize, usize, usize)> {
        if !self.is_v4 {
            return legacy_observed_calls(&self.items);
        }
        let batches: HashMap<usize, &ToolBatchRecord> =
            self.tool_batches.iter().map(|(i, b)| (*i, b)).collect();
        let bindings: HashMap<usize, &ToolResultBinding> = self
            .tool_result_bindings
            .iter()
            .map(|(i, b)| (*i, b))
            .collect();
        observed_call_triples(
            &self.items,
            self.is_v4,
            |i| batches.get(&i).copied(),
            |i| bindings.get(&i).copied(),
        )
    }
}

/// Returns `(assistant_row, raw_slot, observed_result_row)` triples using V4
/// batch/slot bindings when `is_v4`, or closed unambiguous groups in legacy history.
pub fn observed_call_triples<'a>(
    items: &[ConversationItem],
    is_v4: bool,
    batch_at: impl Fn(usize) -> Option<&'a ToolBatchRecord>,
    binding_at: impl Fn(usize) -> Option<&'a ToolResultBinding>,
) -> Vec<(usize, usize, usize)> {
    if !is_v4 {
        return legacy_observed_calls(items);
    }
    let mut active: Option<&ToolBatchRecord> = None;
    let mut slots = HashMap::new();
    let mut observed = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => {
                active = None;
                slots.clear();
            }
            ConversationItem::Assistant(_) => {
                slots.clear();
                active = batch_at(i).filter(|b| b.version == TOOL_BATCH_IDENTITY_VERSION);
                if let Some(batch) = active {
                    if batch.assistant_count > i + 1 {
                        continue;
                    }
                    if let Ok(rows) = batch_assistant_indices(
                        items,
                        |j| batch_at(j).is_some(),
                        i,
                        batch.assistant_count,
                    ) {
                        for entry in batch.entries.iter().filter(|entry| entry.selected) {
                            let Some(&row) = rows.get(entry.assistant_offset) else {
                                continue;
                            };
                            let ConversationItem::Assistant(a) = &items[row] else {
                                continue;
                            };
                            if a.tool_calls
                                .get(entry.raw_index)
                                .is_some_and(|c| c.id == entry.provider_call_id)
                            {
                                slots.insert(
                                    (entry.assistant_offset, entry.raw_index),
                                    (row, entry),
                                );
                            }
                        }
                    }
                }
            }
            ConversationItem::ToolResult(result) => {
                let (Some(batch), Some(binding)) = (active, binding_at(i)) else {
                    continue;
                };
                if binding.version != TOOL_RESULT_BINDING_VERSION
                    || binding.batch_id != batch.batch_id
                    || binding.provider_call_id != result.tool_call_id
                {
                    continue;
                }
                let slot = (binding.assistant_offset, binding.raw_index);
                let Some(&(row, entry)) = slots.get(&slot) else {
                    continue;
                };
                if entry.provider_call_id == binding.provider_call_id
                    && entry.display_id.as_deref() == Some(&binding.display_id)
                {
                    slots.remove(&slot);
                    if binding.source == ToolResultSource::Observed {
                        observed.push((row, entry.raw_index, i));
                    }
                }
            }
            _ => {}
        }
    }
    observed
}

fn legacy_observed_calls(items: &[ConversationItem]) -> Vec<(usize, usize, usize)> {
    let mut calls = HashMap::new();
    let mut results = Vec::new();
    let mut ambiguous = false;
    let mut output = Vec::new();
    let flush = |calls: &mut HashMap<&str, (usize, usize)>,
                 results: &mut Vec<(usize, usize, usize)>,
                 ambiguous: &mut bool,
                 output: &mut Vec<_>| {
        if calls.is_empty() && !*ambiguous {
            output.append(results);
        }
        calls.clear();
        results.clear();
        *ambiguous = false;
    };
    let mut saw_result = false;
    for (i, item) in items.iter().enumerate() {
        match item {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => {
                flush(&mut calls, &mut results, &mut ambiguous, &mut output);
                saw_result = false;
            }
            ConversationItem::Assistant(assistant) => {
                if saw_result {
                    flush(&mut calls, &mut results, &mut ambiguous, &mut output);
                    saw_result = false;
                }
                for (j, call) in assistant.tool_calls.iter().enumerate() {
                    if call.id.is_empty() || calls.insert(call.id.as_str(), (i, j)).is_some() {
                        ambiguous = true;
                    }
                }
            }
            ConversationItem::ToolResult(result) => {
                saw_result = true;
                if let Some((i_call, j)) = calls.remove(result.tool_call_id.as_str()) {
                    results.push((i_call, j, i));
                } else {
                    ambiguous = true;
                }
            }
            _ => {}
        }
    }
    flush(&mut calls, &mut results, &mut ambiguous, &mut output);
    output
}

pub(crate) fn is_synthetic_repair(result: &protocol::ToolResultItem) -> bool {
    protocol::is_interrupted_tool_result(&result.content)
        && result.images.is_empty()
        && result.ok.is_none()
        && result.display.is_none()
        && result.outcome.is_none()
        && result.control.is_none()
}

pub(crate) fn upgrade_legacy_observations(
    history: &mut crate::history_items::HistoryItems,
    executor: &str,
    watermark: IdentityWatermark,
) -> ChatResult<Option<IdentityWatermark>> {
    let legacy_observed = legacy_observed_calls(history);
    if legacy_observed.is_empty() {
        return Ok(
            (watermark.history_epoch != 0 || watermark.next_sequence > 1).then_some(watermark),
        );
    }
    let identities = ForkToolHistory {
        legacy_observed,
        is_v4: true,
        ..Default::default()
    }
    .materialize_with_watermark(history, executor, true, watermark, history.budget())?;
    for (row, (batch, binding)) in identities
        .batches
        .into_iter()
        .zip(identities.bindings)
        .enumerate()
    {
        if batch.is_some() || binding.is_some() {
            history.set_identities_at(row, batch, binding)?;
        }
    }
    Ok(identities.watermark)
}

/// Exact parent batch/binding positions projected onto a subagent's copied rows.
#[derive(Default)]
pub struct ForkToolHistory {
    /// Keep a V4 child envelope for source identities or selected legacy proof.
    pub is_v4: bool,
    pub tool_batches: Vec<(usize, ToolBatchRecord)>,
    pub tool_result_bindings: Vec<(usize, ToolResultBinding)>,
    /// Closed, unambiguous legacy observations, used only when the child needs V4.
    pub legacy_observed: Vec<(usize, usize, usize)>,
}

pub(crate) struct ForkIdentities {
    pub watermark: Option<IdentityWatermark>,
    pub batches: Vec<Option<ToolBatchRecord>>,
    pub bindings: Vec<Option<ToolResultBinding>>,
}

impl ForkToolHistory {
    pub(crate) fn materialize(
        self,
        items: &[ConversationItem],
        executor: &str,
        use_v4: bool,
    ) -> ChatResult<ForkIdentities> {
        let watermark = IdentityWatermark::fresh(0);
        self.materialize_with_watermark(items, executor, use_v4, watermark, None)
    }

    fn materialize_with_watermark(
        self,
        items: &[ConversationItem],
        executor: &str,
        use_v4: bool,
        mut watermark: IdentityWatermark,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<ForkIdentities> {
        let mut batches = vec![None; items.len()];
        let mut bindings = vec![None; items.len()];
        let mut coordinates = HashMap::new();
        for (row, mut batch) in self.tool_batches {
            let parent_id = batch.batch_id.clone();
            batch.batch_id = format!("b:{}:{}", watermark.namespace, watermark.next_sequence);
            batch.turn_id = format!("fork:{}:{row}", watermark.namespace);
            batch.executor_id = executor.to_owned();
            batch.history_epoch = watermark.history_epoch;
            for entry in batch.entries.iter_mut().filter(|entry| entry.selected) {
                let sequence = watermark.next_sequence;
                watermark.next_sequence += 1;
                entry.sequence = Some(sequence);
                let display = format_v4_tool_display_id(
                    &watermark.namespace,
                    executor,
                    watermark.history_epoch,
                    sequence,
                );
                entry.display_id = Some(display.clone());
                coordinates.insert(
                    (parent_id.clone(), entry.assistant_offset, entry.raw_index),
                    (batch.batch_id.clone(), display),
                );
            }
            *batches
                .get_mut(row)
                .ok_or_else(|| ChatError::PersistenceFailed("invalid fork batch row".into()))? =
                Some(batch);
        }
        for (row, mut binding) in self.tool_result_bindings {
            let (batch, display) = coordinates
                .get(&(
                    binding.batch_id.clone(),
                    binding.assistant_offset,
                    binding.raw_index,
                ))
                .ok_or_else(|| ChatError::PersistenceFailed("missing fork batch entry".into()))?;
            binding.batch_id = batch.clone();
            binding.display_id = display.clone();
            *bindings
                .get_mut(row)
                .ok_or_else(|| ChatError::PersistenceFailed("invalid fork result row".into()))? =
                Some(binding);
        }
        if use_v4 && !self.legacy_observed.is_empty() {
            let mut groups = std::collections::BTreeMap::<usize, Vec<(usize, usize, usize)>>::new();
            let mut group = None;
            let mut group_by_assistant = HashMap::new();
            let mut last_by_group = HashMap::new();
            for (row, item) in items.iter().enumerate() {
                match item {
                    ConversationItem::Assistant(_) => {
                        let first = *group.get_or_insert(row);
                        group_by_assistant.insert(row, first);
                        last_by_group.insert(first, row);
                    }
                    ConversationItem::User(_)
                    | ConversationItem::ToolResult(_)
                    | ConversationItem::TurnAborted(_) => group = None,
                    _ => {}
                }
            }
            for (row, slot, result) in self.legacy_observed {
                if let Some(first) = group_by_assistant.get(&row) {
                    groups.entry(*first).or_default().push((row, slot, result));
                }
            }
            for (first, observations) in groups {
                let last = last_by_group[&first];
                let request = ToolBatchRequest {
                    mode: ToolBatchMode::Normal,
                    turn_id: format!("fork:{}:{first}", watermark.namespace),
                    executor_id: executor.into(),
                    session_id: executor.into(),
                };
                let (planned, next) = plan_tool_batch(
                    &[],
                    &[],
                    &[],
                    &items[first..=last],
                    &request,
                    watermark.history_epoch,
                    Some(&watermark),
                    None,
                    budget,
                )?;
                let Some((batch, offset)) = planned else {
                    continue;
                };
                let rows = batch_assistant_indices(
                    items,
                    |_| false,
                    first + offset,
                    batch.assistant_count,
                )?;
                // V4 requires a binding on every result in a batch. A valid
                // legacy line may have no room for one. Leave that entire
                // group unbound, retaining the original payload verbatim.
                let mut pending = Vec::with_capacity(observations.len());
                for (row, slot, result) in observations {
                    let offset = rows.binary_search(&row).map_err(|_| {
                        ChatError::PersistenceFailed("invalid legacy fork assistant".into())
                    })?;
                    let entry = batch
                        .entries
                        .iter()
                        .find(|e| e.assistant_offset == offset && e.raw_index == slot && e.selected)
                        .ok_or_else(|| {
                            ChatError::PersistenceFailed("invalid legacy fork slot".into())
                        })?;
                    let Some(ConversationItem::ToolResult(item)) = items.get(result) else {
                        return Err(ChatError::PersistenceFailed(
                            "invalid legacy fork result".into(),
                        ));
                    };
                    pending.push((
                        result,
                        ToolResultBinding {
                            version: TOOL_RESULT_BINDING_VERSION,
                            batch_id: batch.batch_id.clone(),
                            assistant_offset: offset,
                            raw_index: slot,
                            display_id: entry.display_id.clone().unwrap(),
                            provider_call_id: entry.provider_call_id.clone(),
                            source: if is_synthetic_repair(item) {
                                ToolResultSource::Synthetic
                            } else {
                                ToolResultSource::Observed
                            },
                        },
                    ));
                }
                let fits = crate::persist::validate_jsonl_batch_record(&batch).and_then(|()| {
                    pending.iter().try_for_each(|(index, binding)| {
                        crate::persist::jsonl_item_bytes_with_binding(&items[*index], Some(binding))
                            .map(|_| ())
                    })
                });
                match fits {
                    Ok(()) => {}
                    Err(ChatError::OversizedJsonlItem { .. }) => continue,
                    Err(error) => return Err(error),
                }
                for (result, binding) in pending {
                    bindings[result] = Some(binding);
                }
                batches[first + offset] = Some(batch);
                watermark = next;
            }
        }
        validate_history_identities(items, &batches, &bindings)?;
        Ok(ForkIdentities {
            watermark: (self.is_v4 || batches.iter().any(Option::is_some)).then_some(watermark),
            batches,
            bindings,
        })
    }
}

pub(crate) fn is_valid_namespace(namespace: &str) -> bool {
    namespace.len() == 32 && namespace.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn format_v4_tool_display_id(
    namespace: &str,
    executor_id: &str,
    history_epoch: u64,
    sequence: u64,
) -> String {
    format!(
        "tool:v4:{namespace}:{}:{executor_id}:{history_epoch}:{sequence}",
        executor_id.len()
    )
}

fn str_bytes(s: &String, exact: bool) -> usize {
    if exact {
        s.len()
    } else {
        s.capacity()
    }
}

pub(crate) fn tool_batch_heap_bytes(batch: &ToolBatchRecord, exact: bool) -> usize {
    let entries_cap = if exact {
        batch.entries.len()
    } else {
        batch.entries.capacity()
    };
    let mut total = str_bytes(&batch.batch_id, exact)
        .saturating_add(str_bytes(&batch.turn_id, exact))
        .saturating_add(str_bytes(&batch.executor_id, exact))
        .saturating_add(entries_cap.saturating_mul(size_of::<ToolBatchCallEntry>()));
    for entry in &batch.entries {
        total = total
            .saturating_add(str_bytes(&entry.provider_call_id, exact))
            .saturating_add(entry.display_id.as_ref().map_or(0, |s| str_bytes(s, exact)));
    }
    total
}

pub(crate) fn tool_result_binding_heap_bytes(binding: &ToolResultBinding, exact: bool) -> usize {
    str_bytes(&binding.batch_id, exact)
        .saturating_add(str_bytes(&binding.display_id, exact))
        .saturating_add(str_bytes(&binding.provider_call_id, exact))
}

fn fresh_namespace() -> String {
    Uuid::now_v7().simple().to_string()
}

pub(crate) fn validate_watermark(watermark: &IdentityWatermark) -> ChatResult<()> {
    if watermark.version != IDENTITY_WATERMARK_VERSION {
        return Err(ChatError::PersistenceFailed(format!(
            "unsupported identity watermark version {}",
            watermark.version
        )));
    }
    if !is_valid_namespace(&watermark.namespace) {
        return Err(ChatError::PersistenceFailed(
            "invalid identity watermark namespace".into(),
        ));
    }
    Ok(())
}

fn reserve_checked(
    budget: Option<&Arc<ContentBudget>>,
    bytes: usize,
) -> ChatResult<Option<ContentReservation>> {
    budget
        .map(|b| b.try_reserve(0, bytes))
        .transpose()
        .map_err(|_| ChatError::ContentBudgetExceeded)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_tool_batch(
    existing_items: &[ConversationItem],
    existing_batches: &[Option<ToolBatchRecord>],
    existing_bindings: &[Option<ToolResultBinding>],
    response_items: &[ConversationItem],
    request: &ToolBatchRequest,
    history_epoch: u64,
    current_watermark: Option<&IdentityWatermark>,
    session_path: Option<&Path>,
    budget: Option<&Arc<ContentBudget>>,
) -> ChatResult<(Option<(ToolBatchRecord, usize)>, IdentityWatermark)> {
    let assistant_indices: Vec<usize> = response_items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| matches!(item, ConversationItem::Assistant(_)).then_some(idx))
        .collect();
    let Some(&last_assistant_idx) = assistant_indices.last() else {
        let wm = match current_watermark {
            Some(wm) => {
                validate_watermark(wm)?;
                wm.clone()
            }
            None => IdentityWatermark::fresh(history_epoch),
        };
        return Ok((None, wm));
    };

    let first_assistant_idx = assistant_indices[0];
    if response_items[first_assistant_idx..=last_assistant_idx]
        .iter()
        .any(|item| {
            matches!(
                item,
                ConversationItem::User(_) | ConversationItem::ToolResult(_)
            )
        })
    {
        return Err(ChatError::PersistenceFailed(
            "unexpected user or tool_result inside assistant batch".into(),
        ));
    }

    let assistant_count = assistant_indices.len();

    let mut total_calls: usize = 0;
    let mut call_id_bytes: usize = 0;
    for &idx in &assistant_indices {
        if let ConversationItem::Assistant(assistant) = &response_items[idx] {
            total_calls = total_calls
                .checked_add(assistant.tool_calls.len())
                .ok_or(ChatError::ContentBudgetExceeded)?;
            for call in &assistant.tool_calls {
                call_id_bytes = call_id_bytes
                    .checked_add(call.id.len())
                    .ok_or(ChatError::ContentBudgetExceeded)?;
            }
        }
    }

    if total_calls == 0 {
        let wm = match current_watermark {
            Some(wm) => {
                validate_watermark(wm)?;
                wm.clone()
            }
            None => IdentityWatermark::fresh(history_epoch),
        };
        return Ok((None, wm));
    }

    let (projection_ids, _projection_holds) = match (current_watermark, session_path) {
        (None, Some(path)) => {
            ProjectionJournal::open(path)?.collect_existing_ids_bounded(budget)?
        }
        _ => (HashSet::new(), Vec::new()),
    };

    let mut existing_count = existing_items.len();
    let mut existing_str_bytes: usize = 0;
    for item in existing_items {
        if let ConversationItem::Assistant(assistant) = item {
            if let Some(display) = &assistant.display {
                existing_str_bytes = existing_str_bytes
                    .checked_add(display.id.len())
                    .ok_or(ChatError::ContentBudgetExceeded)?;
            }
        }
    }
    for batch in existing_batches.iter().flatten() {
        existing_count = existing_count
            .checked_add(batch.entries.len().saturating_add(1))
            .ok_or(ChatError::ContentBudgetExceeded)?;
        existing_str_bytes = existing_str_bytes
            .checked_add(batch.batch_id.len())
            .ok_or(ChatError::ContentBudgetExceeded)?;
        for entry in &batch.entries {
            if let Some(id) = &entry.display_id {
                existing_str_bytes = existing_str_bytes
                    .checked_add(id.len())
                    .ok_or(ChatError::ContentBudgetExceeded)?;
            }
        }
    }
    for binding in existing_bindings.iter().flatten() {
        existing_count = existing_count
            .checked_add(1)
            .ok_or(ChatError::ContentBudgetExceeded)?;
        existing_str_bytes = existing_str_bytes
            .checked_add(binding.display_id.len())
            .ok_or(ChatError::ContentBudgetExceeded)?;
    }

    let display_id_len = 8usize
        .checked_add(32)
        .and_then(|n| n.checked_add(24))
        .and_then(|n| n.checked_add(request.executor_id.len()))
        .and_then(|n| n.checked_add(48))
        .ok_or(ChatError::ContentBudgetExceeded)?;
    let per_entry_bytes = size_of::<ToolBatchCallEntry>()
        .checked_add(display_id_len)
        .and_then(|n| n.checked_add(64))
        .ok_or(ChatError::ContentBudgetExceeded)?;
    let batch_bytes = total_calls
        .checked_mul(per_entry_bytes)
        .and_then(|n| n.checked_add(call_id_bytes.saturating_mul(2)))
        .and_then(|n| n.checked_add(request.turn_id.len()))
        .and_then(|n| n.checked_add(request.executor_id.len()))
        .and_then(|n| n.checked_add(size_of::<ToolBatchRecord>()))
        .and_then(|n| n.checked_add(256))
        .ok_or(ChatError::ContentBudgetExceeded)?;
    let set_bytes = existing_count
        .checked_mul(size_of::<String>().saturating_add(32))
        .and_then(|n| n.checked_add(existing_str_bytes))
        .and_then(|n| n.checked_add(total_calls.checked_mul(size_of::<&str>().saturating_add(32))?))
        .ok_or(ChatError::ContentBudgetExceeded)?;
    let total_reserve = batch_bytes
        .checked_add(set_bytes)
        .ok_or(ChatError::ContentBudgetExceeded)?;
    let _work_hold = reserve_checked(budget, total_reserve)?;

    let mut existing_ids: HashSet<&str> = HashSet::with_capacity(existing_count);
    let mut existing_batch_ids: HashSet<&str> = HashSet::new();
    for item in existing_items {
        if let ConversationItem::Assistant(assistant) = item {
            if let Some(display) = &assistant.display {
                existing_ids.insert(display.id.as_str());
            }
        }
    }
    for batch in existing_batches.iter().flatten() {
        existing_batch_ids.insert(batch.batch_id.as_str());
        for entry in &batch.entries {
            if let Some(id) = &entry.display_id {
                existing_ids.insert(id.as_str());
            }
        }
    }
    for binding in existing_bindings.iter().flatten() {
        existing_ids.insert(binding.display_id.as_str());
    }

    let (namespace, start_seq) = match current_watermark {
        Some(wm) => {
            validate_watermark(wm)?;
            (wm.namespace.clone(), wm.next_sequence)
        }
        None => {
            let mut chosen = None;
            for _ in 0..8 {
                let candidate = fresh_namespace();
                let tool_prefix = format!("tool:v4:{candidate}:");
                let batch_prefix = format!("b:{candidate}:");
                let collides = projection_ids
                    .iter()
                    .any(|id| id.starts_with(&tool_prefix) || id.starts_with(&batch_prefix))
                    || existing_ids
                        .iter()
                        .any(|id| id.starts_with(&tool_prefix) || id.starts_with(&batch_prefix))
                    || existing_batch_ids
                        .iter()
                        .any(|id| id.starts_with(&batch_prefix));
                if !collides {
                    chosen = Some(candidate);
                    break;
                }
            }
            let ns = chosen.ok_or_else(|| {
                ChatError::PersistenceFailed("failed to allocate unique identity namespace".into())
            })?;
            (ns, 1)
        }
    };

    let batch_id = format!("b:{namespace}:{start_seq}");
    if existing_batch_ids.contains(batch_id.as_str())
        || projection_ids.contains(&batch_id)
        || existing_ids.contains(batch_id.as_str())
    {
        return Err(ChatError::PersistenceFailed(format!(
            "v4 tool batch id collision: {batch_id}"
        )));
    }

    let mut next_seq = start_seq;
    let mut seen_provider_ids = HashSet::with_capacity(total_calls);
    let mut batch_display_ids = HashSet::with_capacity(total_calls);
    let mut entries = Vec::with_capacity(total_calls);

    for (assistant_offset, &item_idx) in assistant_indices.iter().enumerate() {
        let ConversationItem::Assistant(assistant) = &response_items[item_idx] else {
            unreachable!("validated assistant indices");
        };
        for (raw_index, call) in assistant.tool_calls.iter().enumerate() {
            let selected = match request.mode {
                ToolBatchMode::Normal => {
                    call.id.is_empty() || seen_provider_ids.insert(call.id.as_str())
                }
                ToolBatchMode::Truncated => true,
            };
            if selected {
                let seq = next_seq;
                next_seq = seq.checked_add(1).ok_or_else(|| {
                    ChatError::PersistenceFailed("identity sequence exhausted".into())
                })?;
                let display_id =
                    format_v4_tool_display_id(&namespace, &request.executor_id, history_epoch, seq);
                if projection_ids.contains(&display_id)
                    || existing_ids.contains(display_id.as_str())
                    || !batch_display_ids.insert(display_id.clone())
                {
                    return Err(ChatError::PersistenceFailed(format!(
                        "v4 tool display id collision: {display_id}"
                    )));
                }
                entries.push(ToolBatchCallEntry {
                    assistant_offset,
                    raw_index,
                    provider_call_id: call.id.clone(),
                    selected: true,
                    display_id: Some(display_id),
                    sequence: Some(seq),
                });
            } else {
                entries.push(ToolBatchCallEntry {
                    assistant_offset,
                    raw_index,
                    provider_call_id: call.id.clone(),
                    selected: false,
                    display_id: None,
                    sequence: None,
                });
            }
        }
    }

    let record = ToolBatchRecord {
        version: TOOL_BATCH_IDENTITY_VERSION,
        batch_id,
        turn_id: request.turn_id.clone(),
        executor_id: request.executor_id.clone(),
        history_epoch,
        mode: request.mode,
        assistant_count,
        entries,
    };
    let candidate_watermark = IdentityWatermark {
        version: IDENTITY_WATERMARK_VERSION,
        namespace,
        history_epoch,
        next_sequence: next_seq,
    };
    Ok((Some((record, last_assistant_idx)), candidate_watermark))
}

/// Minimal per-item view required to validate V4 tool-batch and tool-result identities.
pub(crate) trait HistoryIdentityItem {
    fn is_user(&self) -> bool;
    fn is_assistant(&self) -> bool;
    fn is_tool_result(&self) -> bool;
    fn assistant_tool_call_count(&self) -> usize;
    fn assistant_tool_call_id(&self, index: usize) -> Option<&str>;
    fn tool_result_call_id(&self) -> Option<&str>;
}

impl HistoryIdentityItem for ConversationItem {
    fn is_user(&self) -> bool {
        matches!(self, Self::User(_))
    }

    fn is_assistant(&self) -> bool {
        matches!(self, Self::Assistant(_))
    }

    fn is_tool_result(&self) -> bool {
        matches!(self, Self::ToolResult(_))
    }

    fn assistant_tool_call_count(&self) -> usize {
        match self {
            Self::Assistant(assistant) => assistant.tool_calls.len(),
            _ => 0,
        }
    }

    fn assistant_tool_call_id(&self, index: usize) -> Option<&str> {
        match self {
            Self::Assistant(assistant) => assistant.tool_calls.get(index).map(|c| c.id.as_str()),
            _ => None,
        }
    }

    fn tool_result_call_id(&self) -> Option<&str> {
        match self {
            Self::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        }
    }
}

/// Compact item projection for V4 identity validation without retaining prose, images, or payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdentityItemProjection {
    User,
    Assistant(Vec<String>),
    ToolResult(String),
    Other,
}

impl IdentityItemProjection {
    pub(crate) fn from_item(item: &ConversationItem) -> Self {
        match item {
            ConversationItem::User(_) => Self::User,
            ConversationItem::Assistant(assistant) => Self::Assistant(
                assistant
                    .tool_calls
                    .iter()
                    .map(|call| call.id.clone())
                    .collect(),
            ),
            ConversationItem::ToolResult(result) => Self::ToolResult(result.tool_call_id.clone()),
            _ => Self::Other,
        }
    }
}

impl HistoryIdentityItem for IdentityItemProjection {
    fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }

    fn is_assistant(&self) -> bool {
        matches!(self, Self::Assistant(_))
    }

    fn is_tool_result(&self) -> bool {
        matches!(self, Self::ToolResult(_))
    }

    fn assistant_tool_call_count(&self) -> usize {
        match self {
            Self::Assistant(ids) => ids.len(),
            _ => 0,
        }
    }

    fn assistant_tool_call_id(&self, index: usize) -> Option<&str> {
        match self {
            Self::Assistant(ids) => ids.get(index).map(String::as_str),
            _ => None,
        }
    }

    fn tool_result_call_id(&self) -> Option<&str> {
        match self {
            Self::ToolResult(id) => Some(id.as_str()),
            _ => None,
        }
    }
}

pub fn batch_assistant_indices<F>(
    items: &[ConversationItem],
    has_batch_at: F,
    end_idx: usize,
    assistant_count: usize,
) -> ChatResult<Vec<usize>>
where
    F: Fn(usize) -> bool,
{
    batch_assistant_indices_with(items, has_batch_at, end_idx, assistant_count)
}

pub(crate) fn batch_assistant_indices_with<T, F>(
    items: &[T],
    has_batch_at: F,
    end_idx: usize,
    assistant_count: usize,
) -> ChatResult<Vec<usize>>
where
    T: HistoryIdentityItem,
    F: Fn(usize) -> bool,
{
    if assistant_count == 0 || !items.get(end_idx).is_some_and(T::is_assistant) {
        return Err(ChatError::PersistenceFailed(
            "invalid tool_batch_identity assistant_count".into(),
        ));
    }
    let mut indices = Vec::with_capacity(assistant_count);
    indices.push(end_idx);
    let mut pos = end_idx;
    while indices.len() < assistant_count && pos > 0 {
        pos -= 1;
        let item = &items[pos];
        if item.is_user() || item.is_tool_result() {
            return Err(ChatError::PersistenceFailed(
                "tool_batch_identity window crosses user or tool_result boundary".into(),
            ));
        }
        if item.is_assistant() {
            if has_batch_at(pos) {
                return Err(ChatError::PersistenceFailed(
                    "overlapping tool_batch_identity in assistant window".into(),
                ));
            }
            indices.push(pos);
        }
    }
    if indices.len() != assistant_count {
        return Err(ChatError::PersistenceFailed(
            "tool_batch_identity preceding items do not contain expected assistants".into(),
        ));
    }
    indices.reverse();
    Ok(indices)
}

pub(crate) fn validate_history_identities(
    items: &[ConversationItem],
    tool_batches: &[Option<ToolBatchRecord>],
    tool_result_bindings: &[Option<ToolResultBinding>],
) -> ChatResult<()> {
    validate_history_identities_with(items, tool_batches, tool_result_bindings)
}

pub(crate) fn validate_history_identities_with<T: HistoryIdentityItem>(
    items: &[T],
    tool_batches: &[Option<ToolBatchRecord>],
    tool_result_bindings: &[Option<ToolResultBinding>],
) -> ChatResult<()> {
    if items.len() != tool_batches.len() || items.len() != tool_result_bindings.len() {
        return Err(ChatError::PersistenceFailed(
            "identity metadata length mismatch".into(),
        ));
    }

    let mut seen_batch_ids = HashSet::new();
    let mut seen_display_ids = HashSet::new();
    let mut batches_by_id: HashMap<&str, (usize, &ToolBatchRecord)> = HashMap::new();

    for (idx, item) in items.iter().enumerate() {
        if tool_batches[idx].is_some() && !item.is_assistant() {
            return Err(ChatError::PersistenceFailed(
                "tool_batch_identity attached to non-assistant item".into(),
            ));
        }
        if tool_result_bindings[idx].is_some() && !item.is_tool_result() {
            return Err(ChatError::PersistenceFailed(
                "acp_identity attached to non-tool_result item".into(),
            ));
        }
    }

    for (idx, maybe_batch) in tool_batches.iter().enumerate() {
        let Some(batch) = maybe_batch.as_ref() else {
            continue;
        };
        if batch.version != TOOL_BATCH_IDENTITY_VERSION {
            return Err(ChatError::PersistenceFailed(format!(
                "unsupported tool_batch_identity version {}",
                batch.version
            )));
        }
        if batch.batch_id.is_empty() || !seen_batch_ids.insert(batch.batch_id.as_str()) {
            return Err(ChatError::PersistenceFailed(
                "duplicate or empty tool_batch_identity batch_id".into(),
            ));
        }
        let window = batch_assistant_indices_with(
            items,
            |pos| pos < idx && tool_batches[pos].is_some(),
            idx,
            batch.assistant_count,
        )?;
        let mut expected_entries = 0usize;
        for &pos in &window {
            expected_entries =
                expected_entries.saturating_add(items[pos].assistant_tool_call_count());
        }
        if expected_entries == 0 || batch.entries.len() != expected_entries {
            return Err(ChatError::PersistenceFailed(
                "tool_batch_identity entry count mismatch".into(),
            ));
        }

        let mut entry_iter = batch.entries.iter();
        let mut seen_provider_ids = HashSet::new();
        for (offset, &pos) in window.iter().enumerate() {
            let mut raw_index = 0usize;
            while let Some(call_id) = items[pos].assistant_tool_call_id(raw_index) {
                let entry = entry_iter.next().ok_or_else(|| {
                    ChatError::PersistenceFailed("missing tool_batch_identity entry".into())
                })?;
                if entry.assistant_offset != offset
                    || entry.raw_index != raw_index
                    || entry.provider_call_id != call_id
                {
                    return Err(ChatError::PersistenceFailed(
                        "tool_batch_identity entry does not match assistant tool call".into(),
                    ));
                }
                let expected_selected = match batch.mode {
                    ToolBatchMode::Normal => {
                        call_id.is_empty() || seen_provider_ids.insert(call_id)
                    }
                    ToolBatchMode::Truncated => true,
                };
                if entry.selected != expected_selected {
                    return Err(ChatError::PersistenceFailed(
                        "tool_batch_identity entry selection violates mode rule".into(),
                    ));
                }
                if entry.selected {
                    let Some(display_id) = entry.display_id.as_deref() else {
                        return Err(ChatError::PersistenceFailed(
                            "selected tool_batch_identity entry missing display_id".into(),
                        ));
                    };
                    if display_id.is_empty() || !seen_display_ids.insert(display_id) {
                        return Err(ChatError::PersistenceFailed(
                            "duplicate or empty tool_batch_identity display_id".into(),
                        ));
                    }
                    if entry.sequence.is_none() {
                        return Err(ChatError::PersistenceFailed(
                            "selected tool_batch_identity entry missing sequence".into(),
                        ));
                    }
                } else if entry.display_id.is_some() || entry.sequence.is_some() {
                    return Err(ChatError::PersistenceFailed(
                        "unselected tool_batch_identity entry must not carry display_id or sequence"
                            .into(),
                    ));
                }
                raw_index += 1;
            }
        }
        batches_by_id.insert(batch.batch_id.as_str(), (idx, batch));
    }

    let mut occupied_slots: HashSet<(&str, usize, usize)> = HashSet::new();
    let mut active_batch: Option<(usize, &ToolBatchRecord)> = None;

    for (idx, item) in items.iter().enumerate() {
        if item.is_user() {
            active_batch = None;
        } else if item.is_assistant() {
            active_batch = tool_batches[idx].as_ref().map(|batch| (idx, batch));
        } else if let Some(result_tool_call_id) = item.tool_result_call_id() {
            match (&active_batch, &tool_result_bindings[idx]) {
                (Some((active_idx, _)), Some(binding)) => {
                    if binding.version != TOOL_RESULT_BINDING_VERSION {
                        return Err(ChatError::PersistenceFailed(format!(
                            "unsupported tool result binding version {}",
                            binding.version
                        )));
                    }
                    let Some(&(batch_idx, batch)) = batches_by_id.get(binding.batch_id.as_str())
                    else {
                        return Err(ChatError::PersistenceFailed(
                            "tool result binding references unknown batch_id".into(),
                        ));
                    };
                    if batch_idx != *active_idx {
                        return Err(ChatError::PersistenceFailed(
                            "tool result binding batch_id does not match enclosing batch".into(),
                        ));
                    }
                    let Some(entry) = batch.entries.iter().find(|e| {
                        e.assistant_offset == binding.assistant_offset
                            && e.raw_index == binding.raw_index
                    }) else {
                        return Err(ChatError::PersistenceFailed(
                            "tool result binding coordinates not found in batch".into(),
                        ));
                    };
                    if !entry.selected
                        || entry.display_id.as_deref() != Some(binding.display_id.as_str())
                        || entry.provider_call_id != binding.provider_call_id
                        || binding.provider_call_id != result_tool_call_id
                    {
                        return Err(ChatError::PersistenceFailed(
                            "tool result binding does not match batch entry or tool_call_id".into(),
                        ));
                    }
                    if !occupied_slots.insert((
                        binding.batch_id.as_str(),
                        binding.assistant_offset,
                        binding.raw_index,
                    )) {
                        return Err(ChatError::PersistenceFailed(
                            "duplicate tool result binding for batch entry".into(),
                        ));
                    }
                }
                (Some(_), None) => {
                    return Err(ChatError::PersistenceFailed(
                        "tool result in v4 batch region is missing acp_identity binding".into(),
                    ));
                }
                (None, Some(_)) => {
                    return Err(ChatError::PersistenceFailed(
                        "acp_identity binding present outside v4 tool batch region".into(),
                    ));
                }
                (None, None) => {}
            }
        }
    }

    Ok(())
}

pub(crate) fn is_leading_envelope_item(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::System(_) | ConversationItem::SessionMeta(_)
    ) || item.is_environment_context()
}

pub(crate) fn sanitize_history_identities(
    items: &[ConversationItem],
    tool_batches: &mut [Option<ToolBatchRecord>],
    tool_result_bindings: &mut [Option<ToolResultBinding>],
) -> ChatResult<()> {
    if items.len() != tool_batches.len() || items.len() != tool_result_bindings.len() {
        return Err(ChatError::PersistenceFailed(
            "identity metadata length mismatch".into(),
        ));
    }
    let mut surviving_batches = HashMap::<String, usize>::new();
    for idx in 0..items.len() {
        if let Some(batch) = tool_batches[idx].as_ref() {
            let valid_window = batch_assistant_indices(
                items,
                |p| p < idx && tool_batches[p].is_some(),
                idx,
                batch.assistant_count,
            )
            .is_ok();
            if valid_window {
                surviving_batches.insert(batch.batch_id.clone(), idx);
            } else {
                tool_batches[idx] = None;
            }
        }
    }
    for idx in 0..items.len() {
        if let Some(binding) = tool_result_bindings[idx].as_ref() {
            let valid_region = surviving_batches
                .get(&binding.batch_id)
                .is_some_and(|&batch_idx| {
                    batch_idx < idx
                        && !items[batch_idx + 1..idx].iter().any(|item| {
                            matches!(
                                item,
                                ConversationItem::User(_) | ConversationItem::Assistant(_)
                            )
                        })
                });
            if !valid_region {
                tool_result_bindings[idx] = None;
            }
        }
    }
    if tool_batches.iter().any(Option::is_some) || tool_result_bindings.iter().any(Option::is_some)
    {
        validate_history_identities(items, tool_batches, tool_result_bindings)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn v4_content_budget_exhaustion_rejects_cleanly() {
        let budget = Arc::new(ContentBudget::new(10, 128));
        let request = ToolBatchRequest {
            mode: ToolBatchMode::Normal,
            turn_id: "t1".into(),
            executor_id: "exec".into(),
            session_id: "sess".into(),
        };
        let items = vec![ConversationItem::assistant(
            "",
            vec![
                protocol::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
                protocol::ToolCall {
                    id: "c2".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            ],
        )];
        let err = plan_tool_batch(
            &[],
            &[],
            &[],
            &items,
            &request,
            0,
            None,
            None,
            Some(&budget),
        )
        .unwrap_err();
        assert!(matches!(err, ChatError::ContentBudgetExceeded), "{err}");
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn v4_multi_assistant_with_interleaved_reasoning_plans_and_validates() {
        let request = ToolBatchRequest {
            mode: ToolBatchMode::Normal,
            turn_id: "t1".into(),
            executor_id: "exec".into(),
            session_id: "sess".into(),
        };
        let response_items = vec![
            ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "".into(),
                        name: "t_empty1".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "t_dup1".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
            ConversationItem::Reasoning(protocol::ReasoningItem {
                scope: protocol::ProviderScope::new(
                    protocol::ApiBackend::ChatCompletions,
                    "test",
                    "m",
                ),
                text: Some("thinking".into()),
                encrypted: None,
                id: None,
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "".into(),
                        name: "t_empty2".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "dup".into(),
                        name: "t_dup2".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
        ];
        let (planned, wm) = plan_tool_batch(
            &[],
            &[],
            &[],
            &response_items,
            &request,
            0,
            None,
            None,
            None,
        )
        .unwrap();
        let (batch, end_idx) = planned.expect("batch");
        assert_eq!(end_idx, 2);
        assert_eq!(batch.assistant_count, 2);
        assert_eq!(batch.entries.len(), 4);
        assert!(batch.entries[0].selected);
        assert!(batch.entries[1].selected);
        assert!(batch.entries[2].selected);
        assert!(!batch.entries[3].selected);
        assert_eq!(wm.next_sequence, 4);

        let mut all_items = vec![ConversationItem::system("sys"), ConversationItem::user("u")];
        all_items.extend(response_items);
        all_items.push(ConversationItem::tool_result("", "r0"));
        all_items.push(ConversationItem::tool_result("dup", "r1"));
        all_items.push(ConversationItem::tool_result("", "r2"));
        let batches = vec![
            None,
            None,
            None,
            None,
            Some(batch.clone()),
            None,
            None,
            None,
        ];
        let bindings = vec![
            None,
            None,
            None,
            None,
            None,
            Some(ToolResultBinding {
                version: TOOL_RESULT_BINDING_VERSION,
                batch_id: batch.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 0,
                display_id: batch.entries[0].display_id.clone().unwrap(),
                provider_call_id: "".into(),
                source: ToolResultSource::Observed,
            }),
            Some(ToolResultBinding {
                version: TOOL_RESULT_BINDING_VERSION,
                batch_id: batch.batch_id.clone(),
                assistant_offset: 0,
                raw_index: 1,
                display_id: batch.entries[1].display_id.clone().unwrap(),
                provider_call_id: "dup".into(),
                source: ToolResultSource::Observed,
            }),
            Some(ToolResultBinding {
                version: TOOL_RESULT_BINDING_VERSION,
                batch_id: batch.batch_id.clone(),
                assistant_offset: 1,
                raw_index: 0,
                display_id: batch.entries[2].display_id.clone().unwrap(),
                provider_call_id: "".into(),
                source: ToolResultSource::Observed,
            }),
        ];
        validate_history_identities(&all_items, &batches, &bindings).unwrap();
    }

    #[test]
    fn v4_heap_bytes_respect_exact_vs_capacity() {
        let mut batch_id = String::with_capacity(256);
        batch_id.push_str("b:1");
        let mut turn_id = String::with_capacity(128);
        turn_id.push_str("t1");
        let mut executor_id = String::with_capacity(64);
        executor_id.push_str("e1");
        let mut provider_call_id = String::with_capacity(512);
        provider_call_id.push_str("c1");
        let mut display_id = String::with_capacity(1024);
        display_id.push_str("d1");

        let mut entries = Vec::with_capacity(4);
        entries.push(ToolBatchCallEntry {
            assistant_offset: 0,
            raw_index: 0,
            provider_call_id,
            selected: true,
            display_id: Some(display_id),
            sequence: Some(1),
        });
        let batch = ToolBatchRecord {
            version: TOOL_BATCH_IDENTITY_VERSION,
            batch_id,
            turn_id,
            executor_id,
            history_epoch: 0,
            mode: ToolBatchMode::Normal,
            assistant_count: 1,
            entries,
        };
        assert_eq!(
            tool_batch_heap_bytes(&batch, true),
            3 + 2 + 2 + size_of::<ToolBatchCallEntry>() + 2 + 2
        );
        assert_eq!(
            tool_batch_heap_bytes(&batch, false),
            256 + 128 + 64 + 4 * size_of::<ToolBatchCallEntry>() + 512 + 1024
        );

        let mut b_batch_id = String::with_capacity(256);
        b_batch_id.push_str("b:1");
        let mut b_display_id = String::with_capacity(1024);
        b_display_id.push_str("d1");
        let mut b_provider_call_id = String::with_capacity(512);
        b_provider_call_id.push_str("c1");
        let binding = ToolResultBinding {
            version: TOOL_RESULT_BINDING_VERSION,
            batch_id: b_batch_id,
            assistant_offset: 0,
            raw_index: 0,
            display_id: b_display_id,
            provider_call_id: b_provider_call_id,
            source: ToolResultSource::Observed,
        };
        assert_eq!(tool_result_binding_heap_bytes(&binding, true), 3 + 2 + 2);
        assert_eq!(
            tool_result_binding_heap_bytes(&binding, false),
            256 + 1024 + 512
        );
    }

    #[test]
    fn v4_plan_tool_batch_with_watermark_skips_projection_scan() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        // Write invalid JSON to .projection; steady-state plan_tool_batch with Some(watermark)
        // must not read .projection at all.
        std::fs::write(crate::projection_path(&session), b"{corrupt\n").unwrap();
        let wm = IdentityWatermark {
            version: IDENTITY_WATERMARK_VERSION,
            namespace: "0123456789abcdef0123456789abcdef".into(),
            history_epoch: 0,
            next_sequence: 5,
        };
        let request = ToolBatchRequest {
            mode: ToolBatchMode::Normal,
            turn_id: "t1".into(),
            executor_id: "exec".into(),
            session_id: "s".into(),
        };
        let response_items = vec![ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        )];
        let (planned, next_wm) = plan_tool_batch(
            &[],
            &[],
            &[],
            &response_items,
            &request,
            0,
            Some(&wm),
            Some(&session),
            None,
        )
        .unwrap();
        let (batch, _) = planned.expect("planned batch");
        assert_eq!(batch.batch_id, "b:0123456789abcdef0123456789abcdef:5");
        assert_eq!(next_wm.next_sequence, 6);

        // When current_watermark is None (initial namespace allocation), .projection IS scanned.
        let err = plan_tool_batch(
            &[],
            &[],
            &[],
            &response_items,
            &request,
            0,
            None,
            Some(&session),
            None,
        )
        .unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn identity_item_projection_matches_full_item_validation() {
        let wm_items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("a".repeat(4096)),
            ConversationItem::assistant(
                "large prose",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "large output"),
        ];
        let batch = ToolBatchRecord {
            version: TOOL_BATCH_IDENTITY_VERSION,
            batch_id: "b:0123456789abcdef0123456789abcdef:1".into(),
            turn_id: "t1".into(),
            executor_id: "e1".into(),
            history_epoch: 0,
            mode: ToolBatchMode::Normal,
            assistant_count: 1,
            entries: vec![ToolBatchCallEntry {
                assistant_offset: 0,
                raw_index: 0,
                provider_call_id: "c1".into(),
                selected: true,
                display_id: Some("tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1".into()),
                sequence: Some(1),
            }],
        };
        let valid_binding = ToolResultBinding {
            version: TOOL_RESULT_BINDING_VERSION,
            batch_id: batch.batch_id.clone(),
            assistant_offset: 0,
            raw_index: 0,
            display_id: "tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1".into(),
            provider_call_id: "c1".into(),
            source: ToolResultSource::Observed,
        };
        let projected: Vec<IdentityItemProjection> = wm_items
            .iter()
            .map(IdentityItemProjection::from_item)
            .collect();
        let batches = vec![None, None, Some(batch), None];
        let valid_bindings = vec![None, None, None, Some(valid_binding.clone())];
        validate_history_identities(&wm_items, &batches, &valid_bindings).unwrap();
        validate_history_identities_with(&projected, &batches, &valid_bindings).unwrap();

        let mut bad_binding = valid_binding;
        bad_binding.provider_call_id = "wrong-call".into();
        let invalid_bindings = vec![None, None, None, Some(bad_binding)];
        assert!(validate_history_identities(&wm_items, &batches, &invalid_bindings).is_err());
        assert!(validate_history_identities_with(&projected, &batches, &invalid_bindings).is_err());
    }
}
