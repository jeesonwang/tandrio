use std::collections::BTreeMap;

use protocol::{AgentMessageKind, ConversationItem, TokenUsage, UsageCompleteness};
use serde::{Deserialize, Serialize};

use crate::persist;

fn missing_cache_history() -> bool {
    true
}

/// A tool-free stop or the measured input of a tool request exceeded the window.
/// Only a matching projection may use this signal after a restart. Never
/// persist a URL, model name, cache key or request body as part of the signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredOverflow {
    projection: [u8; 32],
    prefix: [u8; 32],
    // last_input_tokens can belong to an earlier response if the latest
    // provider returned a total only. Never infer input overflow from it.
    input_tokens: Option<u64>,
}

impl DeferredOverflow {
    pub fn from_sample(
        scope: &protocol::ProviderScope,
        images: bool,
        history_epoch: u64,
        system: &str,
        tools: &[protocol::ToolSpec],
        window: u64,
        usage: &TokenUsage,
    ) -> Option<Self> {
        let total = usage.authoritative_context_total()?;
        if window == 0 || total <= window {
            return None;
        }
        Some(Self {
            projection: Self::projection(scope, images, history_epoch),
            prefix: Self::prefix(system, tools)?,
            input_tokens: usage.measured_input().filter(|&n| n <= total),
        })
    }

    fn prefix(system: &str, tools: &[protocol::ToolSpec]) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        // Hash in place. No copy of the tool schemas or system prompt is held.
        let mut digest = Sha256::new();
        digest.update((system.len() as u64).to_le_bytes());
        digest.update(system.as_bytes());
        serde_json::to_writer(&mut digest, tools).ok()?;
        Some(digest.finalize().into())
    }

    pub(crate) fn matches_prefix(&self, request: &protocol::ConversationRequest) -> bool {
        let system = match request.items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            _ => "",
        };
        Self::prefix(system, &request.tools) == Some(self.prefix)
    }

    fn projection(scope: &protocol::ProviderScope, images: bool, history_epoch: u64) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for field in [scope.backend.as_str(), &scope.provider_id, &scope.model] {
            digest.update((field.len() as u64).to_le_bytes());
            digest.update(field.as_bytes());
        }
        digest.update([u8::from(images)]);
        digest.update(history_epoch.to_le_bytes());
        digest.finalize().into()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenLedger {
    pub authoritative_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_overflow: Option<DeferredOverflow>,
    pub estimate_at_last_response: u64,
    pub estimated_since_model: u64,
    pub last_usage_completeness: UsageCompleteness,
    pub usage_anchor_item_count: u64,
    #[serde(default)]
    pub extension_generation: u64,
    /// Highest notice seq already covered by authoritative usage.
    #[serde(default)]
    pub authoritative_notice_seq: u64,
    #[serde(default)]
    pub last_input_tokens: Option<u64>,
    #[serde(default)]
    pub last_cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_cached_input_tokens: u64,
    #[serde(default = "missing_cache_history")]
    pub cache_counts_incomplete: bool,
    /// Distinguish a real unmeasured sample from a legacy empty ledger.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saw_synthesized_input: bool,
    #[serde(default)]
    pub reported_zero: bool,
}

impl TokenLedger {
    /// Record the usage of a committed sample and update its context baseline.
    /// The provider adapter determines completeness. Do not infer it from zero or missing values.
    pub fn record_usage(
        &mut self,
        usage: &TokenUsage,
        current_estimate: u64,
        current_item_count: u64,
    ) {
        self.update_context_baseline(usage, current_estimate, current_item_count);
        if usage.input_tokens_synthesized {
            self.saw_synthesized_input = true;
            self.last_input_tokens = None;
            self.last_cached_input_tokens = None;
            self.cache_counts_incomplete = true;
        } else if let Some(input_tokens) = usage.measured_input() {
            self.last_input_tokens = Some(input_tokens);
            let cached = usage.cached_input_tokens.filter(|&n| n <= input_tokens);
            self.last_cached_input_tokens = cached;
            self.total_input_tokens = self.total_input_tokens.saturating_add(input_tokens);
            self.total_cached_input_tokens = self
                .total_cached_input_tokens
                .saturating_add(cached.unwrap_or(0));
            self.cache_counts_incomplete |= cached.is_none();
        }
    }

    pub(crate) fn update_context_baseline(
        &mut self,
        usage: &TokenUsage,
        current_estimate: u64,
        current_item_count: u64,
    ) {
        self.deferred_overflow = None;
        self.last_usage_completeness = usage.completeness;
        self.authoritative_total = usage.authoritative_context_total();
        self.reported_zero = usage.completeness == UsageCompleteness::Complete
            && (usage.total_tokens == Some(0)
                || (usage.total_tokens.is_none()
                    && usage.input_tokens == Some(0)
                    && usage.output_tokens == Some(0)));
        self.estimate_at_last_response = current_estimate;
        self.estimated_since_model = 0;
        self.usage_anchor_item_count = current_item_count;
    }

    /// This is a compaction trigger, not a substitute for a fresh estimate
    /// or permission to reuse arbitrary historical image usage.
    pub fn deferred_overflow_tokens(
        &self,
        scope: &protocol::ProviderScope,
        images: bool,
        history_epoch: u64,
        window: u64,
    ) -> Option<u64> {
        let pending = self.deferred_overflow?;
        let total = self.authoritative_total?;
        (window > 0
            && total > window
            && self.last_usage_completeness == UsageCompleteness::Complete
            && pending.projection == DeferredOverflow::projection(scope, images, history_epoch))
        .then_some(total)
    }

    /// Only skip the original summarizer input if the last request's
    /// input alone exceeded the window. Output may include hidden reasoning.
    pub fn deferred_input_exceeds_window(
        &self,
        scope: &protocol::ProviderScope,
        images: bool,
        history_epoch: u64,
        window: u64,
    ) -> bool {
        self.deferred_overflow_tokens(scope, images, history_epoch, window)
            .is_some()
            && self
                .deferred_overflow
                .and_then(|d| d.input_tokens)
                .is_some_and(|n| n > window)
    }

    pub fn effective_input_tokens(&self, full_estimate: u64) -> u64 {
        match self.authoritative_total {
            Some(total) => total.saturating_add(self.estimated_since_model),
            None => full_estimate,
        }
    }

    pub fn invalidate_if_generation_changed(&mut self, generation: u64) {
        if self.extension_generation == generation {
            return;
        }
        self.extension_generation = generation;
        if self.authoritative_total.is_some() {
            self.clear_authoritative();
        }
    }

    /// After compaction, reseed with `new_estimate * total / base`, capped at the previous total.
    pub fn reseed_after_compaction(&mut self, new_estimate: u64, new_item_count: u64) {
        self.deferred_overflow = None;
        if let Some(total) = self.authoritative_total {
            let base = self.estimate_at_last_response;
            let reseeded = if base == 0 {
                new_estimate
            } else {
                (new_estimate as u128 * total as u128 / base as u128) as u64
            };
            self.authoritative_total = Some(reseeded.min(total));
        }
        self.reported_zero = false;
        self.estimate_at_last_response = new_estimate;
        self.estimated_since_model = 0;
        self.usage_anchor_item_count = new_item_count;
    }

