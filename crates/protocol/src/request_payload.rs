//! Actual immutable request allocation. Claims and DTO have one lifetime.
use crate::{
    BudgetExceeded, ContentBudget, ContentReservation, ConversationItem, ConversationRequest,
    ProviderScope, ReasoningRequest, ToolChoice, ToolSpec,
};
use std::{collections::BTreeSet, mem::size_of, ops::Deref, path::Path, sync::Arc};

struct RequestAllocation {
    // Rust drops fields in declaration order: actual data before its claims.
    request: ConversationRequest,
    claim: Option<ContentReservation>,
    // Local response policy, independent of tracing and wire options.
    preserve_pause_turn: bool,
}

/// Local correlation metadata. Never serialized, persisted or included in token estimates.
#[derive(Clone, Default)]
pub struct RequestTraceContext {
    pub successful_attempt: Option<Arc<std::sync::atomic::AtomicU32>>,
    pub summary_history: Option<crate::SummaryHistory>,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub request_kind: &'static str,
    pub history_epoch: Option<u64>,
}

impl std::fmt::Debug for RequestTraceContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RequestTraceContext")
    }
}

#[derive(Debug, Clone)]
pub struct RequestPayload(
    Arc<RequestAllocation>,
    Option<Arc<crate::prefix_guard::PrefixBinding>>,
    Option<Arc<RequestTraceContext>>,
);
impl Deref for RequestPayload {
    type Target = ConversationRequest;
    fn deref(&self) -> &Self::Target {
        &self.0.request
    }
}
impl From<ConversationRequest> for RequestPayload {
    /// Explicit legacy ingress. A budgeted sampler rejects this unbound carrier.
    fn from(request: ConversationRequest) -> Self {
        Self(
            Arc::new(RequestAllocation {
                request,
                claim: None,
                preserve_pause_turn: false,
            }),
            None,
            None,
        )
    }
}
impl RequestPayload {
    pub fn with_trace_context(mut self, context: RequestTraceContext) -> Self {
        self.2 = Some(Arc::new(context));
        self
    }

    pub fn trace_context(&self) -> Option<&RequestTraceContext> {
        self.2.as_deref()
    }

    /// Bind only the outgoing copy. This does not change the DTO, its content
    /// reservation, serialization, or the requests rebuilt from its contents.
    pub fn with_prefix_guard(self, guard: &crate::PrefixEpochGuard, history_epoch: u64) -> Self {
        self.with_prefix_guard_and_sections(guard, history_epoch, std::iter::empty())
    }

    /// Section kinds are limited to system, project and extension. Invalid or
    /// incomplete spans disable attribution only, never the wire comparison.
    pub fn with_prefix_guard_and_sections(
        mut self,
        guard: &crate::PrefixEpochGuard,
        history_epoch: u64,
        sections: impl IntoIterator<Item = (&'static str, std::ops::Range<usize>)>,
    ) -> Self {
        self.1 = Some(Arc::new(crate::prefix_guard::PrefixBinding::new(
            guard,
            history_epoch,
            &self,
            sections,
        )));
        self
    }

    /// Stage an observation of the negotiated body. Pass its actual encoded
    /// length, or None to skip comparison when the length is unknown.
    pub fn prepare_history_prefix(
        &self,
        backend: crate::ApiBackend,
        body: &serde_json::Value,
        kind: &str,
        encoded_bytes: Option<usize>,
    ) -> Option<crate::HistoryObservation> {
        self.1
            .as_ref()?
            .observe_history(self, backend, body, kind, encoded_bytes)
    }

    #[cfg(test)]
    pub(crate) fn history_prefix_diagnostic(
        &self,
        backend: crate::ApiBackend,
        body: &serde_json::Value,
        kind: &str,
    ) -> Option<crate::HistoryPrefixDiagnostic> {
        let attempt = self.prepare_history_prefix(
            backend,
            body,
            kind,
            Some(serde_json::to_vec(body).ok()?.len()),
        )?;
        let diagnostic = attempt.diagnostic();
        attempt.commit();
        diagnostic
    }

    /// Observe the final JSON once, including the negotiated provider cache format.
    pub fn prefix_diagnostic(
        &self,
        backend: crate::ApiBackend,
        body: &serde_json::Value,
        cache_variant: u8,
    ) -> Option<crate::PrefixDiagnostic> {
        self.1.as_ref()?.observe(self, backend, body, cache_variant)
    }

    /// Drift-only alternative to `prefix_diagnostic`. Both advance the same baseline.
    pub fn prefix_drift(
        &self,
        backend: crate::ApiBackend,
        body: &serde_json::Value,
        cache_variant: u8,
    ) -> Option<&'static str> {
        self.prefix_diagnostic(backend, body, cache_variant)
            .filter(|event| event.reset_reason.is_none())
            .map(|event| event.changed)
    }

