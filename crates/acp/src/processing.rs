//! Admission of the existing projection owners before a reliable source is queued.
use crate::{ProtocolFlavor, subagents::event_allocation_bound};
use shell::{EventPresentation, EventProcessingEstimate, SessionEvent};

/// A retained string's JSON representation can use six bytes per input byte.
/// This counts one output owner; callers separately count simultaneous copies.
pub(crate) fn retained_json_bound(bytes: usize) -> usize {
    bytes.saturating_mul(6)
}

pub(crate) fn estimate(
    event: &SessionEvent,
    retained: usize,
    presentation: Option<&EventPresentation>,
    flavor: ProtocolFlavor,
    native: bool,
    cwd_bytes: usize,
    limit: usize,
) -> EventProcessingEstimate {
    let mut leaf = event;
    let mut depth = 0usize;
    while let SessionEvent::SubagentTranscript { event, .. } = leaf {
        depth = depth.saturating_add(1);
        leaf = event;
    }
    if depth == 0 && matches!(leaf,
        SessionEvent::Stopped { .. } | SessionEvent::ForkBarrier { .. }
        | SessionEvent::HistoryPosition { .. } | SessionEvent::StreamStarted
        | SessionEvent::ToolCallWriting { .. } | SessionEvent::PromptQueued { .. }
        | SessionEvent::PromptQueueState { .. } | SessionEvent::PromptSteered { .. }
        | SessionEvent::PromptCompletedBeforeStart { .. }
        | SessionEvent::ExtensionOperationUpdated { .. } | SessionEvent::McpServersUpdated { .. }
        | SessionEvent::OperationStarted { .. } | SessionEvent::OperationFinished { .. } | SessionEvent::CompactionCompleted { .. }
    ) {
        return EventProcessingEstimate { workspace_items: 0, workspace_bytes: 0, retained_growth: 0 };
    }
    let child = depth > 0 || matches!(leaf, SessionEvent::SubagentUpdated { .. } | SessionEvent::SubagentStatusChanged { .. });
    let generic_text = child && !native && matches!(leaf, SessionEvent::TextDelta { .. } | SessionEvent::ReasoningDelta { .. });
    let terminal_snapshot = flavor == ProtocolFlavor::V2 && matches!(leaf, SessionEvent::ToolOutputDelta { .. });
    let direct = child && native && matches!(leaf, SessionEvent::PromptStarted { .. } | SessionEvent::TextDelta { .. } | SessionEvent::SubagentStatusChanged { .. });
    let mut growth = if direct { 0 } else if generic_text {
        match leaf { SessionEvent::TextDelta { text } | SessionEvent::ReasoningDelta { text } => text.len().saturating_mul(2), _ => 0 }
    } else if flavor == ProtocolFlavor::V2 {
        crate::events::retained_growth(leaf).unwrap_or(0)
    } else if let SessionEvent::CompactionStarted { id, .. } | SessionEvent::CompactionSummary { id, .. } = leaf {
        id.len().saturating_add(3 * 128)
    } else { 0 };
    let mut field = event_allocation_bound(event, limit);
    let mut wire_field = crate::subagents::event_wire_bound(event, limit);
    // Root completions do not repeat the business answer/question on wire.
    // A child completion additionally funds its existing bounded status/notice
    // fanout; the complete answer remains owned by the business reply/history.
    if child {
        if let SessionEvent::TurnEnded { outcome, .. } | SessionEvent::PromptCompletedBeforeStart { outcome, .. } = leaf {
            let summary = match outcome {
                shell::TurnOutcome::Completed { final_text } => Some(final_text.as_str()),
                shell::TurnOutcome::WaitingUser { message, .. } => Some(message.as_str()),
                _ => None,
            };
            if let Some(summary) = summary {
                field = field.saturating_add(chat::projection_value_bound(summary, limit));
                wire_field = wire_field.saturating_add(chat::projection_wire_bound(summary, limit));
            }
        }
    }
    if !child && matches!(leaf, SessionEvent::CompactionStarted { .. } | SessionEvent::CompactionSummary { .. }) {
        growth = growth.saturating_add(field).saturating_add(crate::session::root_buffer_slot());
    }

    // Open IDs, old generic text and the terminal snapshot may all come from
    // earlier sources. `retained` includes already accepted, unconsumed growth.
    let existing_output = if generic_text || terminal_snapshot || (!child && matches!(leaf, SessionEvent::TextDelta { .. } | SessionEvent::ReasoningDelta { .. })) || matches!(leaf, SessionEvent::CompactionFinished { .. }) { retained_json_bound(retained) } else { retained };
    let mut identities = 0usize;
    let mut first_metadata = 0usize;
    let mut wire_identities = 0usize;
    let mut wire_metadata = 0usize;
    let mut association_storage = 0usize;
    if let Some(presentation) = presentation {
        for (index, entry) in presentation.associations.iter().enumerate() {
            let a = &entry.association;
            let ids = chat::projection_value_bound(&(&a.parent_history_path, &a.parent_native_id, &a.agent_id, &a.history_path, &a.native_id, &entry.projection_id), limit);
            identities = identities.saturating_add(ids);
            wire_identities = wire_identities.saturating_add(chat::projection_wire_bound(&(&a.parent_history_path, &a.parent_native_id, &a.agent_id, &a.history_path, &a.native_id, &entry.projection_id), limit));
            association_storage = association_storage.saturating_add(ids).saturating_add(crate::subagents::child_storage_bytes()).saturating_add(cwd_bytes);
            if presentation.metadata_changed.get(index).copied().unwrap_or(false) {
                first_metadata = first_metadata.saturating_add(chat::projection_value_bound(&a.snapshot.task_line, limit));
                wire_metadata = wire_metadata.saturating_add(chat::projection_wire_bound(&a.snapshot.task_line, limit));
            }
        }
    }
    let output = field.saturating_add(existing_output).saturating_add(identities).saturating_add(first_metadata);
    let wire_output = wire_field.saturating_add(existing_output).saturating_add(wire_identities).saturating_add(wire_metadata);
    // These are distinct owners in the existing consumer, not a per-frame cap:
    // cached transaction outputs; schema conversion; journal's immutable row;
    // append scanner; queued PeerCmd Value; SDK raw JSON; encoded wire buffer.
    let transaction = output.saturating_mul(2).saturating_add(existing_output).saturating_add(identities);
    let schema_conversion = output.saturating_mul(2);
    let journal_rows = output;
    // The fixed scanner is already paid by PresentationRoot before source
    // acceptance. This source only funds possible row-buffer growth.
    let append_scan = wire_output.saturating_mul(4);
    let peer_command = output.saturating_mul(2).saturating_add(crate::gateway::peer_notify_storage_bytes());
    let sdk_raw = wire_output;
    let wire_encoding = wire_output;
    let state_replacement = if growth > 0 { retained.saturating_mul(2).saturating_add(growth) } else { 0 };
    let cursor_and_receipts = identities.saturating_add(1024).saturating_add(depth.saturating_mul(2 * std::mem::size_of::<shell::SubagentWriteReceipt>()));
    // A root fallback is a real native assistant append. Prepay its original
    // item, encoded row and fixed scanner on this exact source before enqueue.
    let native_fallback = if !child {
        match leaf {
            SessionEvent::ImagesOmitted => chat::native_assistant_append_bound("Images omitted for this model.".len()),
            SessionEvent::Notice { text } => chat::native_assistant_append_bound(text.len()),
            SessionEvent::Error { message } => chat::native_assistant_append_bound(message.len().saturating_add("Error: ".len())),
            SessionEvent::CompactionFinished { error, .. } => chat::native_assistant_append_bound(
                retained.saturating_add(error.as_ref().map_or(0, String::len)).saturating_add("Compaction completed.\n\n".len())),
            _ => 0,
        }
    } else { 0 };
    // Root fallback stages: pending text + metadata scratch + native row =3;
    // emission overlaps pending text + native row + SDK conversion scratch +
    // the SDK raw frame =4. Capacity escrow uses bytes and zero item slots.
    // Other root/child families retain their own existing admission contract.
    let workspace_items = if !child && matches!(leaf, SessionEvent::ImagesOmitted | SessionEvent::Notice { .. } | SessionEvent::Error { .. }) { 4 } else { 0 };
    EventProcessingEstimate { workspace_items,
        workspace_bytes: [transaction, schema_conversion, journal_rows, append_scan, peer_command, sdk_raw, wire_encoding, state_replacement, cursor_and_receipts, association_storage, native_fallback]
            .into_iter().fold(0usize, usize::saturating_add),
        retained_growth: growth,
    }
}