    /// Seed a local context estimate from the supplied history.
    pub fn reseeded_for_items(items: &[ConversationItem]) -> Self {
        Self {
            estimate_at_last_response: estimate_model_history(items, &Default::default()),
            usage_anchor_item_count: items.len() as u64,
            ..Self::default()
        }
    }

    /// Re-estimate the retained history and carry forward actual session consumption.
    pub fn for_rewind(&self, items: &[ConversationItem]) -> Self {
        Self {
            total_input_tokens: self.total_input_tokens,
            total_cached_input_tokens: self.total_cached_input_tokens,
            cache_counts_incomplete: self.cache_counts_incomplete,
            saw_synthesized_input: self.saw_synthesized_input,
            ..Self::reseeded_for_items(items)
        }
    }

    /// Start a fresh cache-usage account when copying history into a new session.
    pub fn reset_cache_usage_for_fork(&mut self) {
        self.deferred_overflow = None;
        self.last_input_tokens = None;
        self.last_cached_input_tokens = None;
        self.total_input_tokens = 0;
        self.total_cached_input_tokens = 0;
        self.saw_synthesized_input = false;
        self.cache_counts_incomplete = false;
        self.reported_zero = false;
    }

    pub(crate) fn clear_incomplete_if_no_input_history(&mut self) {
        if !self.saw_synthesized_input
            && self.total_input_tokens == 0
            && self.last_input_tokens.is_none()
        {
            self.cache_counts_incomplete = false;
        }
    }

    pub fn restore_against_items(&mut self, items: &[ConversationItem]) {
        self.restore_against_items_excluding(items, &std::collections::BTreeSet::new());
    }

    /// Rebuild the delta from the tail after `usage_anchor_item_count`.
    /// `excluded_indexes` is the same prompt-index set omitted from model context.
    /// A persisted exclusion has no authoritative total; keep that anchor instead
    /// of treating the missing baseline as damage.
    pub fn restore_against_items_excluding(
        &mut self,
        items: &[ConversationItem],
        excluded_indexes: &std::collections::BTreeSet<u64>,
    ) {
        let Ok(anchor) = usize::try_from(self.usage_anchor_item_count) else {
            self.clear_authoritative();
            return;
        };
        if self.authoritative_total.is_none() {
            return;
        }
        if anchor > items.len() {
            self.clear_authoritative();
            return;
        }
        let omitted = omitted_turn_positions(items, excluded_indexes);
        let tail_has_provider = items[anchor..].iter().enumerate().any(|(offset, item)| {
            !omitted.contains(&(anchor + offset))
                && is_provider_output_item(item)
                && !protocol::RequestBuilder::is_compaction_display_copy(items, anchor + offset)
        });
        if tail_has_provider {
            self.clear_authoritative();
            return;
        }
        self.estimated_since_model =
            delta_outside_exclusion(items, anchor, &omitted, self.authoritative_notice_seq);
    }

    /// A provider total recorded before the excluded turns, and therefore not
    /// covering their text, stays. Only the tail outside the exclusion set is
    /// estimated. Any other baseline is dropped.
    pub fn note_exclusion(
        &mut self,
        items: &[ConversationItem],
        excluded_indexes: &std::collections::BTreeSet<u64>,
        filtered_estimate: u64,
    ) {
        let omitted = omitted_turn_positions(items, excluded_indexes);
        let anchor = usize::try_from(self.usage_anchor_item_count).ok();
        let predates = self.authoritative_total.is_some()
            && anchor.is_some_and(|anchor| {
                anchor <= items.len() && omitted.iter().all(|index| *index >= anchor)
            });
        if let (true, Some(anchor)) = (predates, anchor) {
            self.estimated_since_model =
                delta_outside_exclusion(items, anchor, &omitted, self.authoritative_notice_seq);
            return;
        }
        self.reset_after_exclusion(filtered_estimate, items.len() as u64);
    }

    /// Drop the provider baseline after a turn leaves the model context.
    pub fn reset_after_exclusion(&mut self, estimate: u64, item_count: u64) {
        self.clear_authoritative();
        self.estimate_at_last_response = estimate;
        self.estimated_since_model = 0;
        self.usage_anchor_item_count = item_count;
    }

    pub(crate) fn clear_authoritative(&mut self) {
        self.deferred_overflow = None;
        self.authoritative_total = None;
        self.reported_zero = false;
        self.estimated_since_model = 0;
        self.last_usage_completeness = UsageCompleteness::Missing;
        self.usage_anchor_item_count = 0;
        self.authoritative_notice_seq = 0;
    }
}

pub(crate) fn estimate_model_history(
    items: &[ConversationItem],
    excluded: &std::collections::BTreeSet<u64>,
) -> u64 {
    let visible = protocol::RequestBuilder::selected_indices(items, excluded).map(|i| &items[i]);
    estimate_visible_tokens(visible, "", 0)
}

pub fn estimate_items_tokens_with_extension_context(
    items: &[ConversationItem],
    extension_context: &str,
) -> u64 {
    estimate_visible_tokens(items.iter(), extension_context, 0)
}

pub(crate) fn estimate_visible_tokens<'a>(
    items: impl Iterator<Item = &'a ConversationItem>,
    extension_context: &str,
    saved_bytes: usize,
) -> u64 {
    let mut items = items.peekable();
    let mut bytes = 0;
    if !extension_context.is_empty() {
        if matches!(items.peek(), Some(ConversationItem::System(system)) if !system.content.is_empty())
        {
            bytes += 2;
        }
        bytes += extension_context.len();
    }
    bytes += estimate_items_bytes(items).saturating_sub(saved_bytes);
    bytes.div_ceil(4) as u64
}

pub fn attach_extension_context(items: &mut Vec<ConversationItem>, extension_context: &str) {
    if extension_context.is_empty() {
        return;
    }
    match items.first_mut() {
        Some(ConversationItem::System(system)) => {
            if !system.content.is_empty() {
                system.content.push_str("\n\n");
            }
            system.content.push_str(extension_context);
        }
        _ => items.insert(0, ConversationItem::system(extension_context.to_string())),
    }
}

fn delta_outside_exclusion(
    items: &[ConversationItem],
    anchor: usize,
    omitted: &std::collections::BTreeSet<usize>,
    authoritative_notice_seq: u64,
) -> u64 {
    let mut extra = 0u64;
    for (index, item) in items.iter().enumerate() {
        if omitted.contains(&index) {
            continue;
        }
        let notice_seq = match item {
            ConversationItem::BackgroundTaskNotice(notice) => notice.notice_seq,
            ConversationItem::AgentMessage(msg) => msg.notice_seq,
            _ => continue,
        };
        if notice_seq > authoritative_notice_seq {
            extra = extra.saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
        }
    }
    if anchor > items.len() {
        return extra;
    }
    for (offset, item) in items[anchor..].iter().enumerate() {
        if omitted.contains(&(anchor + offset))
            || protocol::RequestBuilder::is_compaction_display_copy(items, anchor + offset)
        {
            continue;
        }
        if matches!(
            item,
            ConversationItem::BackgroundTaskNotice(_) | ConversationItem::AgentMessage(_)
        ) {
            continue;
        }
        extra = extra.saturating_add(estimate_items_tokens(std::slice::from_ref(item)));
    }
    extra
}