    pub fn budget(&self) -> Option<&Arc<ContentBudget>> {
        self.0.claim.as_ref().map(ContentReservation::budget)
    }
    pub fn belongs_to(&self, budget: &Arc<ContentBudget>) -> bool {
        self.budget().is_some_and(|b| Arc::ptr_eq(b, budget))
    }
    pub fn preserves_pause_turn(&self) -> bool {
        self.0.preserve_pause_turn
    }
    pub fn max_output_tokens(&self) -> Option<u32> {
        self.0.request.max_output_tokens
    }
    /// An independent copy is admitted before Clone allocates any payload.
    pub fn try_to_builder(&self) -> Result<RequestBuilder, BudgetExceeded> {
        let claim = reserve(
            self.budget(),
            request_items(self),
            request_bytes(self, true),
        )?;
        Ok(RequestBuilder {
            allocation: RequestAllocation {
                request: self.0.request.clone(),
                claim,
                preserve_pause_turn: self.0.preserve_pause_turn,
            },
        })
    }
    /// Moving the unique actual allocation requires no independent copy.
    pub fn into_builder(self) -> Result<RequestBuilder, BudgetExceeded> {
        match Arc::try_unwrap(self.0) {
            Ok(allocation) => Ok(RequestBuilder { allocation }),
            Err(shared) => Self(shared, None, None).try_to_builder(),
        }
    }
}

/// Non-Clone mutable actual owner. Only concrete, prepaid edits are exposed.
#[derive(Debug)]
pub struct RequestBuilder {
    allocation: RequestAllocation,
}
impl Deref for RequestBuilder {
    type Target = ConversationRequest;
    fn deref(&self) -> &Self::Target {
        &self.allocation.request
    }
}
impl RequestBuilder {
    /// Text used in place of an omitted prefix of an attachment list.
    pub const IMAGE_OMISSION: &'static str = "(earlier image omitted due to request limits)";

