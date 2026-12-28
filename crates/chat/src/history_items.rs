//! Actual in-process history allocations. Claims follow positions and moves,
//! never payload equality. Public readers retain these actual allocations.
use crate::native_append::{NativeHistoryOwner, NativeOccurrenceProof};
use crate::readonly_results::RequestProjection;
use crate::{ChatError, ChatResult};
use protocol::{ContentBudget, ContentReservation, ConversationItem};
use std::{mem::size_of, ops::Deref, sync::Arc};

/// Evidence captured from the same bytes used to render a live user attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedFileRead {
    pub evidence: tools::FileReadEvidence,
    pub committed_digest: Option<[u8; 32]>,
}

pub struct SteerReads {
    reads: Vec<AttachedFileRead>,
    _claim: Option<ContentReservation>,
}

impl SteerReads {
    pub(crate) fn new(
        reads: Vec<AttachedFileRead>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Arc<Self>> {
        let bytes = reads.iter().fold(
            reads
                .capacity()
                .saturating_mul(size_of::<AttachedFileRead>())
                .saturating_add(size_of::<Self>() + 2 * size_of::<usize>()),
            |bytes, read| bytes.saturating_add(read.evidence.key().heap_bytes()),
        );
        let claim = budget
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        Ok(Arc::new(Self {
            reads,
            _claim: claim,
        }))
    }

    pub fn as_slice(&self) -> &[AttachedFileRead] {
        &self.reads
    }
}

impl std::fmt::Debug for SteerReads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// Process-local provenance owned by a single successfully persisted history slot.
#[derive(Clone, Debug)]
pub enum LiveRequestRow {
    /// Shared by clones of this exact persisted row. Admission occurs once,
    /// when the row first reaches a successfully submitted model request.
    ObservedTool(Arc<std::sync::atomic::AtomicBool>),
    /// Request-only projection of an observed read. The earlier row contains
    /// its verified text. The persisted slot always stays an ObservedTool.
    RepeatedRead {
        submitted: Arc<std::sync::atomic::AtomicBool>,
        source_row: usize,
    },
    Steer(Arc<SteerReads>),
}

struct SlotOwner {
    live_row: Option<LiveRequestRow>,
    // Item payload is dropped by HistoryItems before its claim.
    _content: Option<ContentReservation>,
    proof: Option<NativeOccurrenceProof>,
    tool_batch: Option<crate::ToolBatchRecord>,
    tool_result_binding: Option<crate::ToolResultBinding>,
}

impl SlotOwner {
    fn same_tool_identity(&self, retained: &Self) -> bool {
        match (&self.tool_batch, &retained.tool_batch) {
            (Some(a), Some(b)) => a.same_occurrence(b),
            (None, None) => match (&self.tool_result_binding, &retained.tool_result_binding) {
                (Some(a), Some(b)) => a.same_occurrence(b),
                (None, None) => true,
                _ => false,
            },
            _ => false,
        }
    }
}

pub(crate) struct HistoryItems {
    items: Vec<ConversationItem>,
    owners: Vec<SlotOwner>,
    capacity: Option<ContentReservation>,
    growth: Option<ContentReservation>,
    legacy_capacity: bool,
    budget: Option<Arc<ContentBudget>>,
}

pub(crate) struct ClonePermit {
    content: Option<ContentReservation>,
    mutable: bool,
}

pub(crate) struct PreparedItem {
    item: ConversationItem,
    owner: SlotOwner,
    // Still unconsumed source credit. Failure returns it to this exact source;
    // only successful installation merges it into actual history escrow.
    growth: Option<ContentReservation>,
}

pub(crate) enum SystemPromptSwap {
    Replaced(Box<PreparedItem>),
    Inserted,
}
impl PreparedItem {
    pub(crate) fn item(&self) -> &ConversationItem {
        &self.item
    }