fn omitted_turn_positions(
    items: &[ConversationItem],
    excluded_indexes: &std::collections::BTreeSet<u64>,
) -> std::collections::BTreeSet<usize> {
    let mut omitted = std::collections::BTreeSet::new();
    if excluded_indexes.is_empty() {
        return omitted;
    }
    let mut skipping = false;
    for (index, item) in items.iter().enumerate() {
        if let ConversationItem::User(user) = item {
            skipping = user
                .prompt_index
                .is_some_and(|prompt_index| excluded_indexes.contains(&prompt_index));
            if skipping {
                omitted.insert(index);
            }
            continue;
        }
        if matches!(
            item,
            ConversationItem::System(_)
                | ConversationItem::SessionMeta(_)
                | ConversationItem::Route(_)
        ) {
            continue;
        }
        if skipping {
            omitted.insert(index);
        }
    }
    omitted
}

pub fn estimate_items_tokens(items: &[ConversationItem]) -> u64 {
    estimate_items_bytes(items).div_ceil(4) as u64
}

/// High-density numeric tables in tool results can cost one token per
/// byte. Use this guard only when choosing a retained working tail or
/// pricing its successor request. Do not change ledger or wire accounting.
pub fn dense_tool_bytes(text: &str) -> usize {
    if text.len() >= 1024
        && text.bytes().filter(u8::is_ascii_digit).count() >= text.len().div_ceil(2)
    {
        text.len()
    } else {
        0
    }
}

pub(crate) fn estimate_items_bytes<'a>(
    items: impl IntoIterator<Item = &'a ConversationItem>,
) -> usize {
    let mut bytes = 0usize;
    for item in items {
        match item {
            ConversationItem::System(i) => bytes += i.content.len(),
            ConversationItem::User(i) => bytes += i.content.len() + i.images.len() * 24_000,
            ConversationItem::Assistant(i) => {
                bytes += i.content.len();
                for call in &i.tool_calls {
                    bytes += call.name.len() + call.arguments.len();
                }
            }
            ConversationItem::ToolResult(i) => {
                bytes += i.content.len() + i.images.len() * 24_000;
            }
            ConversationItem::SystemReminder(i) => bytes += i.content.len(),
            ConversationItem::Reasoning(i) => {
                if let Some(raw) = &i.raw {
                    bytes += raw.byte_len();
                } else {
                    bytes += i.text.as_deref().map(str::len).unwrap_or(0);
                    bytes += i.encrypted.as_deref().map(str::len).unwrap_or(0);
                }
            }
            ConversationItem::BackendToolCall(i) => {
                bytes += i.raw.byte_len();
            }
            ConversationItem::SessionMeta(_) | ConversationItem::Route(_) => {}
            ConversationItem::BackgroundTaskNotice(notice) => {
                bytes += protocol::background_task_notice_fragment(notice)
                    .len()
                    .max(notice.summary.len());
            }
            ConversationItem::AgentMessage(msg) => {
                bytes += protocol::agent_message_fragment(msg).len();
            }
            ConversationItem::TurnAborted(aborted) => {
                bytes += protocol::turn_aborted_fragment(aborted).len();
            }
        }
    }
    bytes
}

pub(crate) fn is_provider_output_item(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Assistant(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
    )
}

/// The two committed, model-independent prompt cache lineages of a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheLineage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_prompt_cache_key: Option<String>,
}