    /// A native ACP display copy belongs in the transcript, never in model
    /// input. Check before copying: request construction strips display IDs.
    pub fn is_compaction_display_copy(source: &[ConversationItem], index: usize) -> bool {
        let Some(ConversationItem::Assistant(a)) = source.get(index) else {
            return false;
        };
        let Some(display) = &a.display else {
            return false;
        };
        if !a.tool_calls.is_empty() || a.phase.is_some() || display.stream.is_some() {
            return false;
        }
        if let Some(kind) = display.fallback {
            return kind == crate::NativeFallbackKind::CompactionSummary;
        }

        // Before fallback kinds were persisted, native fallbacks had a
        // reserved ID. Concurrent deliveries can be spliced into the
        // envelope at commit, but a new prompt or response ends the search.
        let Some(id) = display.id.strip_prefix("fallback-") else {
            return false;
        };
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                14 => b == b'7',
                _ => b.is_ascii_hexdigit(),
            })
        {
            return false;
        }
        let Some(body) = a.content.strip_prefix("Compaction completed.\n\n") else {
            return false;
        };
        for item in source[..index].iter().rev() {
            match item {
                ConversationItem::SystemReminder(r) if r.compaction_summary => {
                    return !body.is_empty()
                        && r.content
                            .strip_prefix(crate::CONTINUATION_PREFIX)
                            .is_some_and(|s| s.trim() == body);
                }
                ConversationItem::SystemReminder(_)
                | ConversationItem::SessionMeta(_)
                | ConversationItem::Route(_)
                | ConversationItem::BackgroundTaskNotice(_)
                | ConversationItem::AgentMessage(_) => {}
                _ => return false,
            }
        }
        false
    }

    pub fn selected_indices<'a>(
        source: &'a [ConversationItem],
        excluded: &'a BTreeSet<u64>,
    ) -> impl Iterator<Item = usize> + Clone + 'a {
        let mut skipping = false;
        source
            .iter()
            .enumerate()
            .filter(move |(index, item)| {
                if let ConversationItem::User(u) = item {
                    skipping = u.prompt_index.is_some_and(|i| excluded.contains(&i));
                }
                matches!(
                    item,
                    ConversationItem::System(_)
                        | ConversationItem::SessionMeta(_)
                        | ConversationItem::Route(_)
                ) || (!skipping && !Self::is_compaction_display_copy(source, *index))
            })
            .map(|(index, _)| index)
    }

    /// Compatibility adoption pays retained storage; earlier DTO production is
    /// deliberately not a claim of preallocation admission.
    pub fn adopt(
        request: ConversationRequest,
        budget: Option<&Arc<ContentBudget>>,
    ) -> Result<Self, BudgetExceeded> {
        let claim = reserve(
            budget,
            request_items(&request),
            request_bytes(&request, false),
        )?;
        Ok(Self {
            allocation: RequestAllocation {
                request,
                claim,
                preserve_pause_turn: false,
            },
        })
    }
    /// Transfer a temporary projection reservation to the immutable request.
    /// Reconcile actual capacities without double charging the retained rows.
    pub fn adopt_projected(
        request: ConversationRequest,
        mut scratch: Option<ContentReservation>,
    ) -> Result<Self, BudgetExceeded> {
        if let Some(credit) = scratch.as_mut() {
            let items = request_items(&request);
            let bytes = request_bytes(&request, false);
            let additional_items = items.saturating_sub(credit.items());
            let additional_bytes = bytes.saturating_sub(credit.bytes());
            if additional_items != 0 || additional_bytes != 0 {
                let mut extra = credit
                    .budget()
                    .try_reserve(additional_items, additional_bytes)?;
                credit.merge_owned(&mut extra)?;
            }
            drop(credit.split(credit.items() - items, credit.bytes() - bytes)?);
        }
        Ok(Self {
            allocation: RequestAllocation {
                request,
                claim: scratch,
                preserve_pause_turn: false,
            },
        })
    }

    /// Native chat construction. Select and size borrowed source rows before the
    /// first independent history/extension/model/path/cache allocation.
    pub fn copy_model_context(
        source: &[ConversationItem],
        excluded: &BTreeSet<u64>,
        provider_scope: ProviderScope,
        tools: Vec<ToolSpec>,
        extension: &str,
        session: Option<&Path>,
        budget: Option<&Arc<ContentBudget>>,
    ) -> Result<Self, BudgetExceeded> {
        let selected = || Self::selected_indices(source, excluded).map(|index| &source[index]);
        let count = selected().count();
        let has_system = matches!(selected().next(), Some(ConversationItem::System(_)));
        let insert = !extension.is_empty() && !has_system;
        let count = count + usize::from(insert);
        let mut bytes = allocation_bytes() + count.saturating_mul(size_of::<ConversationItem>());
        for (index, item) in selected().enumerate() {
            bytes = bytes.saturating_add(crate::item_heap_bytes(item, true));
            if index == 0 && has_system && !extension.is_empty() {
                if let ConversationItem::System(system) = item {
                    bytes = bytes.saturating_add(
                        extension.len() + if system.content.is_empty() { 0 } else { 2 },
                    );
                }
            }
        }
        if insert {
            bytes = bytes.saturating_add(extension.len());
        }
        bytes = bytes
            .saturating_add(tools_bytes(&tools, tools.capacity(), false))
            .saturating_add(scope_bytes(&provider_scope, false))
            .saturating_add(provider_scope.model.len());
        let image_path = session.filter(|p| p.file_name().and_then(|n| n.to_str()).is_some());
        bytes =
            bytes.saturating_add(image_path.map_or(0, |p| p.as_os_str().len().saturating_add(7)));
        let claim = reserve(budget, 1 + count + tools.len(), bytes)?;
        let mut items = Vec::with_capacity(count);
        if insert {
            items.push(ConversationItem::system(extension.to_owned()));
        }
        for (index, item) in selected().enumerate() {
            let mut item = if index == 0 && has_system && !extension.is_empty() {
                let ConversationItem::System(system) = item else {
                    unreachable!()
                };
                let mut content = String::with_capacity(
                    system.content.len()
                        + extension.len()
                        + if system.content.is_empty() { 0 } else { 2 },
                );
                content.push_str(&system.content);
                if !system.content.is_empty() {
                    content.push_str("\n\n");
                }
                content.push_str(extension);
                ConversationItem::system(content)
            } else {
                item.clone()
            };
            if let ConversationItem::Assistant(a) = &mut item {
                a.display = None;
            }
            items.push(item);
        }
        let mut request = ConversationRequest::new(provider_scope, items, tools);
        request.image_root = image_path.map(|p| {
            let mut name = std::ffi::OsString::with_capacity(p.as_os_str().len() + 7);
            name.push(p);
            name.push(".images");
            name.into()
        });
        Ok(Self {
            allocation: RequestAllocation {
                request,
                claim,
                preserve_pause_turn: false,
            },
        })
    }
    /// A summary must distinguish a provider pause from a completed handoff.
    /// This policy travels with the allocation, never with the serialized DTO.
    pub fn preserve_pause_turn(&mut self) {
        self.allocation.preserve_pause_turn = true;
    }

    pub fn freeze(self) -> RequestPayload {
        RequestPayload(Arc::new(self.allocation), None, None)
    }
    /// Shorten a text result on this request only. Reuse the admitted allocation
    /// so the original capacity stays covered by the request's reservation.
    pub fn shorten_tool_result(&mut self, row: usize, replacement: &str) -> bool {
        let Some(ConversationItem::ToolResult(result)) = self.allocation.request.items.get_mut(row)
        else {
            return false;
        };
        if !result.images.is_empty() || replacement.len() >= result.content.len() {
            return false;
        }
        result.content.clear();
        result.content.push_str(replacement);
        true
    }
    /// Omit the oldest attachments in one request row, keeping its text and
    /// the order of the remaining attachments. The image vector keeps its capacity.
    pub fn omit_image_prefix(&mut self, row: usize, count: usize) -> Result<(), BudgetExceeded> {
        const MARKER: &str = RequestBuilder::IMAGE_OMISSION;
        let content = match &self.items[row] {
            ConversationItem::User(u) => &u.content,
            ConversationItem::ToolResult(t) => &t.content,
            _ => unreachable!("expected an image-bearing row"),
        };
        let bytes = content.len() + usize::from(!content.is_empty()) + MARKER.len();
        self.admit(0, bytes)?;
        let (content, images) = match &mut self.allocation.request.items[row] {
            ConversationItem::User(u) => (&mut u.content, &mut u.images),
            ConversationItem::ToolResult(t) => (&mut t.content, &mut t.images),
            _ => unreachable!("expected an image-bearing row"),
        };
        let retired = content.capacity()
            + images[..count]
                .iter()
                .map(image_text_capacity)
                .sum::<usize>();
        images.drain(..count);
        let mut next = String::with_capacity(bytes);
        if !content.is_empty() {
            next.push_str(content);
            next.push('\n');
        }
        next.push_str(MARKER);
        *content = next;
        self.retire_bytes(retired);
        Ok(())
    }
    fn admit(&mut self, items: usize, bytes: usize) -> Result<(), BudgetExceeded> {
        if let Some(claim) = &mut self.allocation.claim {
            let mut extra = claim.budget().try_reserve(items, bytes)?;
            claim.merge_owned(&mut extra)?;
        }
        Ok(())
    }
    // Called only after the corresponding String/Vec has actually dropped.
    // All allocating edits are private and their old capacity was admitted by
    // copy/adopt or a preceding edit; this split cannot request new quota.
    fn retire_bytes(&mut self, bytes: usize) {
        if let Some(claim) = &mut self.allocation.claim {
            drop(
                claim
                    .split(0, bytes)
                    .expect("retired request storage was already paid"),
            );
        }
    }
    fn refund_removed(&mut self, old_items: usize, old_bytes: usize) {
        let items = old_items - request_items(self);
        let bytes = old_bytes - request_bytes(self, false);
        if let Some(claim) = &mut self.allocation.claim {
            drop(
                claim
                    .split(items, bytes)
                    .expect("removed summary storage was admitted"),
            );
        }
    }

    /// Only delete rows here. The chat actor repairs incomplete groups before
    /// projection, so a summary never needs to synthesize tool results in place.
    pub fn retain_summary_source(&mut self, keep: impl FnMut(&ConversationItem) -> bool) {
        let old = (request_items(self), request_bytes(self, false));
        let rows = &mut self.allocation.request.items;
        rows.retain(keep);
        while matches!(rows.last(), Some(ConversationItem::Reasoning(_)))
            || matches!(rows.last(), Some(ConversationItem::Assistant(a)) if !a.tool_calls.is_empty())
        {
            rows.pop();
        }
        self.refund_removed(old.0, old.1);
    }

    /// Consume a prepaid projection or the previous attempt. Retire removed
    /// storage first, then admit the instruction, any new system row and the
    /// entire replacement vector before allocating them.
    pub fn into_summary(
        mut self,
        include_tools: bool,
        system: Option<&str>,
        prompt: &str,
        replace_prompt: bool,
    ) -> Result<Self, BudgetExceeded> {
        let old = (request_items(&self), request_bytes(&self, false));
        let request = &mut self.allocation.request;
        if replace_prompt {
            debug_assert!(matches!(
                request.items.last(),
                Some(ConversationItem::User(_))
            ));
            request.items.pop();
        }
        if system.is_some() {
            request
                .items
                .retain(|r| !matches!(r, ConversationItem::System(_)));
        }
        if !include_tools {
            request.tools = Vec::new();
        }
        request.tool_choice = ToolChoice::None;
        self.refund_removed(old.0, old.1);
        let count = 1 + usize::from(system.is_some());
        let size = self.items.len() + count;
        let old_capacity = self.items.capacity();
        let growth = if size > old_capacity {
            size * size_of::<ConversationItem>()
        } else {
            0
        };
        self.admit(
            count,
            growth
                .saturating_add(prompt.len())
                .saturating_add(system.map_or(0, str::len)),
        )?;
        if size > old_capacity {
            let mut rows = Vec::with_capacity(size);
            rows.append(&mut self.allocation.request.items);
            self.allocation.request.items = rows;
            self.retire_bytes(old_capacity * size_of::<ConversationItem>());
        }
        if let Some(system) = system {
            self.allocation
                .request
                .items
                .insert(0, ConversationItem::system(system));
        }
        self.allocation
            .request
            .items
            .push(ConversationItem::user(prompt));
        Ok(self)
    }

    /// Replace a request-only projection, transferring the existing claim
    /// and admitting the net growth before publishing the new layout.
    pub fn replace_projected_items(
        &mut self,
        items: Vec<ConversationItem>,
    ) -> Result<(), BudgetExceeded> {
        let size = |rows: &Vec<ConversationItem>| {
            rows.capacity()
                .saturating_mul(size_of::<ConversationItem>())
                .saturating_add(
                    rows.iter()
                        .map(|i| crate::item_heap_bytes(i, false))
                        .sum::<usize>(),
                )
        };
        let old = size(&self.items);
        let new = size(&items);
        let n = self.items.len();
        let count = items.len();
        self.admit(count.saturating_sub(n), new.saturating_sub(old))?;
        self.allocation.request.items = items;
        if let Some(claim) = &mut self.allocation.claim {
            drop(
                claim
                    .split(n.saturating_sub(count), old.saturating_sub(new))
                    .expect("prior request rows were admitted"),
            );
        }
        Ok(())
    }
    pub fn append_user_attachments(
        &mut self,
        prompt_index: u64,
        blocks: &[String],
    ) -> Result<Option<usize>, BudgetExceeded> {
        if blocks.is_empty() {
            return Ok(None);
        }
        let mut matches = self.items.iter().enumerate().filter(|(_, item)| matches!(item, ConversationItem::User(u) if u.prompt_index == Some(prompt_index)));
        let Some((index, _)) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Ok(None);
        }
        let ConversationItem::User(user) = &self.items[index] else {
            unreachable!()
        };
        let retired = user.content.capacity();
        let bytes = blocks.iter().fold(
            user.content
                .len()
                .saturating_add(2 + (blocks.len() - 1) * 2),
            |n, b| n.saturating_add(b.len()),
        );
        self.admit(0, bytes)?;
        let ConversationItem::User(user) = &mut self.allocation.request.items[index] else {
            unreachable!()
        };
        let mut next = String::with_capacity(bytes);
        next.push_str(&user.content);
        next.push_str("\n\n");
        for (i, block) in blocks.iter().enumerate() {
            if i != 0 {
                next.push_str("\n\n");
            }
            next.push_str(block);
        }
        user.content = next;
        self.retire_bytes(retired);
        Ok(Some(index))
    }
    pub fn filter_images(&mut self, accepts: bool) -> Result<bool, BudgetExceeded> {
        if accepts {
            return Ok(false);
        }
        let bytes = self
            .items
            .iter()
            .filter_map(omission)
            .fold(0usize, |n, (content, line)| {
                n.saturating_add(content.len() + line.len() + usize::from(!content.is_empty()))
            });
        if bytes == 0 {
            return Ok(false);
        }
        let retired = self
            .items
            .iter()
            .filter(|item| omission(item).is_some())
            .map(|item| match item {
                ConversationItem::User(u) => u
                    .content
                    .capacity()
                    .saturating_add(image_storage(&u.images)),
                ConversationItem::ToolResult(t) => t
                    .content
                    .capacity()
                    .saturating_add(image_storage(&t.images)),
                _ => 0,
            })
            .sum();
        self.admit(0, bytes)?;
        for item in &mut self.allocation.request.items {
            let Some((content, line)) = omission(item) else {
                continue;
            };
            let mut next = String::with_capacity(
                content.len() + line.len() + usize::from(!content.is_empty()),
            );
            next.push_str(content);
            if !content.is_empty() {
                next.push('\n');
            }
            next.push_str(line);
            match item {
                ConversationItem::User(u) => {
                    u.content = next;
                    u.images = vec![];
                }
                ConversationItem::ToolResult(t) => {
                    t.content = next;
                    t.images = vec![];
                }
                _ => unreachable!(),
            }
        }
        self.retire_bytes(retired);
        Ok(true)
    }
    pub fn set_route(&mut self, scope: &ProviderScope) -> Result<(), BudgetExceeded> {
        if self.provider_scope == *scope && self.model == scope.model {
            return Ok(());
        }
        let retired =
            scope_bytes(&self.provider_scope, false).saturating_add(self.model.capacity());
        self.admit(
            0,
            scope_bytes(scope, true).saturating_add(scope.model.len()),
        )?;
        self.allocation.request.provider_scope = scope.clone();
        self.allocation.request.model = scope.model.clone();
        self.retire_bytes(retired);
        Ok(())
    }
    /// Attach cache controls, admitting replacement strings before copying them.
    pub fn set_prompt_cache(
        &mut self,
        key: Option<&str>,
        session_id: Option<&str>,
        options: crate::PromptCacheWireOptions,
    ) -> Result<(), BudgetExceeded> {
        let replace_key = self.prompt_cache_key.as_deref() != key;
        let replace_session_id = self.prompt_cache_session_id.as_deref() != session_id;
        if replace_key || replace_session_id {
            let key_bytes = key.filter(|_| replace_key).map_or(0, str::len);
            let session_bytes = session_id
                .filter(|_| replace_session_id)
                .map_or(0, str::len);
            self.admit(0, key_bytes.saturating_add(session_bytes))?;
            let request = &mut self.allocation.request;
            let mut retired = 0usize;
            if replace_key {
                retired = request
                    .prompt_cache_key
                    .as_ref()
                    .map_or(0, String::capacity);
                request.prompt_cache_key = key.map(str::to_owned);
            }
            if replace_session_id {
                retired = retired.saturating_add(
                    request
                        .prompt_cache_session_id
                        .as_ref()
                        .map_or(0, String::capacity),
                );
                request.prompt_cache_session_id = session_id.map(str::to_owned);
            }
            self.retire_bytes(retired);
        }
        self.allocation.request.prompt_cache_options = Some(options);
        Ok(())
    }
    pub fn set_reasoning_effort(
        &mut self,
        effort: &str,
        adaptive: bool,
    ) -> Result<(), BudgetExceeded> {
        if matches!((&self.reasoning,adaptive),(ReasoningRequest::Effort(current),false)|(ReasoningRequest::MessagesAdaptive{effort:current},true) if current==effort)
        {
            return Ok(());
        }
        let retired = reasoning_bytes(&self.reasoning, false);
        self.admit(0, effort.len())?;
        self.allocation.request.reasoning = if adaptive {
            ReasoningRequest::MessagesAdaptive {
                effort: effort.to_owned(),
            }
        } else {
            ReasoningRequest::Effort(effort.to_owned())
        };
        self.retire_bytes(retired);
        Ok(())
    }
    pub fn set_reasoning(&mut self, reasoning: &ReasoningRequest) -> Result<(), BudgetExceeded> {
        if self.reasoning == *reasoning {
            return Ok(());
        }
        let retired = reasoning_bytes(&self.reasoning, false);
        self.admit(0, reasoning_bytes(reasoning, true))?;
        self.allocation.request.reasoning = reasoning.clone();
        self.retire_bytes(retired);
        Ok(())
    }
    /// Exact data-URL storage is admitted before encoding into its final String.
    /// Decoder/pixel scratch admission is a separate producer responsibility.
    pub fn set_fitted_image(
        &mut self,
        item: usize,
        image: usize,
        fitted: &crate::FittedImage,
    ) -> Result<(), BudgetExceeded> {
        use base64::Engine as _;
        let bytes = 5usize
            .saturating_add(fitted.mime.len())
            .saturating_add(8)
            .saturating_add(fitted.bytes.len().div_ceil(3).saturating_mul(4));
        self.admit(0, bytes)?;
        let mut url = String::with_capacity(bytes);
        url.push_str("data:");
        url.push_str(fitted.mime);
        url.push_str(";base64,");
        base64::engine::general_purpose::STANDARD.encode_string(&fitted.bytes, &mut url);
        let images = match &mut self.allocation.request.items[item] {
            ConversationItem::User(u) => &mut u.images,
            ConversationItem::ToolResult(t) => &mut t.images,
            _ => unreachable!("image position belongs to an image-bearing row"),
        };
        let retired = image_text_capacity(&images[image]);
        images[image] = crate::ImageRef::Url { url };
        self.retire_bytes(retired);
        Ok(())
    }
    pub fn set_parallel_tool_calls(&mut self, parallel: Option<bool>) {
        self.allocation.request.parallel_tool_calls = parallel;
    }
    pub fn set_max_output_tokens(&mut self, max_output_tokens: Option<u32>) {
        self.allocation.request.max_output_tokens = max_output_tokens;
    }
    /// Change tool selection, admitting storage for the new name before copying it.
    pub fn set_tool_choice(&mut self, choice: &ToolChoice) -> Result<(), BudgetExceeded> {
        if self.tool_choice == *choice {
            return Ok(());
        }
        let retired = tool_choice_bytes(&self.tool_choice, false);
        self.admit(0, tool_choice_bytes(choice, true))?;
        self.allocation.request.tool_choice = choice.clone();
        self.retire_bytes(retired);
        Ok(())
    }
}
fn image_text_capacity(image: &crate::ImageRef) -> usize {
    match image {
        crate::ImageRef::Path { path } => path.capacity(),
        crate::ImageRef::Url { url } => url.capacity(),
    }
}
fn image_storage(images: &Vec<crate::ImageRef>) -> usize {
    images
        .capacity()
        .saturating_mul(size_of::<crate::ImageRef>())
        .saturating_add(images.iter().map(image_text_capacity).sum::<usize>())
}
fn omission(item: &ConversationItem) -> Option<(&str, &'static str)> {
    match item {
        ConversationItem::User(u) if !u.images.is_empty() => {
            Some((&u.content, "(image omitted: model does not support images)"))
        }
        ConversationItem::ToolResult(t) if !t.images.is_empty() => Some((
            &t.content,
            "(tool image omitted: model does not support images)",
        )),
        _ => None,
    }
}
fn reserve(
    budget: Option<&Arc<ContentBudget>>,
    items: usize,
    bytes: usize,
) -> Result<Option<ContentReservation>, BudgetExceeded> {
    budget.map(|b| b.try_reserve(items, bytes)).transpose()
}
fn allocation_bytes() -> usize {
    size_of::<RequestAllocation>() + 2 * size_of::<usize>()
}
fn text(s: &String, copy: bool) -> usize {
    if copy {
        s.len()
    } else {
        s.capacity()
    }
}
fn scope_bytes(s: &ProviderScope, copy: bool) -> usize {
    text(&s.model, copy).saturating_add(text(&s.provider_id, copy))
}
fn reasoning_bytes(r: &ReasoningRequest, copy: bool) -> usize {
    match r {
        ReasoningRequest::Effort(s) | ReasoningRequest::MessagesAdaptive { effort: s } => {
            text(s, copy)
        }
        _ => 0,
    }
}
fn tool_choice_bytes(choice: &ToolChoice, copy: bool) -> usize {
    match choice {
        ToolChoice::Named(name) => text(name, copy),
        ToolChoice::Auto | ToolChoice::None => 0,
    }
}
fn tools_bytes(tools: &[ToolSpec], capacity: usize, copy: bool) -> usize {
    capacity
        .saturating_mul(size_of::<ToolSpec>())
        .saturating_add(
            tools
                .iter()
                .map(|t| {
                    text(&t.name, copy)
                        .saturating_add(text(&t.description, copy))
                        .saturating_add(crate::storage::value_bytes(&t.parameters, copy))
                })
                .sum::<usize>(),
        )
}
fn request_items(r: &ConversationRequest) -> usize {
    1 + r.items.len() + r.tools.len()
}
fn request_bytes(r: &ConversationRequest, copy: bool) -> usize {
    allocation_bytes()
        .saturating_add(
            (if copy {
                r.items.len()
            } else {
                r.items.capacity()
            })
            .saturating_mul(size_of::<ConversationItem>()),
        )
        .saturating_add(
            r.items
                .iter()
                .map(|i| crate::item_heap_bytes(i, copy))
                .sum::<usize>(),
        )
        .saturating_add(tools_bytes(
            &r.tools,
            if copy {
                r.tools.len()
            } else {
                r.tools.capacity()
            },
            copy,
        ))
        .saturating_add(text(&r.model, copy))
        .saturating_add(scope_bytes(&r.provider_scope, copy))
        .saturating_add(r.prompt_cache_key.as_ref().map_or(0, |s| text(s, copy)))
        .saturating_add(
            r.prompt_cache_session_id
                .as_ref()
                .map_or(0, |s| text(s, copy)),
        )
        .saturating_add(r.image_root.as_ref().map_or(0, |p| {
            if copy {
                p.as_os_str().len()
            } else {
                p.capacity()
            }
        }))
        .saturating_add(reasoning_bytes(&r.reasoning, copy))
        .saturating_add(tool_choice_bytes(&r.tool_choice, copy))
}

