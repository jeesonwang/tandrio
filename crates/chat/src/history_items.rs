//! Actual in-process history allocations. Claims follow positions and moves,
//! never payload equality. Public readers retain these actual allocations.
use crate::native_append::{NativeHistoryOwner, NativeOccurrenceProof};
use crate::{ChatError, ChatResult};
use protocol::{ContentBudget, ContentReservation, ConversationItem, ImageRef};
use std::{mem::size_of, ops::Deref, sync::Arc};

struct SlotOwner {
    // Item payload is dropped by HistoryItems before its claim.
    _content: Option<ContentReservation>,
    proof: Option<NativeOccurrenceProof>,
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
}
impl PreparedItem {
    pub(crate) fn item(&self) -> &ConversationItem {
        &self.item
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
                proof: None,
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
        Self::adopt_inner(items, budget, false)
    }
    pub(crate) fn adopt_stamped(
        items: Vec<ConversationItem>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> ChatResult<Self> {
        Self::adopt_inner(items, budget, true)
    }
    fn adopt_inner(
        mut source: Vec<ConversationItem>,
        budget: Option<&Arc<ContentBudget>>,
        stamp: bool,
    ) -> ChatResult<Self> {
        let n = source.len();
        let source_buffer_bytes = source
            .capacity()
            .saturating_mul(size_of::<ConversationItem>());
        let bytes = source.iter().fold(
            source_buffer_bytes.saturating_add(n.saturating_mul(native_history_growth_bytes())),
            |sum, item| {
                let missing = stamp
                    && matches!(item, ConversationItem::User(u) if u.created_at.is_none())
                    || stamp
                        && matches!(item, ConversationItem::Assistant(a) if a.created_at.is_none());
                sum.saturating_add(heap_bytes(item, false))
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
        for item in &source {
            owners.push(SlotOwner {
                _content: split(&mut content, 1, heap_bytes(item, false))?,
                proof: None,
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
        mut item: ConversationItem,
        stamp: bool,
    ) -> ChatResult<PreparedItem> {
        let needs_stamp = stamp
            && matches!(&item, ConversationItem::User(u) if u.created_at.is_none())
            || stamp && matches!(&item, ConversationItem::Assistant(a) if a.created_at.is_none());
        // chrono 0.4.45 allocates capacity 38 for to_rfc3339_opts.
        let bytes = heap_bytes(&item, false).saturating_add(if needs_stamp { 38 } else { 0 });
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
                proof: None,
            },
        })
    }
    pub(crate) fn push_prepared(&mut self, prepared: PreparedItem) {
        assert!(
            self.items.len() < self.items.capacity() && self.owners.len() < self.owners.capacity()
        );
        self.items.push(prepared.item);
        self.owners.push(prepared.owner);
        self.trim_growth();
    }
    pub(crate) fn push_native(&mut self, item: ConversationItem, owner: NativeHistoryOwner) {
        let (content, proof) = owner.into_slot();
        self.push_prepared(PreparedItem {
            item,
            owner: SlotOwner {
                _content: Some(content),
                proof,
            },
        });
    }
    pub(crate) fn try_push(&mut self, item: ConversationItem) -> ChatResult<()> {
        let prepared = self.prepare_item(item, false)?;
        self.push_prepared(prepared);
        Ok(())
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
                proof: None,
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
        let bytes = self.items.iter().fold(
            n.saturating_mul(if mutable {
                native_history_growth_bytes()
            } else {
                slot_bytes()
            }),
            |sum, item| sum.saturating_add(heap_bytes(item, true)),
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
            let paid = split(&mut content, 1, heap_bytes(item, true))?;
            items.push(item.clone());
            owners.push(SlotOwner {
                _content: paid,
                proof: owner.proof,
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
    pub(crate) fn try_append_owned(&mut self, source: &mut Self) -> ChatResult<()> {
        if let Some(budget) = source.budget() {
            self.attach_native_budget(budget)?;
        }
        // Prepare destination capacity while source buffers remain live.
        // Payloads and position owners then move together; source capacity
        // retires only when its actual buffers are dropped.
        let extra = if self.legacy_capacity {
            0
        } else {
            source.len().saturating_mul(native_history_growth_bytes())
        };
        if let Some(credit) = reserve(self.budget(), 0, extra)? {
            self.supply_growth(credit)?;
        }
        self.prepare_capacity(source.len())?;
        self.items.append(&mut source.items);
        self.owners.append(&mut source.owners);
        self.trim_growth();
        Ok(())
    }
    pub(crate) fn try_extend(&mut self, source: &Self) -> ChatResult<()> {
        if let Some(budget) = source.budget() {
            self.attach_native_budget(budget)?;
        }
        let bytes = source.iter().fold(0usize, |sum, item| {
            sum.saturating_add(heap_bytes(item, true))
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
            let paid = split(&mut content, 1, heap_bytes(item, true))?;
            self.items.push(item.clone());
            self.owners.push(SlotOwner {
                _content: paid,
                proof: owner.proof,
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
    pub(crate) fn filtered_prepaid(
        &self,
        excluded: &std::collections::BTreeSet<u64>,
        permit: ClonePermit,
    ) -> ChatResult<Self> {
        let mut out = self.clone_prepaid(permit)?;
        let mut skipping = false;
        out.retain(|item| {
            if let ConversationItem::User(user) = item {
                skipping = user.prompt_index.is_some_and(|i| excluded.contains(&i));
                return !skipping;
            }
            matches!(
                item,
                ConversationItem::System(_)
                    | ConversationItem::SessionMeta(_)
                    | ConversationItem::Route(_)
            ) || !skipping
        });
        Ok(out)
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
        let positions = crate::compact::rewind_positions(self, live, overlay);
        let n = positions.len();
        let bytes = positions.iter().fold(
            n.saturating_mul(native_history_growth_bytes()),
            |sum, position| {
                let item = if position.live {
                    &live[position.index]
                } else {
                    &self[position.index]
                };
                sum.saturating_add(if position.environment {
                    match item {
                        ConversationItem::User(u) => u.content.len(),
                        _ => unreachable!(),
                    }
                } else {
                    heap_bytes(item, true)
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
            let (copy, paid, proof) = if position.environment {
                let ConversationItem::User(user) = item else {
                    unreachable!()
                };
                let paid = split(&mut content, 1, user.content.len())?;
                (ConversationItem::user(user.content.clone()), paid, None)
            } else {
                let paid = split(&mut content, 1, heap_bytes(item, true))?;
                (item.clone(), paid, source.owners[position.index].proof)
            };
            items.push(copy);
            owners.push(SlotOwner {
                _content: paid,
                proof,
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
        let mut repairs = missing_tool_results(self).peekable();
        let mut cursor = 0;
        for index in 0..=self.len() {
            while repairs.peek().is_some_and(|(at, _)| *at == index) {
                let (_, id) = repairs.next().expect("peeked repair");
                let Some(ConversationItem::ToolResult(result)) = prefix.get(cursor) else {
                    return false;
                };
                if result.tool_call_id != id
                    || result.content != "interrupted"
                    || !result.images.is_empty()
                    || result.ok.is_some()
                    || result.display.is_some()
                    || result.outcome.is_some()
                    || result.control.is_some()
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
    pub(crate) fn repair(&mut self, spare: usize) -> ChatResult<usize> {
        let count = self
            .iter()
            .filter_map(|item| {
                if let ConversationItem::Assistant(a) = item {
                    Some(a.tool_calls.len())
                } else {
                    None
                }
            })
            .sum::<usize>();
        let _scratch = reserve(
            self.budget(),
            0,
            count.saturating_mul(size_of::<(usize, PreparedItem)>()),
        )?;
        let mut repairs = Vec::with_capacity(count);
        for (end, id) in missing_tool_results(self) {
            let content = reserve(
                self.budget(),
                1,
                id.len().saturating_add("interrupted".len()),
            )?;
            let item = ConversationItem::tool_result(id.to_string(), "interrupted");
            repairs.push((
                end,
                PreparedItem {
                    item,
                    owner: SlotOwner {
                        _content: content,
                        proof: None,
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

// Shared repair selection for both mutation and rollback prefix validation.
// References carry the exact source call; iteration itself allocates nothing.
fn missing_tool_results(items: &[ConversationItem]) -> impl Iterator<Item = (usize, &str)> {
    items.iter().enumerate().flat_map(move |(index, item)| {
        let calls = match item {
            ConversationItem::Assistant(a) => a.tool_calls.as_slice(),
            _ => &[],
        };
        let mut end = index + 1;
        while !calls.is_empty()
            && items.get(end).is_some_and(|item| {
                matches!(
                    item,
                    ConversationItem::Reasoning(_)
                        | ConversationItem::BackendToolCall(_)
                        | ConversationItem::SessionMeta(_)
                        | ConversationItem::Route(_)
                        | ConversationItem::SubagentNotice(_)
                        | ConversationItem::ToolResult(_)
                )
            })
        {
            end += 1;
        }
        calls.iter().filter_map(move |call| {
            (!items[index + 1..end].iter().any(
                |item| matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == call.id),
            ))
            .then_some((end, call.id.as_str()))
        })
    })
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
fn string_bytes(value: &str, capacity: usize, copying: bool) -> usize {
    if copying {
        value.len()
    } else {
        capacity
    }
}
fn text(value: &String, copying: bool) -> usize {
    string_bytes(value, value.capacity(), copying)
}
fn optional(value: &Option<String>, copying: bool) -> usize {
    value.as_ref().map_or(0, |s| text(s, copying))
}
fn images(value: &[ImageRef], capacity: usize, copying: bool) -> usize {
    (if copying { value.len() } else { capacity })
        .saturating_mul(size_of::<ImageRef>())
        .saturating_add(
            value
                .iter()
                .map(|image| match image {
                    ImageRef::Path { path } => text(path, copying),
                    ImageRef::Url { url } => text(url, copying),
                })
                .sum::<usize>(),
        )
}
fn scope(value: &protocol::ProviderScope, copying: bool) -> usize {
    text(&value.provider_id, copying).saturating_add(text(&value.model, copying))
}
fn raw(value: &protocol::ProviderRawItem, copying: bool) -> usize {
    if copying {
        value.byte_len()
    } else {
        value.storage_capacity()
    }
}
fn display(value: &protocol::NativeAssistantDisplay, copying: bool) -> usize {
    text(&value.id, copying)
        .saturating_add(text(&value.source.owner.session_id, copying))
        .saturating_add(optional(&value.source.owner.executor_id, copying))
        .saturating_add(optional(&value.source.owner.turn_id, copying))
}
// serde_json uses std BTreeMap (preserve_order is disabled). Rust 1.88's
// B=6 nodes contain 11 key/value slots and up to 12 child pointers. Charging
// one full internal node per entry bounds both occupied and empty retained
// roots without guessing from serialized size. This is an explicit bound,
// not a measurement of inaccessible allocator/node capacity.
fn value_bytes(value: &serde_json::Value, copying: bool) -> usize {
    match value {
        serde_json::Value::String(s) => text(s, copying),
        serde_json::Value::Array(a) => (if copying { a.len() } else { a.capacity() })
            .saturating_mul(size_of::<serde_json::Value>())
            .saturating_add(a.iter().map(|v| value_bytes(v, copying)).sum::<usize>()),
        serde_json::Value::Object(map) => {
            let node = 2 * size_of::<usize>()
                + 2 * size_of::<u16>()
                + 11 * (size_of::<String>() + size_of::<serde_json::Value>())
                + 12 * size_of::<usize>();
            map.len().max(1).saturating_mul(node).saturating_add(
                map.iter()
                    .map(|(k, v)| text(k, copying).saturating_add(value_bytes(v, copying)))
                    .sum::<usize>(),
            )
        }
        _ => 0,
    }
}
pub(crate) fn heap_bytes(item: &ConversationItem, copying: bool) -> usize {
    match item {
        ConversationItem::System(v) => text(&v.content, copying),
        ConversationItem::User(v) => {
            let mut bytes = text(&v.content, copying)
                .saturating_add(images(&v.images, v.images.capacity(), copying))
                .saturating_add(optional(&v.created_at, copying));
            if let Some(s) = &v.skill_invocation {
                bytes = bytes.saturating_add(
                    [
                        &s.name,
                        &s.source,
                        &s.base_directory,
                        &s.original_input,
                        &s.args_preview,
                        &s.body_preview,
                    ]
                    .iter()
                    .map(|s| text(s, copying))
                    .sum::<usize>(),
                );
            }
            if let Some(m) = &v.client_message {
                bytes = bytes
                    .saturating_add(text(&m.message_id, copying))
                    .saturating_add(text(&m.content_ref.relative_path, copying))
                    .saturating_add(text(&m.content_ref.sha256, copying));
            }
            bytes
        }
        ConversationItem::Assistant(v) => text(&v.content, copying)
            .saturating_add(optional(&v.created_at, copying))
            .saturating_add(
                (if copying {
                    v.tool_calls.len()
                } else {
                    v.tool_calls.capacity()
                })
                .saturating_mul(size_of::<protocol::ToolCall>()),
            )
            .saturating_add(
                v.tool_calls
                    .iter()
                    .map(|c| {
                        text(&c.id, copying)
                            .saturating_add(text(&c.name, copying))
                            .saturating_add(text(&c.arguments, copying))
                    })
                    .sum::<usize>(),
            )
            .saturating_add(v.display.as_ref().map_or(0, |v| display(v, copying))),
        ConversationItem::ToolResult(v) => text(&v.tool_call_id, copying)
            .saturating_add(text(&v.content, copying))
            .saturating_add(images(&v.images, v.images.capacity(), copying))
            .saturating_add(v.display.as_ref().map_or(0, |v| value_bytes(v, copying)))
            .saturating_add(v.control.as_ref().map_or(0, |c| {
                text(&c.question_id, copying)
                    .saturating_add(text(&c.call_id, copying))
                    .saturating_add(text(&c.message, copying))
            })),
        ConversationItem::SystemReminder(v) => text(&v.content, copying),
        ConversationItem::Reasoning(v) => scope(&v.scope, copying)
            .saturating_add(optional(&v.text, copying))
            .saturating_add(optional(&v.encrypted, copying))
            .saturating_add(optional(&v.id, copying))
            .saturating_add(v.raw.as_ref().map_or(0, |v| raw(v, copying))),
        ConversationItem::BackendToolCall(v) => scope(&v.scope, copying)
            .saturating_add(text(&v.id, copying))
            .saturating_add(text(&v.name, copying))
            .saturating_add(raw(&v.raw, copying))
            .saturating_add(optional(&v.summary, copying)),
        ConversationItem::SessionMeta(v) => optional(&v.title, copying),
        ConversationItem::Route(v) => {
            text(&v.provider, copying).saturating_add(text(&v.model, copying))
        }
        ConversationItem::SubagentNotice(v) => text(&v.agent_id, copying)
            .saturating_add(text(&v.submission_id, copying))
            .saturating_add(text(&v.message, copying)),
    }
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
}