impl CacheLineage {
    /// Inherit the source's ordinary lineage and copy its committed shared lineage.
    pub fn for_history_fork(&self, source_id: Option<&str>) -> Self {
        Self {
            inherited_prompt_cache_key: self
                .inherited_prompt_cache_key
                .clone()
                .or_else(|| source_id.map(str::to_owned)),
            task_prompt_cache_key: self.task_prompt_cache_key.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationCut {
    pub branch_id: u64,
    pub user_id: String,
    pub submit_seq: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationBook {
    #[serde(default)]
    pub branch_id: u64,
    #[serde(default)]
    pub cuts: BTreeMap<String, ObservationCut>,
    #[serde(default)]
    pub discarded_tasks: std::collections::BTreeSet<String>,
    pub high_water: u64,
    pub submissions: BTreeMap<String, tools::ObservationBatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) tool_waits: crate::tool_wait::ToolWaits,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_results: BTreeMap<String, protocol::AgentMessageItem>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub result_receipts: BTreeMap<String, protocol::ResultReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observations: Option<ObservationBook>,
    pub schema_version: u32,
    #[serde(default)]
    pub next_prompt_index: u64,
    #[serde(default)]
    pub jsonl_item_count: u64,
    #[serde(default)]
    pub usage: TokenLedger,
    #[serde(default)]
    pub history_epoch: u64,
    #[serde(default)]
    pub notice_seq_high_water: u64,
    #[serde(default)]
    pub notice_receipts: BTreeMap<String, u64>,
    // Ordered task IDs checked against bg_members before use.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub background_task_ids: BTreeMap<String, Vec<String>>,
    // Recompute which lists are recoverable on each load. Existing digests
    // and fresh delivery receipts are never optional.
    #[serde(skip)]
    rebuilt_members: BTreeMap<String, RebuiltMembership>,
    #[serde(flatten)]
    pub cache_lineage: CacheLineage,
}

impl SessionMeta {
    pub fn new(next_prompt_index: u64, jsonl_item_count: u64, usage: TokenLedger) -> Self {
        Self {
            tool_waits: BTreeMap::new(),
            result_receipts: BTreeMap::new(),
            pending_results: BTreeMap::new(),
            observations: None,
            schema_version: persist::META_SCHEMA_VERSION,
            next_prompt_index,
            jsonl_item_count,
            usage,
            history_epoch: 0,
            notice_seq_high_water: 0,
            notice_receipts: BTreeMap::new(),
            background_task_ids: BTreeMap::new(),
            rebuilt_members: BTreeMap::new(),
            cache_lineage: CacheLineage::default(),
        }
    }

    /// A history fork copies display rows, never the source session's mailbox
    /// or task ownership. Mark only copied reports, including the rewind archive.
    /// A compaction may shorten their bodies but preserves message id and seq.
    pub(crate) fn reset_for_history_fork(&mut self, items: &[ConversationItem]) {
        self.tool_waits.clear();
        self.pending_results.clear();
        self.result_receipts.clear();
        self.observations = None;
        self.notice_receipts.clear();
        self.background_task_ids.clear();
        self.rebuilt_members.clear();
        for item in items {
            let seq = match item {
                ConversationItem::AgentMessage(row) => {
                    if row.background_tasks.is_some() {
                        self.notice_receipts
                            .insert(inherited_result_key(&row.message_id), row.notice_seq);
                    }
                    row.notice_seq
                }
                ConversationItem::BackgroundTaskNotice(row) => row.notice_seq,
                _ => continue,
            };
            self.notice_seq_high_water = self.notice_seq_high_water.max(seq);
        }
    }

    pub(crate) fn with_cache_lineage(mut self, cache_lineage: CacheLineage) -> Self {
        self.cache_lineage = cache_lineage;
        self
    }

    pub(crate) fn with_book(mut self, epoch: u64, book: &NoticeBook) -> Self {
        self.result_receipts = book.result_receipts.clone();
        self.pending_results = book.pending_results.clone();
        self.observations = book.observations.clone();
        self.background_task_ids = book.background_task_ids.clone();
        self.rebuilt_members = book.rebuilt_members.clone();
        self.with_notice_state(epoch, book.high_water, book.receipts.clone())
    }

    pub fn with_notice_state(
        mut self,
        history_epoch: u64,
        notice_seq_high_water: u64,
        notice_receipts: BTreeMap<String, u64>,
    ) -> Self {
        self.history_epoch = history_epoch;
        self.notice_seq_high_water = notice_seq_high_water;
        self.notice_receipts = notice_receipts;
        self
    }
}

/// Durable launch identity, independent of provider call-ID reuse.
pub fn background_launch(result: &protocol::ToolResultItem) -> Option<tools::ExecuteDisplay> {
    let meta = tools::parse_executed_tool_metadata(result.display.as_ref())?;
    if meta.origin != tools::ExecutedToolOrigin::Builtin
        || meta.name != "bash"
        || result.ok != Some(true)
    {
        return None;
    }
    let tools::ToolDisplayData::Execute(display) =
        serde_json::from_value(result.display.clone()?).ok()?
    else {
        return None;
    };
    let id = display.task_id.as_ref()?;
    let line = format!("task_id: {id}");
    (!id.is_empty() && result.content.lines().any(|l| l == line)).then_some(display)
}

/// Pre-proof history can establish delivery only from a confirmed builtin
/// with one matching terminal status line. Display hints alone are insufficient.
pub fn legacy_task_exit(result: &protocol::ToolResultItem) -> Option<(String, i32)> {
    let meta = tools::parse_executed_tool_metadata(result.display.as_ref())?;
    if result.ok == Some(false)
        || meta.origin != tools::ExecutedToolOrigin::Builtin
        || !matches!(meta.name.as_str(), "get_task_output" | "kill_task")
    {
        return None;
    }
    let display = result.display.as_ref()?;
    if display.get("task_delivery").is_some() {
        return None;
    }
    let tools::ToolDisplayData::Task(display) = serde_json::from_value(display.clone()).ok()?
    else {
        return None;
    };
    let [task] = display.tasks.as_slice() else {
        return None;
    };
    let code = match task.status {
        tools::ToolDisplayStatus::Completed { exit_code: Some(0) } => 0,
        tools::ToolDisplayStatus::Failed { exit_code: Some(c) } if c != 0 => c,
        _ => return None,
    };
    let status = format!("exit: {code}");
    // Walk only the historical host footer, never search task stdout for an exit.
    let mut footer = result.content.lines().rev().peekable();
    footer.next_if(|line| line.starts_with("output_file: "));
    footer.next_if(|line| line.starts_with("log_availability: "));
    footer.next_if_eq(&"output_drain_incomplete: true");
    let reason = format!("termination_reason: exited ({code})");
    footer.next_if_eq(&reason.as_str());
    (footer.next()? == status).then(|| (task.id.clone(), code))
}

pub fn bg_task_notice_key(delivery_id: &str) -> String {
    format!("bg_task\0{delivery_id}")
}

fn bg_members_prefix(delivery_id: &str) -> String {
    format!("bg_members\0{delivery_id}\0")
}

pub(crate) fn notice_groups(
    batch: &tools::ObservationBatch,
) -> BTreeMap<(&str, u64), Vec<&String>> {
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for proof in &batch.deliveries {
        if let tools::DeliveryProofKind::Notice {
            delivery_id,
            notice_seq,
        } = &proof.kind
        {
            groups
                .entry((delivery_id.as_str(), *notice_seq))
                .or_default()
                .push(&proof.task_id);
        }
    }
    groups
}

/// Keep ordered membership alongside the delivery receipt even after compact
/// removes the row. Length prefixes disambiguate identifiers containing separators.
pub(crate) fn bg_members_key<'a>(
    delivery_id: &str,
    task_ids: impl IntoIterator<Item = &'a String>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for id in task_ids {
        digest.update((id.len() as u64).to_be_bytes());
        digest.update(id.as_bytes());
    }
    format!("{}{:x}", bg_members_prefix(delivery_id), digest.finalize())
}

// Distinct from both the normal dedup key and an acknowledgement to a sender.
fn inherited_result_key(message_id: &str) -> String {
    format!("inherited_result\0{message_id}")
}

impl NoticeBook {
    pub(crate) fn bg_memberships(&self, delivery_id: &str) -> impl Iterator<Item = (&str, u64)> {
        let prefix = bg_members_prefix(delivery_id);
        let start = prefix.len();
        self.receipts
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&prefix))
            // A longer delivery id may itself contain a separator.
            .filter(move |(key, _)| !key[start..].contains('\0'))
            .map(|(key, &seq)| (key.as_str(), seq))
    }

    pub(crate) fn verifies_notice(&self, row: &protocol::BackgroundTaskNoticeItem) -> bool {
        let id = &row.delivery_id;
        let Some(ids) = self.background_task_ids.get(id) else {
            return false;
        };
        let mut proofs = self.bg_memberships(id);
        self.receipts.get(&bg_task_notice_key(id)) == Some(&row.notice_seq)
            && proofs.next().is_some_and(|(_, seq)| seq == row.notice_seq)
            && proofs.next().is_none()
            && ids
                .iter()
                .take(row.entries.len())
                .eq(row.entries.iter().map(|e| &e.task_id))
    }

    // Only repair active receipts. The working tail can be a shorter prefix
    // of the archived batch, so consult the original before the live row.
    pub(crate) fn repair_bg_memberships(
        &mut self,
        archive: &[ConversationItem],
        live: &[ConversationItem],
    ) -> bool {
        let mut changed = false;
        for item in archive.iter().chain(live) {
            let ConversationItem::BackgroundTaskNotice(row) = item else {
                continue;
            };
            let id = &row.delivery_id;
            if row.notice_seq == 0
                || row.entries.is_empty()
                || self.receipts.get(&bg_task_notice_key(id)) != Some(&row.notice_seq)
                || self.rebuilt_members.contains_key(id)
            {
                continue;
            }
            // A new archive can itself be a copy of a shortened live row.
            // Without an independent digest a nonzero remainder is ambiguous.
            let new_digest = self.bg_memberships(id).next().is_none();
            if new_digest && row.remaining_pending != 0 {
                continue;
            }
            let key = bg_members_key(id, row.entries.iter().map(|e| &e.task_id));
            if new_digest {
                self.receipts.insert(key, row.notice_seq);
            } else if self.receipts.get(&key) != Some(&row.notice_seq)
                || self.bg_memberships(id).nth(1).is_some()
            {
                continue;
            }
            // Even a previously persisted list is redundant if this exact
            // ordered batch still exists. A prefix cannot replace that list.
            self.rebuilt_members.insert(
                id.clone(),
                RebuiltMembership {
                    seq: row.notice_seq,
                    new_digest,
                },
            );
            self.background_task_ids
                .entry(id.clone())
                .or_insert_with(|| {
                    changed = true;
                    row.entries.iter().map(|e| e.task_id.clone()).collect()
                });
        }
        changed
    }

    // A rewrite can remove the only complete row after load. Revoke the
    // space-saving flag before writing metadata if it can no longer be rebuilt.
    pub(crate) fn retain_recoverable_members(
        &mut self,
        archive: &[ConversationItem],
        live: &[ConversationItem],
    ) {
        if self.rebuilt_members.is_empty() {
            return;
        }
        let mut recoverable = std::collections::BTreeSet::new();
        for item in archive.iter().chain(live) {
            let ConversationItem::BackgroundTaskNotice(row) = item else {
                continue;
            };
            let id = &row.delivery_id;
            if self.rebuilt_members.get(id).is_some_and(|source| {
                source.seq == row.notice_seq && (!source.new_digest || row.remaining_pending == 0)
            }) && self.background_task_ids.get(id).is_some_and(|ids| {
                ids.iter()
                    .eq(row.entries.iter().map(|entry| &entry.task_id))
            }) {
                recoverable.insert(id.as_str());
            }
        }
        if let Some(book) = &self.observations {
            for batch in book.submissions.values() {
                for ((id, seq), tasks) in notice_groups(batch) {
                    if self
                        .rebuilt_members
                        .get(id)
                        .is_some_and(|source| !source.new_digest && source.seq == seq)
                        && self
                            .background_task_ids
                            .get(id)
                            .is_some_and(|ids| ids.iter().eq(tasks))
                    {
                        recoverable.insert(id);
                    }
                }
            }
        }
        self.rebuilt_members
            .retain(|id, _| recoverable.contains(id.as_str()));
    }

    // Keep the id reserved even after the inherited row leaves the live tail.
    pub(crate) fn inherited_seq(&self, message_id: &str) -> Option<u64> {
        self.receipts
            .get(&inherited_result_key(message_id))
            .copied()
    }

    pub(crate) fn mark_inherited_result(&mut self, row: &protocol::AgentMessageItem) -> bool {
        if row.background_tasks.is_none()
            || row.kind != AgentMessageKind::TurnResult
            || self.inherited_seq(&row.message_id).is_some()
        {
            return false;
        }
        self.high_water = self.high_water.max(row.notice_seq);
        self.receipts
            .insert(inherited_result_key(&row.message_id), row.notice_seq);
        true
    }

    // Earlier versions could repair a copied row as if it were local.
    // Never discard a different receipt just because its id collides.
    pub(crate) fn drop_inherited_claims(&mut self) -> bool {
        let old = (self.pending_results.len(), self.result_receipts.len());
        let inherited =
            |id: &str, seq: u64| self.receipts.get(&inherited_result_key(id)) == Some(&seq);
        self.pending_results
            .retain(|id, row| !inherited(id, row.notice_seq));
        self.result_receipts
            .retain(|id, row| !inherited(id, row.notice_seq));
        old != (self.pending_results.len(), self.result_receipts.len())
    }

    pub(crate) fn is_inherited_result(&self, row: &protocol::AgentMessageItem) -> bool {
        self.inherited_seq(&row.message_id) == Some(row.notice_seq)
    }
}

