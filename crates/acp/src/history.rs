//! Replay reads persisted display data and client blocks; it never invokes tools.
use crate::{AcpResult, ProtocolError, ProtocolFlavor};
use protocol::ConversationItem;
use serde_json::{json, Value};

pub enum ReplayStart {
    Start,
}

fn user_turn<'a>(
    user: &'a protocol::UserItem,
    native_turns: &'a std::collections::HashMap<u64, String>,
) -> Option<&'a str> {
    user.client_message
        .as_ref()
        .map(|meta| meta.message_id.as_str())
        .or_else(|| {
            (!user.interjection)
                .then(|| {
                    user.prompt_index
                        .and_then(|index| native_turns.get(&index).map(String::as_str))
                })
                .flatten()
        })
}

fn phase_prefix<'a>(published: &'a str, offset: usize, body: &str) -> Option<&'a str> {
    let start = offset.min(published.len());
    let end = start.saturating_add(body.len()).min(published.len());
    published
        .get(start..end)
        .filter(|prefix| body.starts_with(prefix))
}

fn matches_unpublished_phases(
    mut tail: &str,
    following: &[ConversationItem],
    origin: &protocol::NativeAssistantDisplay,
    public_text: &std::collections::HashMap<String, String>,
) -> bool {
    for item in following {
        let next = match item {
            ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_) => continue,
            ConversationItem::Assistant(next) if next.phase.is_some() => next,
            _ => break,
        };
        if !next.display.as_ref().is_some_and(|display| {
            display.source == origin.source
                && display.id != origin.id
                && display.stream.is_none()
                && !public_text.contains_key(&display.id)
        }) {
            break;
        }
        if next.content.starts_with(tail) {
            return true;
        }
        let Some(rest) = tail.strip_prefix(&next.content) else {
            break;
        };
        tail = rest;
    }
    false
}

fn starts_client_turn(user: &protocol::UserItem) -> bool {
    !user.interjection || user.client_message.is_some()
}

fn discard_conflicting_phase_text(
    following: &[ConversationItem],
    public_text: &mut std::collections::HashMap<String, String>,
    pending: &mut std::collections::VecDeque<(Value, Option<String>)>,
) {
    let mut conflicts = std::collections::HashSet::new();
    for (index, item) in following
        .iter()
        .take_while(
            |item| !matches!(item, ConversationItem::User(user) if starts_client_turn(user)),
        )
        .enumerate()
    {
        let ConversationItem::Assistant(assistant) = item else {
            continue;
        };
        let Some(display) = &assistant.display else {
            continue;
        };
        if let Some(span) = &display.stream {
            if public_text.get(&span.message_id).is_some_and(|published| {
                phase_prefix(published, span.byte_offset, &assistant.content).is_none()
            }) {
                conflicts.insert(span.message_id.as_str());
            }
        } else if let Some(published) = public_text.get(&display.id) {
            if assistant.content.is_empty() || published.len() <= assistant.content.len() {
                continue;
            }
            // An older first row may lack a phase. Only rebuild its overlong
            // public body if the trailing bytes match independently bound,
            // unpublished phase rows. Every native occurrence still replays.
            if assistant.phase.is_some()
                || published
                    .strip_prefix(&assistant.content)
                    .is_some_and(|tail| {
                        matches_unpublished_phases(
                            tail,
                            &following[index + 1..],
                            display,
                            public_text,
                        )
                    })
            {
                conflicts.insert(display.id.as_str());
            }
        }
    }
    if conflicts.is_empty() {
        return;
    }
    // Interleaved provider deltas need not follow final output-item order.
    // Rebuild only those messages from their committed native rows.
    pending.retain(|(update, id)| {
        !matches!(
            update["sessionUpdate"].as_str(),
            Some("agent_message" | "agent_message_chunk")
        ) || !id.as_deref().is_some_and(|id| conflicts.contains(id))
    });
    for id in conflicts {
        public_text.remove(id);
    }
}

/// Older phase rows only bound the first native row to the public display.
fn record_public_text(
    update: &mut Value,
    published: &mut String,
    legacy_body: Option<&str>,
) -> bool {
    if update["sessionUpdate"] == "agent_message" {
        published.clear();
    }
    let mut append = |block: &mut Value| {
        let Some(Value::String(chunk)) = block.get_mut("text") else {
            return true;
        };
        // Keep the journal's interleaved thoughts and text chunks, clipping
        // only bytes beyond the exact body this legacy row can establish.
        if let Some(suffix) = legacy_body
            .filter(|native| published.len().saturating_add(chunk.len()) > native.len())
            .and_then(|native| native.strip_prefix(published.as_str()))
        {
            if chunk.starts_with(suffix) {
                chunk.truncate(suffix.len());
                if chunk.is_empty() {
                    return false;
                }
            }
        }
        published.push_str(chunk);
        true
    };
    match &mut update["content"] {
        Value::Array(blocks) => {
            let was_empty = blocks.is_empty();
            blocks.retain_mut(append);
            was_empty || !blocks.is_empty()
        }
        block => append(block),
    }
}