impl std::fmt::Debug for RequestAllocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.request.fmt(f)
    }
}

impl PartialEq for RequestPayload {
    fn eq(&self, other: &Self) -> bool {
        self.0.request == other.0.request
    }
}
impl Eq for RequestPayload {}

impl serde::Serialize for RequestPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.0.request, serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_scratch_transfers_exact_capacity_and_unwinds_on_shortfall() {
        let make = || {
            ConversationRequest::new(
                ProviderScope::new(crate::ApiBackend::Responses, "test", "m"),
                vec![ConversationItem::user("evidence")],
                vec![],
            )
        };
        let n = request_bytes(&make(), false);
        let budget = ContentBudget::new(6, n + 16);
        for bytes in [n - 1, n + 16] {
            let claim = budget.try_reserve(4, bytes).unwrap();
            let builder = RequestBuilder::adopt_projected(make(), Some(claim)).unwrap();
            assert_eq!(budget.snapshot().bytes, n);
            assert_eq!(budget.snapshot().items, 2);
            drop(builder);
            assert_eq!(budget.snapshot().bytes, 0);
        }
        let hold = budget.try_reserve(0, 17).unwrap();
        let claim = budget.try_reserve(4, n - 1).unwrap();
        assert!(RequestBuilder::adopt_projected(make(), Some(claim)).is_err());
        assert_eq!(budget.snapshot().bytes, 17);
        drop(hold);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[test]
    fn compact_projection_moves_storage_and_releases_quota_even_on_failure() {
        let raw = ConversationRequest::new(
            ProviderScope::new(crate::ApiBackend::Responses, "test", "m"),
            vec![ConversationItem::user("x".repeat(64 * 1024))],
            vec![],
        );
        let budget = ContentBudget::new(4, 80 * 1024);
        let builder = RequestBuilder::adopt(raw, Some(&budget)).unwrap();
        let ConversationItem::User(user) = &builder.items[0] else {
            panic!()
        };
        let ptr = user.content.as_ptr();
        let summary = builder.into_summary(true, None, "summary", false).unwrap();
        assert!(
            matches!(&summary.items[0], ConversationItem::User(u) if u.content.as_ptr() == ptr)
        );
        assert_eq!(budget.snapshot().bytes, request_bytes(&summary, false));
        assert_eq!(budget.snapshot().items, request_items(&summary));
        assert!(summary
            .into_summary(true, None, &"y".repeat(64 * 1024), true)
            .is_err());
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[test]
    fn compact_filter_releases_credit_before_prompt_and_retry_reuses_the_slot() {
        let raw = ConversationRequest::new(
            ProviderScope::new(crate::ApiBackend::Responses, "test", "m"),
            vec![
                ConversationItem::user("keep"),
                ConversationItem::user("x".repeat(4096)),
            ],
            vec![],
        );
        let budget = ContentBudget::new(request_items(&raw), request_bytes(&raw, false));
        let mut b = RequestBuilder::adopt(raw, Some(&budget)).unwrap();
        b.retain_summary_source(
            |item| matches!(item,ConversationItem::User(u) if u.content=="keep"),
        );
        let b = b
            .into_summary(true, None, &"z".repeat(4096), false)
            .unwrap();
        let b = b.into_summary(true, None, &"r".repeat(4096), true).unwrap();
        assert_eq!(budget.snapshot().items, request_items(&b));
        assert_eq!(budget.snapshot().bytes, request_bytes(&b, false));
        assert_eq!(b.items.len(), 2);
        drop(b);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn pause_policy_survives_rebuilding_without_changing_the_request() {
        let raw = ConversationRequest::new(
            ProviderScope::new(crate::ApiBackend::Messages, "test", "m"),
            vec![ConversationItem::user("same payload")],
            vec![],
        );
        let normal = RequestPayload::from(raw.clone());
        let mut builder = RequestBuilder::adopt(raw, None).unwrap();
        builder.preserve_pause_turn();
        let summary = builder.freeze();
        assert!(!normal.preserves_pause_turn());
        for req in [
            summary.clone(),
            summary.clone().into_builder().unwrap().freeze(),
            summary.try_to_builder().unwrap().freeze(),
        ] {
            assert!(req.preserves_pause_turn());
            assert_eq!(*req, *normal);
        }
    }

    #[test]
    fn named_tool_replacement_is_admitted_before_the_old_name_is_released() {
        let provider = ProviderScope::new(crate::ApiBackend::ChatCompletions, "aa", "m");
        let old_choice = crate::ToolChoice::Named("respond_approval".into());
        let base_budget = ContentBudget::new(4, 1024);
        let builder = RequestBuilder::copy_model_context(
            &[],
            &BTreeSet::new(),
            provider.clone(),
            vec![],
            "",
            None,
            Some(&base_budget),
        )
        .unwrap();
        let base_bytes = base_budget.snapshot().bytes;
        drop(builder);

        let budget = ContentBudget::new(4, base_bytes + 16 + 3);
        let mut builder = RequestBuilder::copy_model_context(
            &[],
            &BTreeSet::new(),
            provider,
            vec![],
            "",
            None,
            Some(&budget),
        )
        .unwrap();
        let base = budget.snapshot();
        builder.set_tool_choice(&old_choice).unwrap();
        builder.set_tool_choice(&old_choice).unwrap();
        let with_choice = budget.snapshot();
        assert_eq!(with_choice.bytes, base.bytes + 16);
        assert_eq!(with_choice.items, base.items);

        let too_large = crate::ToolChoice::Named("long".into());
        assert_eq!(
            builder
                .set_tool_choice(&too_large)
                .unwrap_err()
                .requested_bytes,
            4
        );
        assert_eq!(builder.tool_choice, old_choice);
        assert_eq!(budget.snapshot(), with_choice);

        builder
            .set_tool_choice(&crate::ToolChoice::Named("new".into()))
            .unwrap();
        assert_eq!(budget.snapshot().bytes, base.bytes + 3);
        builder.set_tool_choice(&crate::ToolChoice::None).unwrap();
        assert_eq!(builder.tool_choice, crate::ToolChoice::None);
        assert_eq!(budget.snapshot(), base);
        drop(builder);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn independent_named_tool_copy_admits_its_own_storage_and_releases_it_on_drop() {
        let mut request = ConversationRequest::new(
            ProviderScope::new(crate::ApiBackend::ChatCompletions, "aa", "m"),
            vec![],
            vec![],
        );
        let base = request_bytes(&request, false);
        let mut name = String::with_capacity(64);
        name.push_str("respond_approval");
        let capacity = name.capacity();
        request.tool_choice = crate::ToolChoice::Named(name);
        let retained = base + capacity;
        let copied = base + 16;
        let budget = ContentBudget::new(4, retained + copied);
        let request = RequestBuilder::adopt(request, Some(&budget))
            .unwrap()
            .freeze();
        assert_eq!(budget.snapshot().bytes, retained);

        let last_byte = budget.try_reserve(0, 1).unwrap();
        assert!(request.try_to_builder().is_err());
        assert_eq!(budget.snapshot().bytes, retained + 1);
        drop(last_byte);
        let mut copy = request.try_to_builder().unwrap();
        assert_eq!(budget.snapshot().bytes, retained + copied);
        drop(request);
        assert_eq!(budget.snapshot().bytes, copied);

        copy.set_route(&ProviderScope::new(crate::ApiBackend::Responses, "bb", "n"))
            .unwrap();
        let request = copy.freeze();
        assert_eq!(
            request.tool_choice,
            crate::ToolChoice::Named("respond_approval".into())
        );
        assert_eq!(budget.snapshot().bytes, copied);
        drop(request);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn native_request_checked_filter_retires_actual_removed_image_storage() {
        let budget = ContentBudget::new(256, 1024 * 1024);
        let mut user = ConversationItem::user("body");
        if let ConversationItem::User(u) = &mut user {
            u.images.push(crate::ImageRef::Url {
                url: "https://example.com/".to_owned() + &"a".repeat(32768),
            });
        }
        let mut builder = RequestBuilder::adopt(
            ConversationRequest::new(
                ProviderScope::new(crate::ApiBackend::ChatCompletions, "aa", "m"),
                vec![user],
                vec![],
            ),
            Some(&budget),
        )
        .unwrap();
        let before = budget.snapshot();
        assert!(builder.filter_images(false).unwrap());
        assert!(budget.snapshot().bytes+32768<before.bytes,"removed actual image allocation must retire only after replacement: before={before:?} after={:?}",budget.snapshot());
        let current = budget.snapshot();
        builder
            .set_route(&ProviderScope::new(
                crate::ApiBackend::ChatCompletions,
                "bb",
                "n",
            ))
            .unwrap();
        assert_eq!(
            budget.snapshot(),
            current,
            "equal-capacity route replacement must not accumulate retired request strings"
        );
        drop(builder);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[cfg(test)]
mod prompt_cache_budget_tests {
    use super::*;
    use crate::{ApiBackend, PromptCacheWireOptions};

    #[test]
    fn pc_wire_budget() {
        let req = ConversationRequest::new(
            ProviderScope::new(ApiBackend::Responses, "aa", "m"),
            vec![],
            vec![],
        );
        let base = request_bytes(&req, false);
        let key = "old-key";
        let session = "old-session";
        let available = base + key.len() + session.len() + 8;
        let budget = ContentBudget::new(4, available);
        let mut builder = RequestBuilder::adopt(req, Some(&budget)).unwrap();
        let options = PromptCacheWireOptions {
            enabled: true,
            send_prompt_cache_key: true,
            apply_messages_cache_control: false,
            openai_breakpoints: None,
        };
        builder
            .set_prompt_cache(Some(key), Some(session), options)
            .unwrap();
        let before = budget.snapshot();
        assert_eq!(before.bytes, base + key.len() + session.len());

        let mut disabled = options;
        disabled.enabled = false;
        assert!(builder
            .set_prompt_cache(
                Some("replacement-key"),
                Some("replacement-session"),
                disabled
            )
            .is_err());
        assert_eq!(builder.prompt_cache_key.as_deref(), Some(key));
        assert_eq!(builder.prompt_cache_session_id.as_deref(), Some(session));
        assert_eq!(builder.prompt_cache_options, Some(options));
        assert_eq!(budget.snapshot(), before);

        builder
            .set_prompt_cache(Some("new"), Some("id"), disabled)
            .unwrap();
        assert_eq!(budget.snapshot().bytes, base + 3 + 2);
        let request = builder.freeze();
        assert_eq!(request.prompt_cache_key.as_deref(), Some("new"));
        assert_eq!(request.prompt_cache_session_id.as_deref(), Some("id"));
        assert_eq!(request.prompt_cache_options, Some(disabled));
        assert_eq!(request_bytes(&request, true), base + 3 + 2);
        assert_eq!(request_bytes(&request, false), base + 3 + 2);
        drop(request);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