pub fn agent_message_key(message_id: &str) -> String {
    format!("agent_msg\0{message_id}")
}

pub fn agent_turn_result_key(sender_session_id: &str, turn_id: &str) -> String {
    format!("agent_turn\u{1f}{sender_session_id}\u{1f}{turn_id}")
}

pub(crate) fn agent_message_dedup_key(
    kind: AgentMessageKind,
    message_id: &str,
    sender_session_id: &str,
    turn_id: Option<&str>,
) -> String {
    if kind == AgentMessageKind::TurnResult {
        if let Some(turn_id) = turn_id {
            return agent_turn_result_key(sender_session_id, turn_id);
        }
    }
    agent_message_key(message_id)
}

/// The writer distinguishes an exact receipt from a legacy key requiring row repair.
pub struct ResultInspection {
    /// Historical rows can neither acknowledge nor repair a local delivery.
    pub inherited: bool,
    pub has_key: bool,
    pub confirmed: bool,
    pub budget: Option<std::sync::Arc<protocol::ContentBudget>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RebuiltMembership {
    seq: u64,
    new_digest: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoticeBook {
    rebuilt_members: BTreeMap<String, RebuiltMembership>,
    pub pending_results: BTreeMap<String, protocol::AgentMessageItem>,
    pub result_receipts: BTreeMap<String, protocol::ResultReceipt>,
    pub observations: Option<ObservationBook>,
    pub high_water: u64,
    pub receipts: BTreeMap<String, u64>,
    pub background_task_ids: BTreeMap<String, Vec<String>>,
}

/// Raise the high-water to the JSONL and add missing keys. Keys absent from the
/// JSONL stay, because compact may have summarized those notices. A seq conflict
/// for the same key invalidates the authoritative usage baseline.
pub fn reconcile_notice_book(meta: &SessionMeta, items: &[ConversationItem]) -> (NoticeBook, bool) {
    let (mut book, invalidate) = reconcile_notice_keys(meta, items);
    book.repair_bg_memberships(&[], items);
    (book, invalidate)
}

// Startup may persist prompt-index repairs before loading rewind history.
// Defer reconstructing missing membership until both histories are available.
pub(crate) fn reconcile_notice_keys(
    meta: &SessionMeta,
    items: &[ConversationItem],
) -> (NoticeBook, bool) {
    let mut book = NoticeBook {
        rebuilt_members: BTreeMap::new(),
        result_receipts: meta.result_receipts.clone(),
        pending_results: meta.pending_results.clone(),
        observations: meta.observations.clone(),
        high_water: meta.notice_seq_high_water,
        receipts: meta.notice_receipts.clone(),
        background_task_ids: BTreeMap::new(),
    };
    for (id, ids) in &meta.background_task_ids {
        if let Some(&seq) = book.receipts.get(&bg_task_notice_key(id)) {
            if seq != 0 && book.receipts.get(&bg_members_key(id, ids)) == Some(&seq) {
                book.background_task_ids.insert(id.clone(), ids.clone());
            }
        }
    }
    // Older submissions did not check individual tasks. Only a complete
    // group matching both the original sequence and digest is evidence.
    if let Some(observations) = &meta.observations {
        for batch in observations.submissions.values() {
            for ((id, seq), tasks) in notice_groups(batch) {
                if seq != 0
                    && !book.rebuilt_members.contains_key(id)
                    && book.receipts.get(&bg_task_notice_key(id)) == Some(&seq)
                    && book
                        .receipts
                        .get(&bg_members_key(id, tasks.iter().copied()))
                        == Some(&seq)
                {
                    book.rebuilt_members.insert(
                        id.to_owned(),
                        RebuiltMembership {
                            seq,
                            new_digest: false,
                        },
                    );
                    book.background_task_ids
                        .entry(id.to_owned())
                        .or_insert_with(|| tasks.into_iter().cloned().collect());
                }
            }
        }
    }
    let mut invalidate = false;
    for item in items {
        let (key, notice_seq, legacy) = match item {
            ConversationItem::BackgroundTaskNotice(notice) => (
                bg_task_notice_key(&notice.delivery_id),
                notice.notice_seq,
                book.bg_memberships(&notice.delivery_id).next().is_none(),
            ),
            ConversationItem::AgentMessage(msg) => (
                agent_message_dedup_key(
                    msg.kind,
                    &msg.message_id,
                    &msg.sender_session_id,
                    msg.turn_id.as_deref(),
                ),
                msg.notice_seq,
                false,
            ),
            _ => continue,
        };
        if let Some(existing) = book.receipts.get_mut(&key) {
            if *existing != notice_seq {
                invalidate = true;
                // A fresh retry may have reached JSONL before replacing
                // the legacy delivery-only receipt in the sidecar.
                if legacy && notice_seq > *existing {
                    *existing = notice_seq;
                }
            }
        } else {
            book.receipts.insert(key, notice_seq);
        }
        book.high_water = book.high_water.max(notice_seq);
    }
    (book, invalidate)
}

pub fn meta_path_for(session: &std::path::Path) -> std::path::PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".meta.json");
    session.with_file_name(name)
}