fn flush_public(
    pending: &mut std::collections::VecDeque<(Value, Option<String>)>,
    updates: &mut Vec<Value>,
    id: Option<&str>,
    last: bool,
) {
    let matches = |record: &(Value, Option<String>)| {
        id.is_some_and(|id| {
            record.1.as_deref() == Some(id) || record.0["toolCallId"].as_str() == Some(id)
        })
    };
    let position = if last {
        pending.iter().rposition(matches)
    } else {
        pending.iter().position(matches)
    };
    let count = position.map(|index| index + 1).unwrap_or_else(|| {
        if id.is_none() && last {
            pending.len()
        } else {
            0
        }
    });
    for _ in 0..count {
        if let Some((update, _)) = pending.pop_front() {
            updates.push(update);
        }
    }
}

struct NativePositions<'a> {
    positions: &'a std::collections::HashMap<String, usize>,
    predecessors: &'a std::collections::HashMap<String, usize>,
    afters: &'a std::collections::HashMap<String, usize>,
}

fn flush_public_native(
    pending: &mut std::collections::VecDeque<(Value, Option<String>)>,
    updates: &mut Vec<Value>,
    id: Option<&str>,
    last: bool,
    locations: NativePositions<'_>,
    index: usize,
    repair: bool,
) -> AcpResult<()> {
    let NativePositions {
        positions,
        predecessors,
        afters,
    } = locations;
    let exact = id.is_some_and(|id| {
        pending.iter().any(|record| {
            record.1.as_deref() == Some(id) || record.0["toolCallId"].as_str() == Some(id)
        })
    });
    if repair {
        let lower = if exact {
            pending
                .iter()
                .rposition(|record| {
                    id.is_some_and(|id| {
                        record.1.as_deref() == Some(id)
                            || record.0["toolCallId"].as_str() == Some(id)
                    })
                })
                .map(|position| position + 1)
                .unwrap_or(0)
        } else {
            0
        };
        let mut uncertain = false;
        for record in pending.iter().skip(lower) {
            let key = record.1.as_deref().or(record.0["toolCallId"].as_str());
            if key.is_some_and(|id| {
                positions.get(id).is_some_and(|position| *position >= index)
                    || afters.get(id).is_some_and(|position| *position >= index)
                    || predecessors
                        .get(id)
                        .is_some_and(|position| *position > index)
            }) {
                break;
            }
            if matches!(
                record.0["sessionUpdate"].as_str(),
                Some("agent_thought" | "agent_thought_chunk" | "plan" | "plan_update")
            ) && !key.is_some_and(|id| predecessors.contains_key(id))
            {
                uncertain = true;
                break;
            }
        }
        if uncertain {
            return Err(ProtocolError::internal("history public predecessor order is ambiguous; resume without replay remains available"));
        }
    }
    if exact {
        flush_public(pending, updates, id, last);
        if !repair {
            return Ok(());
        }
        // A public thought may follow a retained body prefix but precede the
        // missing native suffix. Keep that verified producer order as well.
    }
    let key = |record: &(Value, Option<String>)| {
        record
            .1
            .clone()
            .or_else(|| record.0["toolCallId"].as_str().map(str::to_string))
    };
    // A successor stops the prefix even when it is a future thought whose
    // corresponding body is missing. No "last native item" inference is used.
    let boundary = pending.iter().position(|record| {
        key(record).is_some_and(|id| {
            positions
                .get(&id)
                .is_some_and(|position| *position >= index)
                || afters.get(&id).is_some_and(|position| *position >= index)
                || predecessors
                    .get(&id)
                    .is_some_and(|position| *position > index)
        })
    });
    let count = boundary.unwrap_or_else(|| {
        pending
            .iter()
            .rposition(|record| {
                key(record)
                    .and_then(|id| predecessors.get(&id))
                    .is_some_and(|position| *position <= index)
            })
            .map(|position| position + 1)
            .unwrap_or(0)
    });
    for _ in 0..count {
        if let Some((update, _)) = pending.pop_front() {
            updates.push(update);
        }
    }
    Ok(())
}

/// The final replay batch. Earlier bounded batches have already been written.
pub struct ReplayTicket {
    pub update_count: usize,
    pub(crate) outbox: crate::OrderedOutbox,
    pub(crate) tickets: Vec<crate::WriteTicket>,
    pub(crate) content: Option<Vec<protocol::ContentReservation>>,
}
impl ReplayTicket {
    pub async fn written(mut self) -> AcpResult<()> {
        self.outbox.barrier(&self.tickets).await?;
        self.content.take();
        Ok(())
    }
}
impl Drop for ReplayTicket {
    fn drop(&mut self) {
        if let Some(content) = self.content.take() {
            let outbox = self.outbox.clone();
            let tickets = self.tickets.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = outbox.barrier(&tickets).await;
                    drop(content);
                });
            }
        }
    }
}