    pub(crate) fn tool_result_binding(&self) -> Option<&crate::ToolResultBinding> {
        self.owner.tool_result_binding.as_ref()
    }
}

impl<'a> IntoIterator for &'a HistoryItems {
    type Item = &'a ConversationItem;
    type IntoIter = std::slice::Iter<'a, ConversationItem>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}
impl Deref for HistoryItems {
    type Target = [ConversationItem];
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl HistoryItems {
    pub(crate) fn unbudgeted(items: Vec<ConversationItem>) -> Self {
        let owners = (0..items.len())
            .map(|_| SlotOwner {
                _content: None,
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: None,
            })
            .collect();
        Self {
            items,
            owners,
            capacity: None,
            growth: None,
            legacy_capacity: true,
            budget: None,
        }
    }
    pub(crate) fn budget(&self) -> Option<&Arc<ContentBudget>> {
        self.budget.as_ref()
    }
    pub(crate) fn mark_last_live_row(&mut self, row: LiveRequestRow) {
        if let Some(owner) = self.owners.last_mut() {
            owner.live_row = Some(row);
        }
    }

    /// Compaction builds fresh payloads. Preserve a live mark only when the
    /// complete row occurs exactly once on both sides and its binding survived.
    pub(crate) fn restore_compact_live_rows(&mut self, source: &Self) {
        for (dest, item) in self.items.iter().enumerate() {
            if !matches!(item, ConversationItem::User(user) if user.interjection)
                && !matches!(item, ConversationItem::ToolResult(result) if result.display.as_ref().is_some_and(|display| display.get("file_read_evidence").is_some()))
            {
                continue;
            }
            let mut matches = source
                .items
                .iter()
                .enumerate()
                .filter(|(_, row)| *row == item);
            let Some((index, _)) = matches.next() else {
                continue;
            };
            let owner = &source.owners[index];
            if owner.live_row.is_some()
                && matches.next().is_none()
                && owner.same_tool_identity(&self.owners[dest])
                && self.items.iter().filter(|row| *row == item).take(2).count() == 1
            {
                self.owners[dest].live_row = owner.live_row.clone();
            }
        }
    }

    pub(crate) fn live_row(&self, index: usize) -> Option<LiveRequestRow> {
        self.owners.get(index)?.live_row.clone()
    }

    pub(crate) fn tool_batch(&self, index: usize) -> Option<&crate::ToolBatchRecord> {
        self.owners.get(index)?.tool_batch.as_ref()
    }
    pub(crate) fn tool_result_binding(&self, index: usize) -> Option<&crate::ToolResultBinding> {
        self.owners.get(index)?.tool_result_binding.as_ref()
    }
    pub(crate) fn tool_batches_vec(&self) -> Vec<Option<crate::ToolBatchRecord>> {
        self.owners
            .iter()
            .map(|owner| owner.tool_batch.clone())
            .collect()
    }
    pub(crate) fn tool_result_bindings_vec(&self) -> Vec<Option<crate::ToolResultBinding>> {
        self.owners
            .iter()
            .map(|owner| owner.tool_result_binding.clone())
            .collect()
    }
    pub(crate) fn has_v4_metadata(&self) -> bool {
        self.owners
            .iter()
            .any(|owner| owner.tool_batch.is_some() || owner.tool_result_binding.is_some())
    }
    pub(crate) fn set_identities_at(
        &mut self,
        index: usize,
        tool_batch: Option<crate::ToolBatchRecord>,
        tool_result_binding: Option<crate::ToolResultBinding>,
    ) -> ChatResult<()> {
        let Some(owner) = self.owners.get_mut(index) else {
            return Err(ChatError::PersistenceFailed(
                "identity index out of bounds".into(),
            ));
        };
        let extra = slot_heap_bytes(
            &self.items[index],
            tool_batch.as_ref(),
            tool_result_binding.as_ref(),
            false,
        )
        .saturating_sub(slot_heap_bytes(
            &self.items[index],
            owner.tool_batch.as_ref(),
            owner.tool_result_binding.as_ref(),
            false,
        ));
        if extra > 0 {
            if let Some(mut extra_hold) = reserve(self.budget.as_ref(), 0, extra)? {
                match &mut owner._content {
                    Some(content) => content
                        .merge_owned(&mut extra_hold)
                        .map_err(|_| ChatError::ContentBudgetExceeded)?,
                    None => owner._content = Some(extra_hold),
                }
            }
        }
        owner.tool_batch = tool_batch;
        owner.tool_result_binding = tool_result_binding;
        Ok(())
    }
    // None/TUI compatibility does not retroactively fund old allocations. All
    // later independent copies still use this exact native ledger. Real ACP
    // actors are seeded at creation and never take this legacy branch.
    pub(crate) fn attach_native_budget(&mut self, budget: &Arc<ContentBudget>) -> ChatResult<()> {
        if let Some(current) = &self.budget {
            if !Arc::ptr_eq(current, budget) {
                return Err(ChatError::ContentBudgetExceeded);
            }
        } else {
            self.budget = Some(budget.clone());
        }
        Ok(())
    }
    pub(crate) fn funded_capacity(&self) -> bool {
        !self.legacy_capacity
    }
    pub(crate) fn supply_growth(&mut self, mut content: ContentReservation) -> ChatResult<()> {
        if let Some(budget) = self.budget() {
            if !content.belongs_to(budget) {
                return Err(ChatError::ContentBudgetExceeded);
            }
        }
        match &mut self.growth {
            Some(growth) => growth
                .merge_owned(&mut content)
                .map_err(|_| ChatError::ContentBudgetExceeded)?,
            None => self.growth = Some(content),
        }
        Ok(())
    }
    pub(crate) fn adopt(
        items: Vec<ConversationItem>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Self> {
        Self::adopt_inner(items, Vec::new(), Vec::new(), budget, false)
    }
    pub(crate) fn adopt_stamped(
        items: Vec<ConversationItem>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Self> {
        Self::adopt_inner(items, Vec::new(), Vec::new(), budget, true)
    }
    pub(crate) fn adopt_with_identities(
        items: Vec<ConversationItem>,
        tool_batches: Vec<Option<crate::ToolBatchRecord>>,
        tool_result_bindings: Vec<Option<crate::ToolResultBinding>>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Self> {
        Self::adopt_inner(items, tool_batches, tool_result_bindings, budget, false)
    }
    pub(crate) fn adopt_stamped_with_batch(
        items: Vec<ConversationItem>,
        batch: Option<(crate::ToolBatchRecord, usize)>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Self> {
        let mut tool_batches = vec![None; items.len()];
        if let Some((record, idx)) = batch {
            if idx >= tool_batches.len() {
                return Err(ChatError::PersistenceFailed(
                    "tool_batch index out of bounds".into(),
                ));
            }
            tool_batches[idx] = Some(record);
        }
        Self::adopt_inner(items, tool_batches, Vec::new(), budget, true)
    }
    fn adopt_inner(
        mut source: Vec<ConversationItem>,
        mut tool_batches: Vec<Option<crate::ToolBatchRecord>>,
        mut tool_result_bindings: Vec<Option<crate::ToolResultBinding>>,
        budget: Option<&Arc<ContentBudget>>,
        stamp: bool,
    ) -> ChatResult<Self> {
        let n = source.len();
        if tool_batches.is_empty() {
            tool_batches.resize_with(n, || None);
        } else if tool_batches.len() != n {
            return Err(ChatError::PersistenceFailed(
                "tool_batches length mismatch".into(),
            ));
        }
        if tool_result_bindings.is_empty() {
            tool_result_bindings.resize_with(n, || None);
        } else if tool_result_bindings.len() != n {
            return Err(ChatError::PersistenceFailed(
                "tool_result_bindings length mismatch".into(),
            ));
        }
        let source_buffer_bytes = source
            .capacity()
            .saturating_mul(size_of::<ConversationItem>());
        let bytes = source.iter().enumerate().fold(
            source_buffer_bytes.saturating_add(n.saturating_mul(native_history_growth_bytes())),
            |sum, (idx, item)| {
                let missing = stamp && (matches!(item, ConversationItem::User(u) if u.created_at.is_none())
                    || matches!(item, ConversationItem::Assistant(a) if a.created_at.is_none()));
                sum.saturating_add(slot_heap_bytes(
                    item,
                    tool_batches[idx].as_ref(),
                    tool_result_bindings[idx].as_ref(),
                    false,
                ))
                .saturating_add(if missing { 38 } else { 0 })
            },
        );
        let mut content = reserve(budget, n, bytes)?;
        let source_buffer = split(&mut content, 0, source_buffer_bytes)?;
        let capacity = split(&mut content, 0, n.saturating_mul(slot_bytes()))?;
        let growth = split(&mut content, 0, n.saturating_mul(2 * slot_bytes()))?;
        let mut items = Vec::with_capacity(n);
        let mut owners = Vec::with_capacity(n);
        if stamp {
            for item in &mut source {
                crate::actor::stamp_created_at(item);
            }
        }
        for (idx, item) in source.iter().enumerate() {
            let batch = tool_batches[idx].take();
            let binding = tool_result_bindings[idx].take();
            owners.push(SlotOwner {
                _content: split(
                    &mut content,
                    1,
                    slot_heap_bytes(item, batch.as_ref(), binding.as_ref(), false),
                )?,
                live_row: None,
                proof: None,
                tool_batch: batch,
                tool_result_binding: binding,
            });
        }
        items.append(&mut source);
        drop(source);
        drop(source_buffer);
        Ok(Self {
            items,
            owners,
            capacity,
            growth,
            legacy_capacity: budget.is_none(),
            budget: budget.cloned(),
        })
    }
    fn capacity_bytes(&self) -> usize {
        self.items
            .capacity()
            .saturating_mul(size_of::<ConversationItem>())
            .saturating_add(
                self.owners
                    .capacity()
                    .saturating_mul(size_of::<SlotOwner>()),
            )
    }
    pub(crate) fn prepare_capacity(&mut self, additional: usize) -> ChatResult<()> {
        let needed = self
            .len()
            .checked_add(additional)
            .ok_or(ChatError::ContentBudgetExceeded)?;
        if needed <= self.items.capacity() && needed <= self.owners.capacity() {
            return Ok(());
        }
        let current = self.items.capacity().max(self.owners.capacity());
        let next = current.saturating_mul(2).max(1).max(needed);
        // At len=C, total escrow >=3*C*S; old buffers cost C*S, leaving
        // 2*C*S for new 2*C buffers while the old allocation is still alive.
        // Each incoming row supplies 3*S before this function. Batch growth
        // to max(2*C, needed) obeys the same bound. No global reserve occurs.
        let new_capacity = if self.legacy_capacity {
            None
        } else {
            let growth = self
                .growth
                .as_mut()
                .ok_or(ChatError::ContentBudgetExceeded)?;
            Some(
                growth
                    .split(0, next.saturating_mul(slot_bytes()))
                    .map_err(|_| ChatError::ContentBudgetExceeded)?,
            )
        };
        let mut new_items = Vec::with_capacity(next);
        let mut new_owners = Vec::with_capacity(next);
        new_items.append(&mut self.items);
        new_owners.append(&mut self.owners);
        let old_items = std::mem::replace(&mut self.items, new_items);
        let old_owners = std::mem::replace(&mut self.owners, new_owners);
        drop((old_items, old_owners));
        if let Some(old_capacity) = self.capacity.take() {
            self.supply_growth(old_capacity)?;
        }
        self.capacity = new_capacity;
        Ok(())
    }
    fn trim_growth(&mut self) {
        if self.legacy_capacity {
            return;
        }
        let required = self
            .len()
            .saturating_mul(native_history_growth_bytes())
            .saturating_sub(self.capacity_bytes());
        if let Some(growth) = self.growth.as_mut() {
            let excess = growth.bytes().saturating_sub(required);
            drop(
                growth
                    .split(0, excess)
                    .expect("existing unused capacity credit"),
            );
        }
    }
    pub(crate) fn prepare_item(
        &mut self,
        item: ConversationItem,
        stamp: bool,
    ) -> ChatResult<PreparedItem> {
        self.prepare_item_with_binding(item, None, stamp)
    }
    pub(crate) fn prepare_item_with_binding(
        &mut self,
        mut item: ConversationItem,
        binding: Option<crate::ToolResultBinding>,
        stamp: bool,
    ) -> ChatResult<PreparedItem> {
        let needs_stamp = stamp
            && (matches!(&item, ConversationItem::User(u) if u.created_at.is_none())
                || matches!(&item, ConversationItem::Assistant(a) if a.created_at.is_none()));
        // chrono 0.4.45 allocates capacity 38 for to_rfc3339_opts.
        let bytes = slot_heap_bytes(&item, None, binding.as_ref(), false)
            .saturating_add(if needs_stamp { 38 } else { 0 });
        let extra = if self.legacy_capacity {
            0
        } else {
            native_history_growth_bytes()
        };
        let mut content = reserve(self.budget(), 1, bytes.saturating_add(extra))?;
        if let Some(credit) = split(&mut content, 0, extra)? {
            self.supply_growth(credit)?;
        }
        self.prepare_capacity(1)?;
        if needs_stamp {
            crate::actor::stamp_created_at(&mut item);
        }
        Ok(PreparedItem {
            item,
            owner: SlotOwner {
                _content: content,
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: binding,
            },
            growth: None,
        })
    }
    pub(crate) fn prepare_owned_item(
        &mut self,
        item: ConversationItem,
        mut content: ContentReservation,
        workspace: &Arc<protocol::ContentWorkspace>,
    ) -> ChatResult<PreparedItem> {
        self.attach_native_budget(content.budget())?;
        if !workspace.belongs_to(content.budget()) || content.bytes() < heap_bytes(&item, false) {
            return Err(ChatError::ContentBudgetExceeded);
        }
        let required = (self.len() + 1).saturating_mul(native_history_growth_bytes());
        let existing = self
            .capacity_bytes()
            .saturating_add(self.growth.as_ref().map_or(0, ContentReservation::bytes));
        let needed = self.len() + 1;
        if self.legacy_capacity
            && (needed > self.items.capacity() || needed > self.owners.capacity())
        {
            // Late binding does not retroactively fund old rows. Any new
            // buffers allocated by this owned producer are nevertheless paid
            // in full before construction, or this attempt is rejected.
            let next = self
                .items
                .capacity()
                .max(self.owners.capacity())
                .saturating_mul(2)
                .max(1)
                .max(needed);
            let capacity = workspace
                .take(0, next.saturating_mul(slot_bytes()))
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            let mut items = Vec::with_capacity(next);
            let mut owners = Vec::with_capacity(next);
            items.append(&mut self.items);
            owners.append(&mut self.owners);
            let old_items = std::mem::replace(&mut self.items, items);
            let old_owners = std::mem::replace(&mut self.owners, owners);
            drop((old_items, old_owners));
            self.capacity = Some(capacity);
        }
        let mut pending = if self.legacy_capacity {
            None
        } else {
            Some(
                workspace
                    .take(0, required.saturating_sub(existing))
                    .map_err(|_| ChatError::ContentBudgetExceeded)?,
            )
        };
        if !self.legacy_capacity
            && (needed > self.items.capacity() || needed > self.owners.capacity())
        {
            let next = self
                .items
                .capacity()
                .max(self.owners.capacity())
                .saturating_mul(2)
                .max(1)
                .max(needed);
            let allocation = next.saturating_mul(slot_bytes());
            let missing = allocation
                .saturating_sub(self.growth.as_ref().map_or(0, ContentReservation::bytes));
            if missing != 0 {
                let actual = pending
                    .as_mut()
                    .ok_or(ChatError::ContentBudgetExceeded)?
                    .split(0, missing)
                    .map_err(|_| ChatError::ContentBudgetExceeded)?;
                self.supply_growth(actual)?;
            }
        }
        self.prepare_capacity(1)?;
        let actual = content
            .split(1, heap_bytes(&item, false))
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        Ok(PreparedItem {
            item,
            owner: SlotOwner {
                _content: Some(actual),
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: None,
            },
            growth: pending,
        })
    }
    pub(crate) fn push_prepared(&mut self, prepared: PreparedItem) {
        assert!(
            self.items.len() < self.items.capacity() && self.owners.len() < self.owners.capacity()
        );
        let PreparedItem {
            item,
            owner,
            growth,
        } = prepared;
        if let Some(growth) = growth {
            self.supply_growth(growth)
                .expect("preflight validated same-ledger history growth");
        }
        self.items.push(item);
        self.owners.push(owner);
        self.trim_growth();
    }
    pub(crate) fn push_native(&mut self, item: ConversationItem, owner: NativeHistoryOwner) {
        let (content, proof) = owner.into_slot();
        self.push_prepared(PreparedItem {
            item,
            owner: SlotOwner {
                _content: Some(content),
                live_row: None,
                proof,
                tool_batch: None,
                tool_result_binding: None,
            },
            growth: None,
        });
    }
    pub(crate) fn try_push(&mut self, item: ConversationItem) -> ChatResult<()> {
        let prepared = self.prepare_item(item, false)?;
        self.push_prepared(prepared);
        Ok(())
    }

    pub(crate) fn try_push_prepared(&mut self, mut prepared: PreparedItem) -> ChatResult<()> {
        if let Some(growth) = prepared.growth.take() {
            self.supply_growth(growth)?;
        }
        self.prepare_capacity(1)?;
        self.push_prepared(prepared);
        Ok(())
    }

    pub(crate) fn begin_update_system_prompt(
        &mut self,
        system_prompt: String,
    ) -> ChatResult<Option<SystemPromptSwap>> {
        if let Some(ConversationItem::System(existing)) = self.items.first() {
            if existing.content == system_prompt {
                return Ok(None);
            }
        }
        let mut prepared = self.prepare_item(ConversationItem::system(system_prompt), false)?;
        crate::persist::validate_jsonl_items(std::slice::from_ref(prepared.item()))?;
        if matches!(self.items.first(), Some(ConversationItem::System(_))) {
            std::mem::swap(&mut self.items[0], &mut prepared.item);
            std::mem::swap(&mut self.owners[0], &mut prepared.owner);
            Ok(Some(SystemPromptSwap::Replaced(Box::new(prepared))))
        } else {
            assert!(
                self.items.len() < self.items.capacity()
                    && self.owners.len() < self.owners.capacity()
            );
            if let Some(growth) = prepared.growth.take() {
                self.supply_growth(growth)
                    .expect("preflight validated same-ledger history growth");
            }
            self.items.insert(0, prepared.item);
            self.owners.insert(0, prepared.owner);
            self.trim_growth();
            Ok(Some(SystemPromptSwap::Inserted))
        }
    }

    pub(crate) fn rollback_system_prompt(&mut self, swap: SystemPromptSwap) {
        match swap {
            SystemPromptSwap::Replaced(mut prev) => {
                std::mem::swap(&mut self.items[0], &mut prev.item);
                std::mem::swap(&mut self.owners[0], &mut prev.owner);
                drop(prev);
            }
            SystemPromptSwap::Inserted => {
                let item = self.items.remove(0);
                let owner = self.owners.remove(0);
                drop((item, owner));
            }
        }
        self.trim_growth();
    }

    pub(crate) fn commit_system_prompt(&mut self, swap: SystemPromptSwap) -> (u64, bool) {
        let (old_tokens, inserted) = match swap {
            SystemPromptSwap::Replaced(old) => {
                let tokens = crate::usage::estimate_items_tokens(std::slice::from_ref(&old.item));
                drop(old);
                (tokens, false)
            }
            SystemPromptSwap::Inserted => (0, true),
        };
        self.trim_growth();
        (old_tokens, inserted)
    }
    pub(crate) fn copy_slice(
        source: &[ConversationItem],
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Self> {
        let n = source.len();
        let bytes = source.iter().fold(
            n.saturating_mul(native_history_growth_bytes()),
            |sum, item| sum.saturating_add(heap_bytes(item, true)),
        );
        let mut content = reserve(budget, n, bytes)?;
        let capacity = split(&mut content, 0, n.saturating_mul(slot_bytes()))?;
        let growth = split(&mut content, 0, n.saturating_mul(2 * slot_bytes()))?;
        let mut items = Vec::with_capacity(n);
        let mut owners = Vec::with_capacity(n);
        for item in source {
            let paid = split(&mut content, 1, heap_bytes(item, true))?;
            items.push(item.clone());
            owners.push(SlotOwner {
                _content: paid,
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: None,
            });
        }
        Ok(Self {
            items,
            owners,
            capacity,
            growth,
            legacy_capacity: budget.is_none(),
            budget: budget.cloned(),
        })
    }
    pub(crate) fn prepare_clone(&self) -> ChatResult<ClonePermit> {
        self.prepare_clone_kind(true)
    }
    pub(crate) fn prepare_readonly_clone(&self) -> ChatResult<ClonePermit> {
        self.prepare_clone_kind(false)
    }
    fn prepare_clone_kind(&self, mutable: bool) -> ChatResult<ClonePermit> {
        let n = self.len();
        let bytes = self.items.iter().zip(&self.owners).fold(
            n.saturating_mul(if mutable {
                native_history_growth_bytes()
            } else {
                slot_bytes()
            }),
            |sum, (item, owner)| {
                sum.saturating_add(slot_heap_bytes(
                    item,
                    owner.tool_batch.as_ref(),
                    owner.tool_result_binding.as_ref(),
                    true,
                ))
            },
        );
        Ok(ClonePermit {
            content: reserve(self.budget(), n, bytes)?,
            mutable,
        })
    }
    pub(crate) fn try_clone(&self) -> ChatResult<Self> {
        self.clone_prepaid(self.prepare_clone()?)
    }
    pub(crate) fn clone_prepaid(&self, permit: ClonePermit) -> ChatResult<Self> {
        let n = self.len();
        let mut content = permit.content;
        let capacity = split(&mut content, 0, n.saturating_mul(slot_bytes()))?;
        let growth = split(
            &mut content,
            0,
            if permit.mutable {
                n.saturating_mul(2 * slot_bytes())
            } else {
                0
            },
        )?;
        let mut items = Vec::with_capacity(n);
        let mut owners = Vec::with_capacity(n);
        for (item, owner) in self.items.iter().zip(&self.owners) {
            let paid = split(
                &mut content,
                1,
                slot_heap_bytes(
                    item,
                    owner.tool_batch.as_ref(),
                    owner.tool_result_binding.as_ref(),
                    true,
                ),
            )?;
            items.push(item.clone());
            owners.push(SlotOwner {
                _content: paid,
                live_row: owner.live_row.clone(),
                proof: owner.proof,
                tool_batch: owner.tool_batch.clone(),
                tool_result_binding: owner.tool_result_binding.clone(),
            });
        }
        Ok(Self {
            items,
            owners,
            capacity,
            growth,
            legacy_capacity: self.budget.is_none(),
            budget: self.budget.clone(),
        })
    }
    pub(crate) fn try_extend(&mut self, source: &Self) -> ChatResult<()> {
        if let Some(budget) = source.budget() {
            self.attach_native_budget(budget)?;
        }
        let bytes = source
            .items
            .iter()
            .zip(&source.owners)
            .fold(0usize, |sum, (item, owner)| {
                sum.saturating_add(slot_heap_bytes(
                    item,
                    owner.tool_batch.as_ref(),
                    owner.tool_result_binding.as_ref(),
                    true,
                ))
            });
        let extra = if self.legacy_capacity {
            0
        } else {
            source.len().saturating_mul(native_history_growth_bytes())
        };
        let mut content = reserve(self.budget(), source.len(), bytes.saturating_add(extra))?;
        if let Some(credit) = split(&mut content, 0, extra)? {
            self.supply_growth(credit)?;
        }
        self.prepare_capacity(source.len())?;
        for (item, owner) in source.items.iter().zip(&source.owners) {
            let paid = split(
                &mut content,
                1,
                slot_heap_bytes(
                    item,
                    owner.tool_batch.as_ref(),
                    owner.tool_result_binding.as_ref(),
                    true,
                ),
            )?;
            self.items.push(item.clone());
            self.owners.push(SlotOwner {
                _content: paid,
                live_row: owner.live_row.clone(),
                proof: owner.proof,
                tool_batch: owner.tool_batch.clone(),
                tool_result_binding: owner.tool_result_binding.clone(),
            });
        }
        self.trim_growth();
        Ok(())
    }
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&ConversationItem) -> bool) {
        // Remove the payload before releasing its exact position's owner.
        let mut i = 0;
        while i < self.items.len() {
            if keep(&self.items[i]) {
                i += 1;
            } else {
                drop(self.items.remove(i));
                drop(self.owners.remove(i));
            }
        }
        self.trim_growth();
    }
    /// Budget and route checks consume the same visible content as sampling.
    /// Only this prepaid copy is shortened. Replay snapshots retain full rows.
    pub(crate) fn projected_usage_snapshot(
        &self,
        is_v4: bool,
        excluded: &std::collections::BTreeSet<u64>,
        ledger: &crate::TokenLedger,
    ) -> ChatResult<(HistorySnapshot, crate::TokenLedger)> {
        let projection =
            RequestProjection::new(self, is_v4, excluded, ledger.usage_anchor_item_count);
        let visible =
            self.projected_prepaid(excluded, self.prepare_readonly_clone()?, &projection)?;
        Ok((visible.into_snapshot()?, projection.ledger(ledger)))
    }

    pub(crate) fn projected_prepaid(
        &self,
        excluded: &std::collections::BTreeSet<u64>,
        permit: ClonePermit,
        projection: &RequestProjection,
    ) -> ChatResult<Self> {
        let mut visible = self.filtered_prepaid(excluded, permit)?;
        projection.apply(&mut visible.items);
        Ok(visible)
    }

    pub(crate) fn filtered_prepaid(
        &self,
        excluded: &std::collections::BTreeSet<u64>,
        permit: ClonePermit,
    ) -> ChatResult<Self> {
        let mut out = self.clone_prepaid(permit)?;
        out.retain_visible(self, excluded);
        Ok(out)
    }

    fn retain_visible(
        &mut self,
        source: &[ConversationItem],
        excluded: &std::collections::BTreeSet<u64>,
    ) {
        // RequestProjection indexes the selected sequence, while owners and
        // the usage anchor still refer to the original persisted positions.
        debug_assert_eq!(self.len(), source.len());
        let mut selected = protocol::RequestBuilder::selected_indices(source, excluded).peekable();
        let mut index = 0;
        self.retain(|_| {
            let keep = selected.next_if_eq(&index).is_some();
            index += 1;
            keep
        });
    }
    pub(crate) fn proves(&self, epoch: u64, index: usize, item: &ConversationItem) -> bool {
        self.owners
            .get(index)
            .and_then(|owner| owner.proof)
            .is_some_and(|proof| proof.proves(epoch, index, item))
    }
    pub(crate) fn snapshot(&self) -> ChatResult<HistorySnapshot> {
        let allocation = reserve(
            self.budget(),
            0,
            size_of::<SnapshotAllocation>() + 2 * size_of::<usize>(),
        )?;
        let items = self.clone_prepaid(self.prepare_readonly_clone()?)?;
        Ok(HistorySnapshot(Arc::new(SnapshotAllocation {
            items,
            origin_capacity: (self.items.capacity(), self.owners.capacity()),
            _allocation: allocation,
        })))
    }
    pub(crate) fn into_snapshot(self) -> ChatResult<HistorySnapshot> {
        let allocation = reserve(
            self.budget(),
            0,
            size_of::<SnapshotAllocation>() + 2 * size_of::<usize>(),
        )?;
        let origin_capacity = (self.items.capacity(), self.owners.capacity());
        Ok(HistorySnapshot(Arc::new(SnapshotAllocation {
            items: self,
            origin_capacity,
            _allocation: allocation,
        })))
    }
    pub(crate) fn merged_snapshot(&self, live: &Self) -> ChatResult<HistorySnapshot> {
        self.merged(live, true)?.into_snapshot()
    }
    pub(crate) fn task_history_snapshot(
        &self,
        live: &Self,
        notices: &crate::usage::NoticeBook,
    ) -> ChatResult<HistorySnapshot> {
        let mut history = self.merged(live, true)?;
        // Keep wake boundaries, but never let an unverified legacy prefix or
        // superseded sequence settle tasks ahead of the chat receipt check.
        for item in &mut history.items {
            if let ConversationItem::BackgroundTaskNotice(row) = item {
                if !notices.verifies_notice(row) {
                    row.entries.clear();
                }
            }
        }
        history.into_snapshot()
    }

    pub(crate) fn merged_replay_bundle(
        &self,
        live: &Self,
        is_v4: bool,
    ) -> ChatResult<crate::ReplayHistoryBundle> {
        let merged = self.merged(live, true)?;
        merged.into_snapshot()?.replay_bundle(is_v4)
    }
    pub(crate) fn replay_bundle_from_snapshot(
        snapshot: HistorySnapshot,
        is_v4: bool,
    ) -> ChatResult<crate::ReplayHistoryBundle> {
        let merged = &snapshot.0.items;
        let batches_vec = merged.tool_batches_vec();
        let bindings_vec = merged.tool_result_bindings_vec();
        let has_v4 = is_v4 || merged.has_v4_metadata();
        if has_v4 {
            crate::identity_batch::validate_history_identities(
                &merged.items,
                &batches_vec,
                &bindings_vec,
            )?;
        }
        let tool_batches = batches_vec
            .into_iter()
            .enumerate()
            .filter_map(|(i, b)| b.map(|b| (i, b)))
            .collect();
        let tool_result_bindings = bindings_vec
            .into_iter()
            .enumerate()
            .filter_map(|(i, b)| b.map(|b| (i, b)))
            .collect();
        Ok(crate::ReplayHistoryBundle {
            items: snapshot,
            is_v4: has_v4,
            tool_batches,
            tool_result_bindings,
        })
    }
    pub(crate) fn merged(&self, live: &Self, overlay: bool) -> ChatResult<Self> {
        let budget = live.budget().or(self.budget());
        if let (Some(a), Some(b)) = (self.budget(), live.budget()) {
            if !Arc::ptr_eq(a, b) {
                return Err(ChatError::ContentBudgetExceeded);
            }
        }
        // The selector owns at most three fixed-capacity position buffers:
        // archive tail A, live tail L and output A+L+2. No item payload copies.
        let _scratch = reserve(
            budget,
            0,
            (2 * (self.len() + live.len()) + 2)
                .saturating_mul(size_of::<crate::compact::HistoryPosition>()),
        )?;
        let positions =
            crate::compact::rewind_positions_with_identities(self, live, overlay, &|a, b| {
                self.owners[a].same_tool_identity(&live.owners[b])
            });
        let n = positions.len();
        let bytes = positions.iter().fold(
            n.saturating_mul(native_history_growth_bytes()),
            |sum, position| {
                let source = if position.live { live } else { self };
                let item = &source[position.index];
                sum.saturating_add(if position.environment {
                    match item {
                        ConversationItem::User(u) => u.content.len(),
                        _ => unreachable!(),
                    }
                } else {
                    let owner = &source.owners[position.index];
                    slot_heap_bytes(
                        item,
                        owner.tool_batch.as_ref(),
                        owner.tool_result_binding.as_ref(),
                        true,
                    )
                })
            },
        );
        let mut content = reserve(budget, n, bytes)?;
        let capacity = split(&mut content, 0, n.saturating_mul(slot_bytes()))?;
        let growth = split(&mut content, 0, n.saturating_mul(2 * slot_bytes()))?;
        let mut items = Vec::with_capacity(n);
        let mut owners = Vec::with_capacity(n);
        for position in positions {
            let source = if position.live { live } else { self };
            let item = &source[position.index];
            let (mut copy, paid, proof, tool_batch, tool_result_binding) = if position.environment {
                let ConversationItem::User(user) = item else {
                    unreachable!()
                };
                let paid = split(&mut content, 1, user.content.len())?;
                (
                    ConversationItem::user(user.content.clone()),
                    paid,
                    None,
                    None,
                    None,
                )
            } else {
                let owner = &source.owners[position.index];
                let paid = split(
                    &mut content,
                    1,
                    slot_heap_bytes(
                        item,
                        owner.tool_batch.as_ref(),
                        owner.tool_result_binding.as_ref(),
                        true,
                    ),
                )?;
                (
                    item.clone(),
                    paid,
                    owner.proof,
                    owner.tool_batch.clone(),
                    owner.tool_result_binding.clone(),
                )
            };
            if !self.is_empty()
                && protocol::RequestBuilder::is_compaction_display_copy(source, position.index)
            {
                crate::compact::mark_summary_copy(&mut copy);
            }
            items.push(copy);
            owners.push(SlotOwner {
                _content: paid,
                live_row: None,
                proof,
                tool_batch,
                tool_result_binding,
            });
        }
        Ok(Self {
            items,
            owners,
            capacity,
            growth,
            legacy_capacity: budget.is_none(),
            budget: budget.cloned(),
        })
    }
    pub(crate) fn matches_repaired_prefix(&self, prefix: &[ConversationItem]) -> bool {
        let repairs_vec = missing_tool_repairs(self, &self.owners, true);
        let mut repairs = repairs_vec.into_iter().peekable();
        let mut cursor = 0;
        for index in 0..=self.len() {
            while repairs.peek().is_some_and(|(at, _, _)| *at == index) {
                let (_, id, _) = repairs.next().expect("peeked repair");
                let Some(ConversationItem::ToolResult(result)) = prefix.get(cursor) else {
                    return false;
                };
                if result.tool_call_id != id || !crate::identity_batch::is_synthetic_repair(result)
                {
                    return false;
                }
                cursor += 1;
            }
            if index < self.len() {
                if prefix.get(cursor) != Some(&self[index]) {
                    return false;
                }
                cursor += 1;
            }
        }
        cursor == prefix.len()
    }
    pub(crate) fn has_missing_tool_repairs(&self, include_trailing: bool) -> bool {
        !missing_tool_repairs(&self.items, &self.owners, include_trailing).is_empty()
    }

    pub(crate) fn repair(&mut self, spare: usize) -> ChatResult<usize> {
        self.repair_inner(spare, true)
    }

    pub(crate) fn repair_mid_conversation(&mut self, spare: usize) -> ChatResult<usize> {
        self.repair_inner(spare, false)
    }

    fn repair_inner(&mut self, spare: usize, include_trailing: bool) -> ChatResult<usize> {
        let mut count = 0usize;
        let mut missing_bytes = 0usize;
        for (idx, item) in self.items.iter().enumerate() {
            if let ConversationItem::Assistant(assistant) = item {
                if let Some(batch) = self.owners[idx].tool_batch.as_ref() {
                    for entry in &batch.entries {
                        if entry.selected {
                            count = count.saturating_add(1);
                            let entry_bytes =
                                size_of::<(usize, String, Option<crate::ToolResultBinding>)>()
                                    .saturating_add(entry.provider_call_id.len().saturating_mul(2))
                                    .saturating_add(batch.batch_id.len())
                                    .saturating_add(
                                        entry.display_id.as_ref().map_or(0, String::len),
                                    );
                            missing_bytes = missing_bytes.saturating_add(entry_bytes);
                        }
                    }
                } else {
                    for call in &assistant.tool_calls {
                        count = count.saturating_add(1);
                        missing_bytes = missing_bytes.saturating_add(
                            size_of::<(usize, String, Option<crate::ToolResultBinding>)>()
                                .saturating_add(call.id.len()),
                        );
                    }
                }
            }
        }
        let _scratch = reserve(
            self.budget(),
            0,
            missing_bytes.saturating_add(count.saturating_mul(size_of::<(usize, PreparedItem)>())),
        )?;
        let missing = missing_tool_repairs(&self.items, &self.owners, include_trailing);
        let mut repairs = Vec::with_capacity(missing.len());
        for (end, id, binding) in missing {
            let item = ConversationItem::tool_result(id, protocol::INTERRUPTED_TOOL_RESULT);
            let content = reserve(
                self.budget(),
                1,
                slot_heap_bytes(&item, None, binding.as_ref(), false),
            )?;
            repairs.push((
                end,
                PreparedItem {
                    growth: None,
                    item,
                    owner: SlotOwner {
                        _content: content,
                        live_row: None,
                        proof: None,
                        tool_batch: None,
                        tool_result_binding: binding,
                    },
                },
            ));
        }
        let extra = if self.legacy_capacity {
            0
        } else {
            repairs.len().saturating_mul(native_history_growth_bytes())
        };
        if let Some(credit) = reserve(self.budget(), 0, extra)? {
            self.supply_growth(credit)?;
        }
        self.prepare_capacity(repairs.len().saturating_add(spare))?;
        let repaired = repairs.len();
        for (index, prepared) in repairs.into_iter().rev() {
            self.items.insert(index, prepared.item);
            self.owners.insert(index, prepared.owner);
        }
        if spare == 0 {
            self.trim_growth();
        }
        Ok(repaired)
    }
}

fn missing_tool_repairs(
    items: &[ConversationItem],
    owners: &[SlotOwner],
    include_trailing: bool,
) -> Vec<(usize, String, Option<crate::ToolResultBinding>)> {
    let mut covered_by_later_batch = vec![false; items.len()];
    for (idx, owner) in owners.iter().enumerate() {
        if let Some(batch) = &owner.tool_batch {
            if let Ok(window) = crate::identity_batch::batch_assistant_indices(
                items,
                |p| p < idx && owners[p].tool_batch.is_some(),
                idx,
                batch.assistant_count,
            ) {
                for &pos in window.iter().take(window.len().saturating_sub(1)) {
                    covered_by_later_batch[pos] = true;
                }
            }
        }
    }

    let mut repairs = Vec::new();
    let mut index = 0;
    while index < items.len() {
        let ConversationItem::Assistant(assistant) = &items[index] else {
            index += 1;
            continue;
        };
        if covered_by_later_batch[index] {
            index += 1;
            continue;
        }
        if let Some(batch) = owners[index].tool_batch.as_ref() {
            let mut occupied = std::collections::HashSet::new();
            let mut scan = index + 1;
            let mut last_result_end = index + 1;
            let mut saw_following_content = false;
            loop {
                match items.get(scan) {
                    Some(
                        ConversationItem::Reasoning(_)
                        | ConversationItem::BackendToolCall(_)
                        | ConversationItem::SessionMeta(_)
                        | ConversationItem::Route(_),
                    ) => {
                        scan += 1;
                    }
                    Some(
                        ConversationItem::BackgroundTaskNotice(_)
                        | ConversationItem::AgentMessage(_),
                    ) => {
                        saw_following_content = true;
                        scan += 1;
                    }
                    Some(ConversationItem::ToolResult(_)) => {
                        if let Some(binding) = owners[scan].tool_result_binding.as_ref() {
                            if binding.batch_id == batch.batch_id {
                                occupied.insert((binding.assistant_offset, binding.raw_index));
                            }
                        }
                        last_result_end = scan + 1;
                        scan += 1;
                    }
                    Some(_) => {
                        saw_following_content = true;
                        break;
                    }
                    None => break,
                }
            }
            if include_trailing || saw_following_content {
                for entry in &batch.entries {
                    if entry.selected
                        && !occupied.contains(&(entry.assistant_offset, entry.raw_index))
                    {
                        if let Some(display_id) = &entry.display_id {
                            repairs.push((
                                last_result_end,
                                entry.provider_call_id.clone(),
                                Some(crate::ToolResultBinding {
                                    version: crate::identity_batch::TOOL_RESULT_BINDING_VERSION,
                                    batch_id: batch.batch_id.clone(),
                                    assistant_offset: entry.assistant_offset,
                                    raw_index: entry.raw_index,
                                    display_id: display_id.clone(),
                                    provider_call_id: entry.provider_call_id.clone(),
                                    source: crate::ToolResultSource::Synthetic,
                                }),
                            ));
                        }
                    }
                }
            }
            index = scan;
            continue;
        }
        if assistant.tool_calls.is_empty() {
            index += 1;
            continue;
        }
        let mut scan = index + 1;
        let mut last_result_end = index + 1;
        let mut saw_following_content = false;
        loop {
            match items.get(scan) {
                Some(
                    ConversationItem::Reasoning(_)
                    | ConversationItem::BackendToolCall(_)
                    | ConversationItem::SessionMeta(_)
                    | ConversationItem::Route(_),
                ) => {
                    scan += 1;
                }
                Some(
                    ConversationItem::BackgroundTaskNotice(_) | ConversationItem::AgentMessage(_),
                ) => {
                    saw_following_content = true;
                    scan += 1;
                }
                Some(ConversationItem::ToolResult(_)) => {
                    last_result_end = scan + 1;
                    scan += 1;
                }
                Some(_) => {
                    saw_following_content = true;
                    break;
                }
                None => break,
            }
        }
        if include_trailing || saw_following_content {
            for call in &assistant.tool_calls {
                if !items[index + 1..scan].iter().any(
                    |item| matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == call.id),
                ) {
                    repairs.push((last_result_end, call.id.clone(), None));
                }
            }
        }
        index = scan;
    }
    repairs
}

impl crate::CompactSnapshot {
    /// Model-facing copy for a candidate budget check. Rebind surviving V4
    /// calls as at commit, then recompute references from the retained rows.
    pub fn candidate_model_context(
        &self,
        candidate: &[ConversationItem],
        excluded: &std::collections::BTreeSet<u64>,
    ) -> Vec<ConversationItem> {
        if !candidate
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_)))
        {
            return crate::omit_excluded_turns(candidate, excluded);
        }
        let mut next = HistoryItems::unbudgeted(candidate.to_vec());
        // If identity restoration fails, keep every result at full length.
        let projection = if self.is_v4
            && crate::actor::attach_compact_identities(&self.items.0.items, &mut next).is_err()
        {
            RequestProjection::default()
        } else {
            RequestProjection::new(&next, self.is_v4, excluded, u64::MAX)
        };
        next.retain_visible(candidate, excluded);
        projection.apply(&mut next.items);
        next.items
    }
}

struct SnapshotAllocation {
    items: HistoryItems,
    origin_capacity: (usize, usize),
    _allocation: Option<ContentReservation>,
}
/// Immutable actual history copy. Cloning this value shares the same allocation
/// and claims; a new independent copy is admitted only by the chat actor.
#[derive(Clone)]
pub struct HistorySnapshot(Arc<SnapshotAllocation>);
impl HistorySnapshot {
    /// A live observation may be durable before the next model submission.
    /// Loaded rows have no process-local marker and use normal replay checks.
    pub fn is_unsubmitted_tool_result(&self, index: usize) -> bool {
        matches!(self.0.items.live_row(index), Some(LiveRequestRow::ObservedTool(sent))
            if !sent.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Preserve each owner binding at its index in this immutable snapshot.
    pub fn replay_bundle(&self, is_v4: bool) -> ChatResult<crate::ReplayHistoryBundle> {
        HistoryItems::replay_bundle_from_snapshot(self.clone(), is_v4)
    }
    /// Read-only witness of the source container's two slot-buffer capacities
    /// at this snapshot boundary. This statistic grants no storage credit.
    pub fn origin_capacity(&self) -> (usize, usize) {
        self.0.origin_capacity
    }
}
/// Mutable payload whose claims travel with its actual items through commands.
/// Deliberately non-Clone and without DerefMut: allocating edits need admission.
pub struct OwnedHistory(pub(crate) HistoryItems);
impl OwnedHistory {
    pub fn consume_waiting_questions(&mut self) -> bool {
        let mut changed = false;
        for item in &mut self.0.items {
            if let ConversationItem::ToolResult(result) = item {
                if let Some(control) = result.control.as_mut() {
                    if !control.consumed {
                        control.consumed = true;
                        changed = true;
                    }
                }
            }
        }
        changed
    }
    pub fn truncate(&mut self, len: usize) {
        while self.0.items.len() > len {
            drop(self.0.items.pop());
            drop(self.0.owners.pop());
        }
        self.0.trim_growth();
    }
}
impl Deref for OwnedHistory {
    type Target = [ConversationItem];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::fmt::Debug for OwnedHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.deref().fmt(f)
    }
}
impl HistorySnapshot {
    pub fn try_to_mutable(&self) -> ChatResult<OwnedHistory> {
        Ok(OwnedHistory(self.0.items.try_clone()?))
    }
}
impl PartialEq for HistorySnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}
impl Eq for HistorySnapshot {}
impl PartialEq<Vec<ConversationItem>> for HistorySnapshot {
    fn eq(&self, other: &Vec<ConversationItem>) -> bool {
        self.deref() == other.as_slice()
    }
}
impl PartialEq<HistorySnapshot> for Vec<ConversationItem> {
    fn eq(&self, other: &HistorySnapshot) -> bool {
        self.as_slice() == other.deref()
    }
}
impl<'a> IntoIterator for &'a HistorySnapshot {
    type Item = &'a ConversationItem;
    type IntoIter = std::slice::Iter<'a, ConversationItem>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
/// Compatibility ingress. Raw DTO construction precedes admission at the handle;
/// checked mutable snapshots already carry the actual allocation and claims.
pub enum HistoryReplacement {
    Raw(Vec<ConversationItem>),
    Owned(OwnedHistory),
    Snapshot(HistorySnapshot),
}
impl From<Vec<ConversationItem>> for HistoryReplacement {
    fn from(items: Vec<ConversationItem>) -> Self {
        Self::Raw(items)
    }
}
impl From<OwnedHistory> for HistoryReplacement {
    fn from(items: OwnedHistory) -> Self {
        Self::Owned(items)
    }
}
impl From<HistorySnapshot> for HistoryReplacement {
    fn from(items: HistorySnapshot) -> Self {
        Self::Snapshot(items)
    }
}
impl HistoryReplacement {
    pub(crate) fn admit(self, budget: Option<&Arc<ContentBudget>>) -> ChatResult<HistoryItems> {
        let items = match self {
            Self::Raw(items) => HistoryItems::adopt(items, budget)?,
            Self::Owned(items) => items.0,
            Self::Snapshot(snapshot) => snapshot.try_to_mutable()?.0,
        };
        if let Some(budget) = budget {
            match items.budget() {
                Some(owner) if Arc::ptr_eq(owner, budget) => {}
                _ => return Err(ChatError::ContentBudgetExceeded),
            }
        }
        Ok(items)
    }
}
impl Deref for HistorySnapshot {
    type Target = [ConversationItem];
    fn deref(&self) -> &Self::Target {
        &self.0.items
    }
}
impl std::fmt::Debug for HistorySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.deref().fmt(f)
    }
}
impl Default for HistorySnapshot {
    fn default() -> Self {
        Self(Arc::new(SnapshotAllocation {
            items: HistoryItems::unbudgeted(vec![]),
            origin_capacity: (0, 0),
            _allocation: None,
        }))
    }
}

fn reserve(
    budget: Option<&Arc<ContentBudget>>,
    items: usize,
    bytes: usize,
) -> ChatResult<Option<ContentReservation>> {
    budget
        .map(|budget| {
            budget
                .try_reserve(items, bytes)
                .map_err(|_| ChatError::ContentBudgetExceeded)
        })
        .transpose()
}
fn split(
    content: &mut Option<ContentReservation>,
    items: usize,
    bytes: usize,
) -> ChatResult<Option<ContentReservation>> {
    content
        .as_mut()
        .map(|content| {
            content
                .split(items, bytes)
                .map_err(|_| ChatError::ContentBudgetExceeded)
        })
        .transpose()
}
pub(crate) use protocol::item_heap_bytes as heap_bytes;

fn slot_heap_bytes(
    item: &ConversationItem,
    tool_batch: Option<&crate::ToolBatchRecord>,
    tool_result_binding: Option<&crate::ToolResultBinding>,
    exact: bool,
) -> usize {
    heap_bytes(item, exact)
        .saturating_add(tool_batch.map_or(0, |b| {
            crate::identity_batch::tool_batch_heap_bytes(b, exact)
        }))
        .saturating_add(tool_result_binding.map_or(0, |b| {
            crate::identity_batch::tool_result_binding_heap_bytes(b, exact)
        }))
}

fn slot_bytes() -> usize {
    size_of::<ConversationItem>() + size_of::<SlotOwner>()
}
/// Proved mutable Vec growth credit per incoming row, independent of history length.
pub fn native_history_growth_bytes() -> usize {
    3 * slot_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_storage_equal_serialized_occurrences_keep_their_actual_distinct_capacity_owners() {
        let budget = ContentBudget::new(16, 1024 * 1024);
        let mut first = String::with_capacity(4096);
        first.push_str("equal");
        let mut second = String::with_capacity(8192);
        second.push_str("equal");
        let a = ConversationItem::assistant(first, vec![]);
        let b = ConversationItem::assistant(second, vec![]);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
        let mut history = HistoryItems::adopt(vec![a, b], Some(&budget)).unwrap();
        assert_eq!(budget.snapshot().bytes, 4096 + 8192 + 6 * slot_bytes());
        let mut index = 0;
        history.retain(|_| {
            let keep = index == 1;
            index += 1;
            keep
        });
        assert_eq!(history.len(), 1);
        assert_eq!(
            (budget.snapshot().items, budget.snapshot().bytes),
            (1, 8192 + 3 * slot_bytes())
        );
        // Removing the final payload cannot release the still-live Vec buffers.
        history.retain(|_| false);
        assert_eq!(
            (budget.snapshot().items, budget.snapshot().bytes),
            (0, 2 * slot_bytes())
        );
        drop(history);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn native_storage_deep_copy_pays_clone_length_instead_of_borrowing_original_capacity_claim() {
        let budget = ContentBudget::new(16, 1024 * 1024);
        let mut body = String::with_capacity(16384);
        body.push_str("actual body");
        let history = HistoryItems::adopt(
            vec![ConversationItem::assistant(body, vec![])],
            Some(&budget),
        )
        .unwrap();
        assert_eq!(budget.snapshot().bytes, 16384 + 3 * slot_bytes());
        let before = budget.snapshot();
        let snapshot = history.snapshot().unwrap();
        assert!(!std::ptr::eq(&history[0], &snapshot[0]));
        assert_eq!(
            budget.snapshot().bytes - before.bytes,
            "actual body".len()
                + slot_bytes()
                + size_of::<SnapshotAllocation>()
                + 2 * size_of::<usize>()
        );
        drop(history);
        assert_eq!(budget.snapshot().items, 1);
        assert!(
            matches!(&snapshot[0], ConversationItem::Assistant(a) if a.content == "actual body")
        );
        drop(snapshot);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }

    #[test]
    fn interrupted_repairs_accept_legacy_prefixes_and_verify_before_retrying() {
        let call = ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let mut history = HistoryItems::unbudgeted(vec![call.clone()]);
        for marker in ["interrupted", protocol::INTERRUPTED_TOOL_RESULT] {
            assert!(history.matches_repaired_prefix(&[
                call.clone(),
                ConversationItem::tool_result("c1", marker),
            ]));
        }
        assert!(!history.matches_repaired_prefix(&[
            call,
            ConversationItem::tool_result("c1", "interrupted by user"),
        ]));
        assert_eq!(history.repair(0).unwrap(), 1);
        let ConversationItem::ToolResult(result) = &history[1] else {
            panic!()
        };
        assert!(result.content.contains("may or may not have executed"));
        assert!(result
            .content
            .contains("Before retrying, verify the current state"));
    }

    #[test]
    fn v4_tool_batch_repairs_respect_include_trailing_and_insert_before_agent_message() {
        let asst = ConversationItem::assistant(
            "calling",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let batch = crate::ToolBatchRecord {
            version: crate::TOOL_BATCH_IDENTITY_VERSION,
            batch_id: "b:ns:1".into(),
            turn_id: "t1".into(),
            executor_id: "e1".into(),
            history_epoch: 0,
            mode: crate::ToolBatchMode::Normal,
            assistant_count: 1,
            entries: vec![crate::ToolBatchCallEntry {
                assistant_offset: 0,
                raw_index: 0,
                provider_call_id: "c1".into(),
                selected: true,
                display_id: Some("tool:v4:ns:1:e1:0:1".into()),
                sequence: Some(1),
            }],
        };
        let trailing_only = vec![ConversationItem::system("sys"), asst.clone()];
        let owners_trailing = vec![
            SlotOwner {
                _content: None,
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: None,
            },
            SlotOwner {
                _content: None,
                live_row: None,
                proof: None,
                tool_batch: Some(batch.clone()),
                tool_result_binding: None,
            },
        ];
        assert!(missing_tool_repairs(&trailing_only, &owners_trailing, false).is_empty());

        let with_agent_msg = vec![
            ConversationItem::system("sys"),
            asst,
            ConversationItem::AgentMessage(protocol::AgentMessageItem {
                notice_seq: 1,
                message_id: "m1".into(),
                sender_session_id: "s-parent".into(),
                sender_path: "/root".into(),
                recipient_session_id: "s-child".into(),
                recipient_path: "/root/worker".into(),
                kind: protocol::AgentMessageKind::Followup,
                turn_id: None,
                status: None,
                body: "wake".into(),
                background_tasks: None,
                truncated: false,
            }),
        ];
        let owners_with_msg = vec![
            SlotOwner {
                _content: None,
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: None,
            },
            SlotOwner {
                _content: None,
                live_row: None,
                proof: None,
                tool_batch: Some(batch),
                tool_result_binding: None,
            },
            SlotOwner {
                _content: None,
                live_row: None,
                proof: None,
                tool_batch: None,
                tool_result_binding: None,
            },
        ];
        let repairs = missing_tool_repairs(&with_agent_msg, &owners_with_msg, false);
        assert_eq!(repairs.len(), 1);
        assert_eq!(
            repairs[0].0, 2,
            "must insert synthetic result before AgentMessage"
        );
    }
}