const MAX_META_FILE_BYTES: usize = 16 * 1024 * 1024;

pub fn read_meta(path: &std::path::Path) -> std::io::Result<Option<SessionMeta>> {
    let bytes = match persist::read_regular_bounded(path, MAX_META_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    Ok(Some(meta))
}

pub(crate) fn encoded_meta(meta: &SessionMeta) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
    if bytes.len() > MAX_META_FILE_BYTES && !meta.rebuilt_members.is_empty() {
        // Keep verified members in the writer. Defer only the redundant
        // backfill, including on later observation writes in this session.
        drop(bytes);
        let mut compact = meta.clone();
        for (id, rebuilt) in &meta.rebuilt_members {
            if compact.notice_receipts.get(&bg_task_notice_key(id)) != Some(&rebuilt.seq) {
                continue;
            }
            if let Some(ids) = compact.background_task_ids.remove(id) {
                if rebuilt.new_digest {
                    compact.notice_receipts.remove(&bg_members_key(id, &ids));
                }
            }
        }
        bytes = serde_json::to_vec(&compact).map_err(std::io::Error::other)?;
    }
    if bytes.len() > MAX_META_FILE_BYTES {
        return Err(std::io::Error::other("session meta exceeds size limit"));
    }
    Ok(bytes)
}

pub fn write_meta_file(path: &std::path::Path, meta: &SessionMeta) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = encoded_meta(meta)?;
    persist::write_private_bytes(path, &bytes)
}

/// Preparation may outlive a dropped receiver. Only the serial actor
/// can publish the staged file, never the blocking worker.
pub(crate) struct StagedObservation(std::path::PathBuf);

impl Drop for StagedObservation {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl StagedObservation {
    pub(crate) fn prepare(path: &std::path::Path, meta: &SessionMeta) -> std::io::Result<Self> {
        let tmp = Self(path.with_extension(format!("{}.tmp", uuid::Uuid::now_v7())));
        let bytes = encoded_meta(meta)?;
        persist::write_private_bytes(&tmp.0, &bytes)?;
        Ok(tmp)
    }