pub struct HistoryProjector {
    flavor: ProtocolFlavor,
}
impl HistoryProjector {
    pub fn new(flavor: ProtocolFlavor) -> Self {
        Self { flavor }
    }

    pub async fn replay(
        &self,
        session: &crate::session::SessionCell,
        _cursor: ReplayStart,
    ) -> AcpResult<ReplayTicket> {
        session.replay(self.flavor).await
    }

    pub(crate) async fn reserve_snapshot(
        handle: &shell::SessionHandle,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> AcpResult<(protocol::ContentReservation, u64)> {
        let scan = budget.try_reserve(1, 8192).map_err(|_| budget_error())?;
        let snapshot = budget.snapshot();
        let remaining = snapshot.max_bytes.saturating_sub(snapshot.bytes);
        let native = handle
            .replay_allocation_bound(remaining)
            .await
            .map_err(ProtocolError::internal)?;
        if native > remaining {
            return Err(budget_error());
        }
        let path = handle.session_path();
        let (_, cap) = tokio::task::spawn_blocking(move || {
            chat::projection_replay_bound(&path, remaining - native)
        })
        .await
        .map_err(|_| ProtocolError::internal("history preflight failed"))?
        .map_err(content_error)?;
        let reservation = budget.try_reserve(1, native).map_err(|_| budget_error())?;
        drop(scan);
        Ok((reservation, cap))
    }

    pub(crate) async fn project(
        handle: &shell::SessionHandle,
        flavor: ProtocolFlavor,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        projection_cap: u64,
    ) -> AcpResult<(Vec<Value>, Vec<protocol::ContentReservation>)> {
        let bundle = handle
            .replay_history_bundle()
            .await
            .map_err(ProtocolError::internal)?;
        let items = bundle.items;
        let batch_by_end: std::collections::HashMap<usize, &chat::ToolBatchRecord> = bundle
            .tool_batches
            .iter()
            .map(|(idx, batch)| (*idx, batch))
            .collect();
        let mut assistant_batch_slots: Vec<Option<(&chat::ToolBatchRecord, usize)>> =
            vec![None; items.len()];
        let mut batch_windows: std::collections::HashMap<
            &str,
            (usize, Vec<usize>, &chat::ToolBatchRecord),
        > = std::collections::HashMap::new();
        for &(end_idx, ref batch) in &bundle.tool_batches {
            let window = chat::batch_assistant_indices(
                &items,
                |p| batch_by_end.contains_key(&p),
                end_idx,
                batch.assistant_count,
            )
            .map_err(|e| ProtocolError::internal(e.to_string()))?;
            for (offset, &pos) in window.iter().enumerate() {
                if assistant_batch_slots[pos].is_some() {
                    return Err(ProtocolError::internal("overlapping v4 tool batch window"));
                }
                assistant_batch_slots[pos] = Some((batch, offset));
            }
            if batch_windows
                .insert(batch.batch_id.as_str(), (end_idx, window, batch))
                .is_some()
            {
                return Err(ProtocolError::internal("duplicate v4 tool batch_id"));
            }
        }
        let mut binding_by_index: std::collections::HashMap<usize, &chat::ToolResultBinding> =
            std::collections::HashMap::new();
        for &(idx, ref binding) in &bundle.tool_result_bindings {
            if !matches!(items.get(idx), Some(ConversationItem::ToolResult(_))) {
                return Err(ProtocolError::internal(
                    "v4 tool result binding attached to non-tool_result",
                ));
            }
            let Some((_end_idx, window, batch)) = batch_windows.get(binding.batch_id.as_str())
            else {
                return Err(ProtocolError::internal(
                    "v4 tool result binding references unknown batch_id",
                ));
            };
            let Some(&asst_pos) = window.get(binding.assistant_offset) else {
                return Err(ProtocolError::internal(
                    "v4 tool result binding assistant_offset out of range",
                ));
            };
            let ConversationItem::Assistant(asst) = &items[asst_pos] else {
                return Err(ProtocolError::internal(
                    "v4 tool result binding assistant slot invalid",
                ));
            };
            let Some(call) = asst.tool_calls.get(binding.raw_index) else {
                return Err(ProtocolError::internal(
                    "v4 tool result binding raw_index out of range",
                ));
            };
            if call.id != binding.provider_call_id {
                return Err(ProtocolError::internal(
                    "v4 tool result binding provider_call_id mismatch",
                ));
            }
            let valid_entry = batch.entries.iter().any(|e| {
                e.assistant_offset == binding.assistant_offset
                    && e.raw_index == binding.raw_index
                    && e.selected
                    && e.display_id.as_deref() == Some(binding.display_id.as_str())
                    && e.provider_call_id == binding.provider_call_id
            });
            if !valid_entry {
                return Err(ProtocolError::internal(
                    "v4 tool result binding does not match batch entry",
                ));
            }
            binding_by_index.insert(idx, binding);
        }
        let store = chat::ClientContentStore::open(&handle.session_path())
            .map_err(|_| ProtocolError::internal("history content unavailable"))?;
        let epoch = handle
            .history_epoch()
            .await
            .map_err(ProtocolError::internal)?;
        let (persisted, mut reservations) = crate::projection::snapshot_budgeted(
            &handle.session_path(),
            epoch,
            flavor,
            projection_cap,
            &handle.cwd(),
            Some(budget.clone()),
        )
        .await?;
        let mut turns = std::collections::HashMap::<String, Vec<(Value, Option<String>)>>::new();
        let mut native_bindings = std::collections::HashMap::<(String, String, u64), Value>::new();
        let mut predecessor_ordinals = std::collections::HashMap::<(String, String), u64>::new();
        let mut public_text = std::collections::HashMap::<String, String>::new();
        let mut unbound = Vec::new();
        for record in persisted {
            if let Some(native) = record.native {
                if let Some(turn) = record.turn_id {
                    native_bindings.insert(
                        (
                            turn,
                            native["kind"].as_str().unwrap_or_default().to_string(),
                            native["ordinal"].as_u64().unwrap_or(0),
                        ),
                        native,
                    );
                }
                continue;
            }
            if let Some(turn) = record.turn_id {
                if matches!(
                    record.update["sessionUpdate"].as_str(),
                    Some(
                        "agent_message"
                            | "agent_message_chunk"
                            | "agent_thought"
                            | "agent_thought_chunk"
                            | "plan"
                            | "plan_update"
                    )
                ) {
                    if let (Some(key), Some(ordinal)) =
                        (record.display_id.as_ref(), record.before_assistant)
                    {
                        predecessor_ordinals.insert((turn.clone(), key.clone()), ordinal);
                    }
                }
                if record.covered_items.is_none() {
                    turns
                        .entry(turn)
                        .or_default()
                        .push((record.update, record.display_id));
                }
            } else {
                unbound.push(record.update);
            }
        }
        // Native prompts have a durable prompt-index association but no ACP
        // client-message metadata. Resolve those IDs in the same history epoch.
        let native_count = items
            .iter()
            .filter(|item| {
                matches!(item,
                    ConversationItem::User(user) if user.client_message.is_none()
                        && !user.interjection && user.prompt_index.is_some()
                )
            })
            .count();
        let _native_lookup_hold = if native_count == 0 {
            None
        } else {
            let bytes = native_count
                .saturating_mul(64)
                .saturating_add(turns.len().saturating_mul(128))
                .saturating_add(
                    turns
                        .keys()
                        .fold(0usize, |total, turn| total.saturating_add(turn.len())),
                )
                .saturating_add(8192);
            Some(budget.try_reserve(1, bytes).map_err(|_| budget_error())?)
        };
        let mut native_turns = std::collections::HashMap::<u64, String>::new();
        if native_count != 0 {
            let indexes: std::collections::HashSet<u64> = items
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::User(user)
                        if user.client_message.is_none() && !user.interjection =>
                    {
                        user.prompt_index
                    }
                    _ => None,
                })
                .collect();
            for turn in turns.keys() {
                let index = handle
                    .prompt_index_for_turn(turn, epoch)
                    .await
                    .map_err(ProtocolError::internal)?;
                if let Some(index) = index.filter(|index| indexes.contains(index)) {
                    if native_turns.insert(index, turn.clone()).is_some() {
                        return Err(ProtocolError::internal(
                            "history native turn association is ambiguous",
                        ));
                    }
                }
            }
        }
        let mut native_positions = std::collections::HashMap::new();
        let mut predecessor_positions = std::collections::HashMap::new();
        let mut after_positions = std::collections::HashMap::new();
        let mut verified_assistants = std::collections::HashMap::new();
        let mut bound_turn = String::new();
        let mut bound_assistant = 0u64;
        let mut bound_tool = 0u64;
        for (index, item) in items.iter().enumerate() {
            match item {
                ConversationItem::User(user) if starts_client_turn(user) => {
                    bound_turn = user_turn(user, &native_turns)
                        .unwrap_or_default()
                        .to_string();
                    bound_assistant = 0;
                    bound_tool = 0;
                }
                ConversationItem::User(_) => {}
                ConversationItem::Assistant(assistant) => {
                    if let Some(display) = &assistant.display {
                        native_positions.insert(display.id.clone(), index);
                        verified_assistants.insert((bound_turn.clone(), bound_assistant), index);
                    } else if let Some(binding) = native_bindings
                        .get(&(bound_turn.clone(), "assistant".into(), bound_assistant))
                        .filter(|binding| {
                            binding["digest"] == chat::assistant_projection_digest(assistant)
                        })
                    {
                        if let Some(id) = binding["displayId"].as_str() {
                            native_positions.insert(id.to_string(), index);
                        }
                        verified_assistants.insert((bound_turn.clone(), bound_assistant), index);
                    }
                    bound_assistant += 1;
                    if let Some((batch, assistant_offset)) = assistant_batch_slots[index] {
                        for (raw_index, _call) in assistant.tool_calls.iter().enumerate() {
                            if let Some(entry) = batch.entries.iter().find(|entry| {
                                entry.assistant_offset == assistant_offset
                                    && entry.raw_index == raw_index
                            }) {
                                if entry.selected {
                                    if let Some(id) = entry.display_id.as_deref() {
                                        native_positions.insert(id.to_string(), index);
                                    }
                                    bound_tool += 1;
                                }
                            }
                        }
                    } else {
                        for _ in &assistant.tool_calls {
                            if let Some(id) = native_bindings
                                .get(&(bound_turn.clone(), "tool".into(), bound_tool))
                                .and_then(|binding| binding["displayId"].as_str())
                            {
                                native_positions.insert(id.to_string(), index);
                            }
                            bound_tool += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        // A producer marker after the final bound native item also proves a
        // public update is later than it, even if the next sample never commits.
        // This is only a lower bound: it must not become a predecessor of a
        // different, unverified native item.
        for ((turn, key), ordinal) in &predecessor_ordinals {
            if let Some(index) = verified_assistants.get(&(turn.clone(), *ordinal)) {
                predecessor_positions.insert(key.clone(), *index);
            } else if let Some(previous) = ordinal
                .checked_sub(1)
                .and_then(|ordinal| verified_assistants.get(&(turn.clone(), ordinal)))
            {
                after_positions.insert(key.clone(), *previous);
            }
        }
        let mut updates = Vec::new();
        let mut pending_public = std::collections::VecDeque::<(Value, Option<String>)>::new();
        let mut current_turn = String::new();
        let mut assistant_ordinal = 0u64;
        let mut tool_ordinal = 0u64;
        let mut covered_tools = Vec::<Value>::new();
        let mut finished_tools = std::collections::HashSet::<String>::new();
        let journal = chat::ProjectionJournal::open(&handle.session_path())
            .map_err(|_| ProtocolError::internal("legacy display journal unavailable"))?;
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(handle.session_id()),
            history_epoch: epoch,
        };
        let mut tool_ids = std::collections::HashMap::<String, String>::new();
        let mut tool_names = std::collections::HashMap::<String, String>::new();
        let mut cross = crate::projection::CrossProjection::with_cwd(handle.cwd());
        let mut slot_results =
            std::collections::HashMap::<(usize, usize), &protocol::ToolResultItem>::new();
        let mut legacy_result_names = std::collections::HashMap::<usize, String>::new();
        for (&res_idx, binding) in &binding_by_index {
            let Some((_end_idx, window, _batch)) = batch_windows.get(binding.batch_id.as_str())
            else {
                continue;
            };
            let Some(&asst_pos) = window.get(binding.assistant_offset) else {
                continue;
            };
            if let ConversationItem::ToolResult(result) = &items[res_idx] {
                slot_results.insert((asst_pos, binding.raw_index), result);
            }
        }
        {
            let mut open_slots: std::collections::HashMap<
                &str,
                std::collections::VecDeque<(usize, usize)>,
            > = std::collections::HashMap::new();
            let mut saw_result = false;
            for (idx, item) in items.iter().enumerate() {
                match item {
                    ConversationItem::User(_) if !item.is_environment_context() => {
                        open_slots.clear();
                        saw_result = false;
                    }
                    ConversationItem::TurnAborted(_) => {
                        open_slots.clear();
                        saw_result = false;
                    }
                    ConversationItem::Assistant(assistant) => {
                        if saw_result {
                            open_slots.clear();
                            saw_result = false;
                        }
                        if assistant_batch_slots[idx].is_none() {
                            for (slot, call) in assistant.tool_calls.iter().enumerate() {
                                open_slots
                                    .entry(call.id.as_str())
                                    .or_default()
                                    .push_back((idx, slot));
                            }
                        }
                    }
                    ConversationItem::ToolResult(result)
                        if !binding_by_index.contains_key(&idx) =>
                    {
                        saw_result = true;
                        if let Some((asst_idx, slot)) = open_slots
                            .get_mut(result.tool_call_id.as_str())
                            .and_then(|queue| queue.pop_front())
                        {
                            slot_results.insert((asst_idx, slot), result);
                            if let ConversationItem::Assistant(asst) = &items[asst_idx] {
                                let (effective_name, _) = tools::resolve_persisted_tool_call(
                                    &asst.tool_calls[slot],
                                    Some(result),
                                );
                                legacy_result_names.insert(idx, effective_name);
                            }
                        }
                    }
                    ConversationItem::ToolResult(_) => {
                        saw_result = true;
                    }
                    _ => {}
                }
            }
        }
        for (index, item) in items.iter().enumerate() {
            if item.is_environment_context() {
                continue;
            }
            if let ConversationItem::User(user) = item {
                if starts_client_turn(user) {
                    flush_public(&mut pending_public, &mut updates, None, true);
                    assistant_ordinal = 0;
                    tool_ordinal = 0;
                    current_turn = user_turn(user, &native_turns)
                        .unwrap_or_default()
                        .to_string();
                    covered_tools.clear();
                    finished_tools.clear();
                    public_text.clear();
                    if let Some(turn) = user_turn(user, &native_turns) {
                        if let Some(records) = turns.remove(turn) {
                            let mut emitted_user = false;
                            for (mut update, display) in records {
                                if matches!(
                                    update["sessionUpdate"].as_str(),
                                    Some("user_message" | "user_message_chunk")
                                ) {
                                    if let Some(meta) = &user.client_message {
                                        if !emitted_user {
                                            let (blocks, guards) = store
                                                .load_budgeted(&meta.content_ref, budget)
                                                .await
                                                .map_err(content_error)?;
                                            reservations.extend(guards);
                                            updates.extend(crate::projection::message(
                                                flavor,
                                                "user",
                                                &meta.message_id,
                                                blocks,
                                            ));
                                            emitted_user = true;
                                        }
                                    }
                                } else {
                                    // Only text actually attached to this native/client
                                    // turn can suppress the matching native body.
                                    if matches!(
                                        update["sessionUpdate"].as_str(),
                                        Some("agent_message" | "agent_message_chunk")
                                    ) {
                                        if let Some(id) = display.as_ref() {
                                            let legacy_body =
                                                native_positions.get(id).and_then(|&index| {
                                                    match &items[index] {
                                                        ConversationItem::Assistant(a)
                                                            if a.phase.is_some()
                                                                && !a.content.is_empty()
                                                                && a.display
                                                                    .as_ref()
                                                                    .is_some_and(|d| {
                                                                        d.stream.is_none()
                                                                            && d.id == *id
                                                                    }) =>
                                                        {
                                                            Some(a.content.as_str())
                                                        }
                                                        _ => None,
                                                    }
                                                });
                                            if !record_public_text(
                                                &mut update,
                                                public_text.entry(id.clone()).or_default(),
                                                legacy_body,
                                            ) {
                                                continue;
                                            }
                                        }
                                    }
                                    if let Some(id) = update["toolCallId"].as_str() {
                                        if update.get("name").is_some()
                                            && !covered_tools
                                                .iter()
                                                .any(|item| item["toolCallId"] == id)
                                        {
                                            covered_tools.push(update.clone());
                                        }
                                        if matches!(
                                            update["status"].as_str(),
                                            Some("completed" | "failed")
                                        ) {
                                            finished_tools.insert(id.to_string());
                                        }
                                    }
                                    pending_public.push_back((update, display));
                                }
                            }
                            discard_conflicting_phase_text(
                                &items[index + 1..],
                                &mut public_text,
                                &mut pending_public,
                            );
                            if emitted_user {
                                continue;
                            }
                        }
                    }
                }
            }
            match item {
                ConversationItem::User(user) => {
                    let (id, blocks) = if let Some(meta) = &user.client_message {
                        (meta.message_id.clone(), {
                            let (blocks, guards) = store
                                .load_budgeted(&meta.content_ref, budget)
                                .await
                                .map_err(content_error)?;
                            reservations.extend(guards);
                            blocks
                        })
                    } else {
                        (
                            legacy_id(
                                &journal,
                                item,
                                index,
                                "user",
                                protocol::DisplayKind::User,
                                &source,
                                HistoryIdentityBudget {
                                    budget,
                                    reservations: &mut reservations,
                                },
                            )?,
                            vec![crate::projection::text(&user.content)],
                        )
                    };
                    updates.extend(crate::projection::message(flavor, "user", &id, blocks));
                }
                ConversationItem::Assistant(assistant) => {
                    let binding = native_bindings
                        .get(&(current_turn.clone(), "assistant".into(), assistant_ordinal))
                        .filter(|binding| {
                            binding["digest"] == chat::assistant_projection_digest(assistant)
                        });
                    assistant_ordinal += 1;
                    let display = assistant
                        .display
                        .as_ref()
                        .map(|d| d.id.as_str())
                        .or_else(|| binding.and_then(|binding| binding["displayId"].as_str()));
                    // A reliable stream can span several native phase rows. Only
                    // compare bytes from this row's own sample and byte range.
                    let stream = assistant
                        .display
                        .as_ref()
                        .and_then(|d| d.stream.as_ref())
                        .filter(|span| public_text.contains_key(&span.message_id));
                    let display = stream.map(|span| span.message_id.as_str()).or(display);
                    let published = display
                        .and_then(|id| public_text.get(id))
                        .map_or("", String::as_str);
                    let prefix = match stream {
                        Some(span) => phase_prefix(published, span.byte_offset, &assistant.content)
                            .unwrap_or_default(),
                        None => published,
                    };
                    if !assistant.content.is_empty() {
                        flush_public_native(
                            &mut pending_public,
                            &mut updates,
                            display,
                            true,
                            NativePositions {
                                positions: &native_positions,
                                predecessors: &predecessor_positions,
                                afters: &after_positions,
                            },
                            index,
                            prefix != assistant.content,
                        )?;
                    }
                    let missing = assistant
                        .content
                        .strip_prefix(prefix)
                        .unwrap_or(&assistant.content);
                    if !missing.is_empty() {
                        if flavor == ProtocolFlavor::V2
                            && display.is_some()
                            && (!published.is_empty() || stream.is_some())
                        {
                            updates.push(json!({"sessionUpdate":"agent_message_chunk","messageId":display,"content":crate::projection::text(missing)}));
                        } else {
                            updates.extend(crate::projection::message(
                                flavor,
                                "agent",
                                &if let Some(id) = display {
                                    id.to_string()
                                } else {
                                    legacy_id(
                                        &journal,
                                        item,
                                        index,
                                        "assistant",
                                        protocol::DisplayKind::Assistant,
                                        &source,
                                        HistoryIdentityBudget {
                                            budget,
                                            reservations: &mut reservations,
                                        },
                                    )?
                                },
                                vec![crate::projection::text(missing)],
                            ));
                        }
                    }
                    if let Some((batch, assistant_offset)) = assistant_batch_slots[index] {
                        for (ordinal, call) in assistant.tool_calls.iter().enumerate() {
                            let entry = batch
                                .entries
                                .iter()
                                .find(|e| {
                                    e.assistant_offset == assistant_offset && e.raw_index == ordinal
                                })
                                .ok_or_else(|| {
                                    ProtocolError::internal("missing v4 tool batch entry")
                                })?;
                            if !entry.selected {
                                continue;
                            }
                            tool_ordinal += 1;
                            let id = entry.display_id.as_deref().ok_or_else(|| {
                                ProtocolError::internal("selected v4 entry missing display_id")
                            })?;
                            flush_public(&mut pending_public, &mut updates, Some(id), false);
                            if covered_tools.iter().any(|item| item["toolCallId"] == id) {
                                continue;
                            }
                            let matched_result = slot_results.get(&(index, ordinal)).copied();
                            let update = replay_tool_call_json(
                                &handle.cwd(),
                                id,
                                call,
                                matched_result,
                                true,
                            );
                            if flavor == ProtocolFlavor::V2 {
                                updates.extend(cross.convert(&update, flavor, id)?);
                            } else {
                                updates.push(update);
                            }
                        }
                    } else {
                        for (ordinal, call) in assistant.tool_calls.iter().enumerate() {
                            let matched_result = slot_results.get(&(index, ordinal)).copied();
                            let (effective_name, _) =
                                tools::resolve_persisted_tool_call(call, matched_result);
                            let bound = native_bindings
                                .get(&(current_turn.clone(), "tool".into(), tool_ordinal))
                                .and_then(|binding| binding["displayId"].as_str());
                            tool_ordinal += 1;
                            if bound.is_some() {
                                flush_public(&mut pending_public, &mut updates, bound, false);
                            }
                            if let Some(id) = bound {
                                if covered_tools.iter().any(|item| item["toolCallId"] == id) {
                                    tool_ids.insert(call.id.clone(), id.to_string());
                                    tool_names.insert(call.id.clone(), effective_name);
                                    continue;
                                }
                            }
                            let id = if let Some(id) = bound {
                                id.to_string()
                            } else {
                                legacy_id(
                                    &journal,
                                    item,
                                    index,
                                    &format!("tool-{ordinal}"),
                                    protocol::DisplayKind::Tool,
                                    &source,
                                    HistoryIdentityBudget {
                                        budget,
                                        reservations: &mut reservations,
                                    },
                                )?
                            };
                            tool_ids.insert(call.id.clone(), id.clone());
                            tool_names.insert(call.id.clone(), effective_name);
                            let update = replay_tool_call_json(
                                &handle.cwd(),
                                &id,
                                call,
                                matched_result,
                                true,
                            );
                            if flavor == ProtocolFlavor::V2 {
                                updates.extend(cross.convert(&update, flavor, &id)?);
                            } else {
                                updates.push(update);
                            }
                        }
                    }
                }
                ConversationItem::ToolResult(result) => {
                    let (id, resolved_name) = if let Some(binding) = binding_by_index.get(&index) {
                        let (_end_idx, window, _batch) = batch_windows
                            .get(binding.batch_id.as_str())
                            .expect("validated batch window");
                        let ConversationItem::Assistant(asst) =
                            &items[window[binding.assistant_offset]]
                        else {
                            unreachable!("validated assistant slot");
                        };
                        let (effective_name, _) = tools::resolve_persisted_tool_call(
                            &asst.tool_calls[binding.raw_index],
                            Some(result),
                        );
                        (binding.display_id.clone(), Some(effective_name))
                    } else {
                        let id = if let Some(id) = tool_ids.get(&result.tool_call_id) {
                            id.clone()
                        } else {
                            legacy_id(
                                &journal,
                                item,
                                index,
                                "orphan-tool",
                                protocol::DisplayKind::Tool,
                                &source,
                                HistoryIdentityBudget {
                                    budget,
                                    reservations: &mut reservations,
                                },
                            )?
                        };
                        let resolved = legacy_result_names
                            .get(&index)
                            .cloned()
                            .or_else(|| tool_names.get(&result.tool_call_id).cloned())
                            .or_else(|| {
                                tools::parse_executed_tool_metadata(result.display.as_ref())
                                    .map(|meta| meta.name)
                            });
                        (id, resolved)
                    };
                    flush_public_native(
                        &mut pending_public,
                        &mut updates,
                        Some(&id),
                        true,
                        NativePositions {
                            positions: &native_positions,
                            predecessors: &predecessor_positions,
                            afters: &after_positions,
                        },
                        index,
                        false,
                    )?;
                    if finished_tools.contains(&id) {
                        continue;
                    }
                    let display = result.display.clone().and_then(|value| {
                        serde_json::from_value::<tools::ToolDisplayData>(value).ok()
                    });
                    let name = resolved_name.as_deref().unwrap_or("");
                    let cwd = handle.cwd();
                    let status = if result.ok == Some(false) {
                        "failed"
                    } else {
                        "completed"
                    };
                    let mut update = if flavor == ProtocolFlavor::V2
                        && matches!(display, Some(tools::ToolDisplayData::Edit(_)))
                    {
                        let (kind, locations, contents) = crate::events::v2_display_parts(
                            &cwd,
                            &id,
                            name,
                            display.as_ref(),
                            crate::events::DisplayStage::Result,
                        );
                        json!({"sessionUpdate":"tool_call_update","toolCallId":id,"kind":kind,"locations":locations,"status":status,"content":contents})
                    } else {
                        let (kind, locations, contents) = crate::events::v1_display_parts(
                            &cwd,
                            name,
                            display.as_ref(),
                            crate::events::DisplayStage::Result,
                        );
                        json!({"sessionUpdate":"tool_call_update","toolCallId":id,"kind":kind,"locations":locations,"status":status,"content":contents})
                    };
                    update["content"].as_array_mut().expect("typed tool content").push(json!({"type":"content","content":{"type":"text","text":result.content}}));
                    if flavor == ProtocolFlavor::V2 {
                        updates.extend(cross.convert(&update, flavor, &id)?);
                    } else {
                        updates.push(update);
                    }
                }
                // Opaque reasoning/provider items can contain private continuation state.
                _ => {}
            }
        }
        flush_public(&mut pending_public, &mut updates, None, true);
        updates.extend(unbound);
        Ok((updates, reservations))
    }
}

pub(crate) fn replay_tool_call_json(
    cwd: &std::path::Path,
    id: &str,
    call: &protocol::ToolCall,
    result: Option<&protocol::ToolResultItem>,
    include_name: bool,
) -> Value {
    let (effective_name, effective_args) = tools::resolve_persisted_tool_call(call, result);
    let unwrapped = call.name == "tool_call" && effective_name != "tool_call";
    let raw_input = serde_json::from_str::<Value>(&effective_args)
        .unwrap_or_else(|_| Value::String(effective_args.clone()));
    let (title, kind) = if unwrapped {
        let title = tools::history_summary(cwd, &effective_name, &raw_input)
            .filter(|summary| !summary.is_empty())
            .unwrap_or_else(|| effective_name.clone());
        (title, crate::events::kind_str_for_name(&effective_name))
    } else {
        (effective_name.clone(), "other")
    };
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": title,
        "kind": kind,
        "status": "pending",
        "rawInput": raw_input,
    });
    if include_name {
        update["name"] = json!(effective_name);
    }
    update
}

fn budget_error() -> ProtocolError {
    ProtocolError::internal("history replay content budget exceeded")
}
fn content_error(error: chat::ChatError) -> ProtocolError {
    match error {
        chat::ChatError::ContentBudgetExceeded => budget_error(),
        _ => ProtocolError::internal("history client content damaged or changed"),
    }
}

struct HistoryIdentityBudget<'a> {
    budget: &'a std::sync::Arc<protocol::ContentBudget>,
    reservations: &'a mut Vec<protocol::ContentReservation>,
}

fn legacy_id(
    journal: &chat::ProjectionJournal,
    item: &ConversationItem,
    index: usize,
    role: &str,
    kind: protocol::DisplayKind,
    source: &protocol::DisplaySource,
    allocation: HistoryIdentityBudget<'_>,
) -> AcpResult<String> {
    let HistoryIdentityBudget {
        budget,
        reservations,
    } = allocation;
    reservations.push(budget.try_reserve(1, 8192).map_err(|_| budget_error())?);
    let encoded = serde_json::to_string(item)
        .map_err(|_| ProtocolError::internal("legacy identity encoding failed"))?;
    journal
        .legacy_id_reserved(
            &format!("{index}:{role}:{encoded}"),
            kind,
            source.clone(),
            budget,
        )
        .map_err(|error| match error {
            chat::ChatError::ContentBudgetExceeded => budget_error(),
            _ => ProtocolError::internal("legacy identity persistence failed"),
        })
}