    pub(crate) fn publish(self, path: &std::path::Path) -> std::io::Result<()> {
        std::fs::rename(&self.0, path)?;
        persist::sync_parent_dir(path)
    }
}

pub fn write_meta_atomic(path: &std::path::Path, meta: &SessionMeta) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // Calling `with_extension("meta.tmp")` on `s.jsonl.meta.json` would yield `s.jsonl.meta.meta.tmp`.
    // As in persist.rs, append ".tmp" to the file name and rename within the same directory.
    let tmp = {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        path.with_file_name(name)
    };
    let bytes = encoded_meta(meta)?;
    let staged = {
        use std::io::Write;
        let mut file = persist::open_private_create_sync(&tmp)?;
        file.write_all(&bytes)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
    };
    // The temporary inode already has the private mode. Once rename and parent
    // dir sync publish it, report success so callers can commit their state.
    let result = staged
        .and_then(|()| std::fs::rename(&tmp, path))
        .and_then(|()| persist::sync_parent_dir(path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use protocol::ImageRef;

    use super::*;

    #[test]
    fn deferred_overflow_is_only_for_a_matching_still_over_window_sample() {
        let scope = protocol::ProviderScope::new(protocol::ApiBackend::Responses, "test", "m");
        let usage = TokenUsage {
            input_tokens: Some(81_000),
            output_tokens: Some(80),
            cached_input_tokens: Some(75_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        };
        let mut ledger = TokenLedger::default();
        ledger.record_usage(&usage, 30_000, 2);
        let old = serde_json::to_value(&ledger).unwrap();
        assert!(old.get("deferred_overflow").is_none());
        let legacy: TokenLedger = serde_json::from_value(old).unwrap();
        assert!(legacy
            .deferred_overflow_tokens(&scope, false, 7, 56_000)
            .is_none());
        ledger.deferred_overflow =
            DeferredOverflow::from_sample(&scope, false, 7, "sys", &[], 56_000, &usage);
        assert!(ledger.deferred_input_exceeds_window(&scope, false, 7, 56_000));
        assert!(!ledger.deferred_input_exceeds_window(&scope, false, 7, 81_000));
        assert!(!ledger.deferred_input_exceeds_window(&scope, true, 7, 56_000));
        let synthesized = TokenUsage {
            input_tokens_synthesized: true,
            ..usage.clone()
        };
        let mut synthetic = ledger.clone();
        synthetic.deferred_overflow =
            DeferredOverflow::from_sample(&scope, false, 7, "sys", &[], 56_000, &synthesized);
        assert!(!synthetic.deferred_input_exceeds_window(&scope, false, 7, 56_000));
        let total_only = TokenUsage {
            total_tokens: Some(81_080),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        };
        let mut stale = ledger.clone();
        stale.record_usage(&total_only, 30_000, 2);
        stale.deferred_overflow =
            DeferredOverflow::from_sample(&scope, false, 7, "sys", &[], 56_000, &total_only);
        assert_eq!(stale.last_input_tokens, Some(81_000));
        assert!(!stale.deferred_input_exceeds_window(&scope, false, 7, 56_000));
        let copy: TokenLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert_eq!(
            copy.deferred_overflow_tokens(&scope, false, 7, 56_000),
            Some(81_080)
        );
        assert_eq!(
            copy.deferred_overflow_tokens(&scope, false, 7, 81_080),
            None
        );
        assert_eq!(copy.deferred_overflow_tokens(&scope, true, 7, 56_000), None);
        assert_eq!(
            copy.deferred_overflow_tokens(&scope, false, 8, 56_000),
            None
        );
        let other = protocol::ProviderScope::new(protocol::ApiBackend::Responses, "test", "new");
        assert_eq!(
            copy.deferred_overflow_tokens(&other, false, 7, 56_000),
            None
        );
        let other =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "m");
        assert_eq!(
            copy.deferred_overflow_tokens(&other, false, 7, 56_000),
            None
        );
        assert_eq!(copy.for_rewind(&[]).deferred_overflow, None);
        let mut compacted = copy.clone();
        compacted.reseed_after_compaction(29_000, 2);
        assert_eq!(compacted.deferred_overflow, None);
        let mut fork = copy.clone();
        fork.reset_cache_usage_for_fork();
        assert_eq!(fork.deferred_overflow, None);
        let mut changed = copy.clone();
        changed.invalidate_if_generation_changed(9);
        assert_eq!(changed.deferred_overflow, None);
        let mut replaced = copy.clone();
        replaced.record_usage(&usage, 30_000, 3);
        assert_eq!(replaced.deferred_overflow, None);
        let mut restored = copy;
        restored.restore_against_items(&[ConversationItem::user("shorter")]);
        assert_eq!(restored.deferred_overflow, None);
    }

    #[test]
    fn cache_ledger_ignores_synthesized_messages_input_across_restore() {
        let mut ledger = TokenLedger::default();
        let mut usage = TokenUsage {
            input_tokens: Some(10),
            cached_input_tokens: Some(5),
            completeness: UsageCompleteness::Partial,
            ..Default::default()
        };
        ledger.record_usage(&usage, 42, 1);
        usage.input_tokens_synthesized = true;
        usage.input_tokens = Some(5);
        let restored: TokenUsage =
            serde_json::from_value(serde_json::to_value(&usage).unwrap()).unwrap();
        assert_eq!(restored.measured_input(), None);
        let mut only = TokenLedger::default();
        only.record_usage(&restored, 45, 2);
        let mut only: TokenLedger =
            serde_json::from_value(serde_json::to_value(only).unwrap()).unwrap();
        only.clear_incomplete_if_no_input_history();
        assert!(only.cache_counts_incomplete);
        let mut rewind = only.for_rewind(&[]);
        rewind.clear_incomplete_if_no_input_history();
        assert!(rewind.cache_counts_incomplete);
        rewind.reset_cache_usage_for_fork();
        assert!(!rewind.saw_synthesized_input && !rewind.cache_counts_incomplete);
        ledger.record_usage(&restored, 45, 2);
        assert_eq!(ledger.last_input_tokens, None);
        assert_eq!(ledger.last_cached_input_tokens, None);
        assert_eq!(
            (ledger.total_input_tokens, ledger.total_cached_input_tokens),
            (10, 5)
        );
        assert!(ledger.cache_counts_incomplete);
        assert_eq!(ledger.usage_anchor_item_count, 2);
        let restored: TokenLedger =
            serde_json::from_value(serde_json::to_value(ledger).unwrap()).unwrap();
        assert!(restored.cache_counts_incomplete);
        assert_eq!(restored.total_input_tokens, 10);
    }

    #[test]
    fn pc_usage_ledger_input_presence_and_saturation() {
        let mut ledger = TokenLedger::default();
        let partial = |input_tokens, cached_input_tokens| TokenUsage {
            input_tokens,
            cached_input_tokens,
            completeness: UsageCompleteness::Partial,
            ..Default::default()
        };
        let stats = |ledger: &TokenLedger| serde_json::to_value(ledger).unwrap();

        ledger.record_usage(&partial(Some(u64::MAX - 1), Some(u64::MAX - 2)), 1, 2);
        ledger.record_usage(&partial(Some(4), Some(4)), 2, 3);
        let mut invalid = TokenLedger::default();
        invalid.record_usage(&partial(Some(3), Some(4)), 2, 3);
        assert_eq!(invalid.last_cached_input_tokens, None);
        assert_eq!(invalid.total_cached_input_tokens, 0);
        assert!(invalid.cache_counts_incomplete);
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(stats(&ledger)["total_input_tokens"], u64::MAX);
        assert_eq!(stats(&ledger)["total_cached_input_tokens"], u64::MAX);

        ledger.record_usage(&partial(Some(3), None), 2, 3);
        assert!(stats(&ledger)["last_cached_input_tokens"].is_null());
        ledger.record_usage(&partial(Some(3), Some(0)), 2, 3);
        assert_eq!(stats(&ledger)["last_cached_input_tokens"], 0);

        ledger.record_usage(&partial(None, Some(42)), 5, 6);
        ledger.record_usage(&TokenUsage::default(), 6, 7);
        assert_eq!(stats(&ledger)["last_input_tokens"], 3);
        assert_eq!(stats(&ledger)["last_cached_input_tokens"], 0);
        assert_eq!(ledger.estimate_at_last_response, 6);
        assert_eq!(ledger.usage_anchor_item_count, 7);

        let mut mixed = TokenLedger::default();
        assert!(!mixed.cache_counts_incomplete);
        mixed.record_usage(&partial(Some(10), Some(0)), 1, 2);
        assert!(!mixed.cache_counts_incomplete);
        mixed.record_usage(&partial(Some(20), None), 2, 3);
        assert!(mixed.cache_counts_incomplete);
        assert_eq!(mixed.total_input_tokens, 30);

        let rewound = mixed.for_rewind(&[ConversationItem::user("keep")]);
        assert!(rewound.cache_counts_incomplete);
        assert_eq!(rewound.total_input_tokens, 30);
        let mut forked = mixed.clone();
        forked.reset_cache_usage_for_fork();
        assert!(!forked.cache_counts_incomplete);
        assert_eq!(forked.total_input_tokens, 0);

        let old_empty: TokenLedger = serde_json::from_str(
            r#"{"authoritative_total":null,"estimate_at_last_response":0,"estimated_since_model":0,"last_usage_completeness":"missing","usage_anchor_item_count":0}"#,
        )
        .unwrap();
        assert!(old_empty.cache_counts_incomplete);
        let mut old_empty_loaded = old_empty;
        old_empty_loaded.clear_incomplete_if_no_input_history();
        assert!(!old_empty_loaded.cache_counts_incomplete);

        let old_with_input: TokenLedger = serde_json::from_str(
            r#"{"authoritative_total":null,"estimate_at_last_response":0,"estimated_since_model":0,"last_usage_completeness":"partial","usage_anchor_item_count":0,"total_input_tokens":10}"#,
        )
        .unwrap();
        assert!(old_with_input.cache_counts_incomplete);
        let mut old_with_input_loaded = old_with_input;
        old_with_input_loaded.clear_incomplete_if_no_input_history();
        assert!(old_with_input_loaded.cache_counts_incomplete);
    }

    #[test]
    fn reported_zero_is_not_a_default_ledger() {
        let mut l = TokenLedger::default();
        assert!(!l.reported_zero);
        l.record_usage(
            &TokenUsage {
                total_tokens: Some(0),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            0,
            0,
        );
        assert!(l.reported_zero);
        assert_eq!(l.authoritative_total, None);
        assert_eq!(l.effective_input_tokens(12), 12);
        l.clear_authoritative();
        assert!(!l.reported_zero);

        l.record_usage(
            &TokenUsage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                completeness: UsageCompleteness::Missing,
                ..Default::default()
            },
            0,
            0,
        );
        assert!(!l.reported_zero);

        l.record_usage(
            &TokenUsage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            0,
            0,
        );
        assert!(l.reported_zero);
        l.reseed_after_compaction(0, 0);
        assert!(!l.reported_zero);

        l.record_usage(
            &TokenUsage {
                total_tokens: Some(0),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            0,
            0,
        );
        assert!(l.reported_zero);
        l.reset_cache_usage_for_fork();
        assert!(!l.reported_zero);
    }

    #[test]
    fn record_usage_resets_delta_and_sets_authoritative() {
        let mut ledger = TokenLedger::default();
        ledger.estimated_since_model = 500;
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(10_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            9_000,
            12,
        );
        assert_eq!(ledger.authoritative_total, Some(10_000));
        assert_eq!(ledger.estimated_since_model, 0);
        assert_eq!(ledger.estimate_at_last_response, 9_000);
        assert_eq!(ledger.last_usage_completeness, UsageCompleteness::Complete);
        assert_eq!(ledger.usage_anchor_item_count, 12);
    }

    #[test]
    fn missing_usage_keeps_pure_estimation() {
        let ledger = TokenLedger::default();
        assert_eq!(ledger.effective_input_tokens(1_234), 1_234);
    }

    #[test]
    fn effective_total_is_authoritative_plus_delta() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            100,
            2,
        );
        ledger.estimated_since_model = 30;
        assert_eq!(ledger.effective_input_tokens(999_999), 150); // 120 + 30
    }

    #[test]
    fn reseed_after_compaction_uses_ratio_capped_at_pre_total() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(10_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            5_000,
            8,
        );
        ledger.reseed_after_compaction(1_000, 3); // ratio 0.2 -> 2_000
        assert_eq!(ledger.authoritative_total, Some(2_000));
        assert_eq!(ledger.estimate_at_last_response, 1_000);
        assert_eq!(ledger.estimated_since_model, 0);
    }

    #[test]
    fn partial_usage_clears_authoritative_and_uses_full_estimate() {
        let mut ledger = TokenLedger::default();
        ledger.authoritative_total = Some(999);
        ledger.record_usage(
            &TokenUsage {
                input_tokens: Some(10),
                completeness: UsageCompleteness::Partial,
                ..Default::default()
            },
            8,
            3,
        );
        assert_eq!(ledger.last_usage_completeness, UsageCompleteness::Partial);
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(123), 123);
    }

    #[test]
    fn stale_sidecar_rebuilds_delta_from_jsonl_anchor() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(1_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            800,
            2,
        );
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u"),
            ConversationItem::tool_result("c", "x".repeat(400)),
        ];
        ledger.restore_against_items(&items);
        assert_eq!(ledger.authoritative_total, Some(1_000));
        assert!(ledger.estimated_since_model >= 100);
    }

    #[test]
    fn stale_sidecar_across_provider_response_clears_authoritative() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(1_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            800,
            2,
        );
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u"),
            ConversationItem::assistant("new", vec![]),
        ];
        ledger.restore_against_items(&items);
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(321), 321);
    }

    #[test]
    fn invalid_anchor_falls_back_to_full_estimate() {
        let mut ledger = TokenLedger::default();
        ledger.authoritative_total = Some(9_999);
        ledger.usage_anchor_item_count = 8;
        ledger.restore_against_items(&[ConversationItem::user("only")]);
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(50), 50);
    }

    #[test]
    fn missing_usage_after_complete_response_clears_old_authoritative_baseline() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(1_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            800,
            2,
        );
        ledger.record_usage(&TokenUsage::default(), 900, 3);
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(900), 900);
    }

    #[test]
    fn compact_reseed_keeps_scaled_complete_baseline() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(10_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            5_000,
            8,
        );
        ledger.reseed_after_compaction(1_000, 3);
        assert_eq!(ledger.authoritative_total, Some(2_000));
    }

    #[test]
    fn reseeded_for_items_clears_authoritative_baseline() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(10_000),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            5_000,
            4,
        );
        let items = vec![ConversationItem::user("keep")];
        let rewound = TokenLedger::reseeded_for_items(&items);
        assert_eq!(rewound.authoritative_total, None);
        assert_eq!(rewound.last_usage_completeness, UsageCompleteness::Missing);
        assert_eq!(rewound.usage_anchor_item_count, 1);
        assert_eq!(ledger.authoritative_total, Some(10_000));
    }

    #[test]
    fn generation_change_falls_back_to_full_estimate() {
        let mut ledger = TokenLedger::default();
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(100),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            80,
            2,
        );
        assert_eq!(ledger.effective_input_tokens(999), 100);
        ledger.invalidate_if_generation_changed(7);
        assert_eq!(ledger.authoritative_total, None);
        assert_eq!(ledger.effective_input_tokens(500), 500);
        ledger.record_usage(
            &TokenUsage {
                total_tokens: Some(100),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            80,
            2,
        );
        ledger.invalidate_if_generation_changed(7);
        assert_eq!(ledger.authoritative_total, Some(100));
        assert_eq!(ledger.effective_input_tokens(999), 100);
    }

    #[test]
    fn session_meta_new_writes_schema_version_constant() {
        let meta = SessionMeta::new(3, 7, TokenLedger::default());
        assert_eq!(meta.schema_version, persist::META_SCHEMA_VERSION);
        assert_ne!(meta.schema_version, 0);
        let encoded = serde_json::to_string(&meta).unwrap();
        assert!(encoded.contains("\"schema_version\":2"));
        assert!(!encoded.contains("\"schema_version\":0"));
    }

    #[test]
    fn user_and_tool_result_images_add_6000_tokens_each() {
        let text_only = vec![
            ConversationItem::user("hi"),
            ConversationItem::tool_result("call", "out"),
        ];
        let mut with_images = text_only.clone();
        match &mut with_images[0] {
            ConversationItem::User(user) => {
                user.images
                    .push(ImageRef::remote("https://example.com/u.png").unwrap());
            }
            other => panic!("{other:?}"),
        }
        match &mut with_images[1] {
            ConversationItem::ToolResult(tool) => {
                tool.images.push(ImageRef::path("/tmp/t.png"));
            }
            other => panic!("{other:?}"),
        }
        let delta = estimate_items_tokens(&with_images) - estimate_items_tokens(&text_only);
        assert_eq!(delta, 2 * 6_000);
        let tail_delta =
            estimate_items_tokens(&with_images[1..]) - estimate_items_tokens(&text_only[1..]);
        assert_eq!(tail_delta, 6_000);
    }

    #[test]
    fn session_meta_rejects_missing_schema_version() {
        let raw = r#"{"next_prompt_index":1,"jsonl_item_count":2}"#;
        assert!(serde_json::from_str::<SessionMeta>(raw).is_err());
    }
}
