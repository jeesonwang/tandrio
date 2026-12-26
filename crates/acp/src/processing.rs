//! Admission of the existing projection owners before a reliable source is queued.
use crate::{subagents::event_allocation_bound, ProtocolFlavor};
use shell::{EventPresentation, EventProcessingEstimate, SessionEvent};

/// A retained string's JSON representation can use six bytes per input byte.
/// This counts one output owner; callers separately count simultaneous copies.
pub(crate) fn retained_json_bound(bytes: usize) -> usize {
    bytes.saturating_mul(6)
}

pub(crate) struct EstimateDependencies<'a> {
    pub presentation: Option<&'a EventPresentation>,
    pub source: Option<&'a shell::PresentationSource>,
}

#[cfg(test)]
pub(crate) fn estimate(
    event: &SessionEvent,
    retained: usize,
    presentation: Option<&EventPresentation>,
    flavor: ProtocolFlavor,
    native: bool,
    cwd_bytes: usize,
    limit: usize,
) -> EventProcessingEstimate {
    estimate_with_source(
        event,
        retained,
        EstimateDependencies {
            presentation,
            source: None,
        },
        flavor,
        native,
        cwd_bytes,
        limit,
    )
}

pub(crate) fn estimate_with_source(
    event: &SessionEvent,
    retained: usize,
    dependencies: EstimateDependencies<'_>,
    flavor: ProtocolFlavor,
    native: bool,
    cwd_bytes: usize,
    limit: usize,
) -> EventProcessingEstimate {
    let EstimateDependencies {
        presentation,
        source,
    } = dependencies;
    let mut leaf = event;
    let mut depth = 0usize;
    while let SessionEvent::SubagentTranscript { event, .. } = leaf {
        depth = depth.saturating_add(1);
        leaf = event;
    }
    if depth == 0
        && matches!(
            leaf,
            SessionEvent::Stopped { .. }
                | SessionEvent::ForkBarrier { .. }
                | SessionEvent::OutputBarrier { .. }
                | SessionEvent::HistoryPosition { .. }
                | SessionEvent::StreamStarted
                | SessionEvent::ReasoningStarted
                | SessionEvent::ReasoningFinished { .. }
                | SessionEvent::RetryAttemptStarted { .. }
                | SessionEvent::ToolCallWriting { .. }
                | SessionEvent::PromptQueued { .. }
                | SessionEvent::PromptQueueState { .. }
                | SessionEvent::PromptSteered { .. }
                | SessionEvent::PromptCompletedBeforeStart {
                    report_idle: false,
                    ..
                }
                | SessionEvent::ExtensionOperationUpdated { .. }
                | SessionEvent::McpServersUpdated { .. }
                | SessionEvent::OperationStarted { .. }
                | SessionEvent::OperationFinished { .. }
                | SessionEvent::CompactionCompleted { .. }
                | SessionEvent::TaskStarted { .. }
                | SessionEvent::TaskCompleted { .. }
                | SessionEvent::EffectivePermissionModeChanged { .. }
        )
    {
        return EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 0,
            retained_growth: 0,
        };
    }
    let child = depth > 0
        || matches!(
            leaf,
            SessionEvent::SubagentUpdated { .. } | SessionEvent::SubagentStatusChanged { .. }
        );
    let generic_text = child
        && !native
        && matches!(
            leaf,
            SessionEvent::TextDelta { .. } | SessionEvent::ReasoningDelta { .. }
        );
    let terminal_snapshot = flavor == ProtocolFlavor::V2
        && matches!(
            leaf,
            SessionEvent::ToolOutputDelta { .. } | SessionEvent::ToolOutputBytes { .. }
        );
    // Only these root events are known at admission to copy an existing log
    // as base64. Unidentified names, children and absent sources stay on the
    // prior conservative estimate.
    let known_root_terminal = terminal_snapshot
        && !child
        && source.is_some()
        && match leaf {
            SessionEvent::ToolOutputDelta { name, text, .. } => {
                !text.is_empty() && crate::events::is_terminal_tool(name)
            }
            SessionEvent::ToolOutputBytes { name, bytes, .. } => {
                !bytes.is_empty() && crate::events::is_terminal_tool(name)
            }
            _ => false,
        };
    let direct = child
        && native
        && matches!(
            leaf,
            SessionEvent::PromptStarted { .. }
                | SessionEvent::TextDelta { .. }
                | SessionEvent::SubagentStatusChanged { .. }
        );
    let mut growth = if direct {
        0
    } else if generic_text {
        match leaf {
            SessionEvent::TextDelta { text } | SessionEvent::ReasoningDelta { text } => {
                text.len().saturating_mul(2)
            }
            _ => 0,
        }
    } else if flavor == ProtocolFlavor::V2 {
        crate::events::retained_growth(leaf).unwrap_or(0)
    } else {
        crate::events::v1_retained_growth(leaf).unwrap_or(0)
    };
    let mut field = event_allocation_bound(event, limit);
    let mut wire_field = crate::subagents::event_wire_bound(event, limit);
    if known_root_terminal {
        // The event carries one call ID, while two terminal updates also use
        // the derived terminal ID.
        if let SessionEvent::ToolOutputDelta { call_id, .. }
        | SessionEvent::ToolOutputBytes { call_id, .. } = leaf
        {
            let prefix = "agent-owned:".len();
            field = field.saturating_add(
                chat::projection_value_bound(call_id, limit)
                    .saturating_add(prefix)
                    .saturating_mul(2),
            );
            wire_field = wire_field.saturating_add(
                chat::projection_wire_bound(call_id, limit)
                    .saturating_add(prefix)
                    .saturating_mul(2),
            );
        }
    }
    if flavor == ProtocolFlavor::V2
        && !child
        && (known_root_terminal
            || matches!(leaf, SessionEvent::PromptStarted { .. })
            || matches!(
                leaf,
                SessionEvent::ToolFinished {
                    display: Some(tools::ToolDisplayData::Execute(display)),
                    ..
                } if display.task_id.is_some()
            ))
    {
        if let Some(source) = source {
            let frozen = source.display_source();
            // PromptStarted can queue both the user message and a state update
            // before either is written. Both envelopes carry the session ID,
            // even though only the user message gets a journal row.
            if known_root_terminal || matches!(leaf, SessionEvent::PromptStarted { .. }) {
                let envelopes = if known_root_terminal { 3 } else { 2 };
                let id = &frozen.owner.session_id;
                field = field.saturating_add(
                    chat::projection_value_bound(id, limit).saturating_mul(envelopes),
                );
                wire_field = wire_field.saturating_add(
                    chat::projection_wire_bound(id, limit).saturating_mul(envelopes),
                );
            }
            // Journal rows retain both the frozen source and the turn ID.
            // A queued event or a background task may outlive history_turn,
            // so the current retained state alone cannot pay these copies.
            let turn = frozen.owner.turn_id.as_deref().unwrap_or_default();
            let rows = if known_root_terminal { 3 } else { 1 };
            field = field.saturating_add(
                chat::projection_value_bound(&(frozen, turn), limit).saturating_mul(rows),
            );
            wire_field = wire_field.saturating_add(
                chat::projection_wire_bound(&(frozen, turn), limit).saturating_mul(rows),
            );
        }
    }
    // Root completions do not repeat the business answer/question on wire.
    // A child completion additionally funds its existing bounded status/notice
    // fanout; the complete answer remains owned by the business reply/history.
    if child {
        if let SessionEvent::TurnEnded { outcome, .. }
        | SessionEvent::PromptCompletedBeforeStart { outcome, .. } = leaf
        {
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
    if !child
        && matches!(
            leaf,
            SessionEvent::CompactionStarted { .. } | SessionEvent::CompactionSummary { .. }
        )
    {
        growth = growth
            .saturating_add(field)
            .saturating_add(crate::session::root_buffer_slot());
    }

    // Open IDs, old generic text and the terminal snapshot may all come from
    // earlier sources. `retained` includes already accepted, unconsumed growth.
    let existing_output = if known_root_terminal {
        // Retained bytes include the old log and pending growth. Base64 has
        // an upper bound of two bytes per input byte, plus final padding.
        retained.saturating_mul(2).saturating_add(4)
    } else if generic_text
        || terminal_snapshot
        || (flavor == ProtocolFlavor::V1
            && matches!(
                leaf,
                SessionEvent::ToolOutputDelta { .. }
                    | SessionEvent::ToolOutputBytes { .. }
                    | SessionEvent::ToolFinished { .. }
                    | SessionEvent::ToolTerminalAvailable { .. }
            ))
        || (!child
            && matches!(
                leaf,
                SessionEvent::TextDelta { .. } | SessionEvent::ReasoningDelta { .. }
            ))
        || matches!(leaf, SessionEvent::CompactionFinished { .. })
    {
        retained_json_bound(retained)
    } else {
        retained
    };
    let mut identities = 0usize;
    let mut first_metadata = 0usize;
    let mut wire_identities = 0usize;
    let mut wire_metadata = 0usize;
    let mut association_storage = 0usize;
    if let Some(presentation) = presentation {
        for (index, entry) in presentation.associations.iter().enumerate() {
            let a = &entry.association;
            let ids = chat::projection_value_bound(
                &(
                    &a.parent_history_path,
                    &a.parent_native_id,
                    &a.agent_id,
                    &a.history_path,
                    &a.native_id,
                    &entry.projection_id,
                ),
                limit,
            );
            identities = identities.saturating_add(ids);
            wire_identities = wire_identities.saturating_add(chat::projection_wire_bound(
                &(
                    &a.parent_history_path,
                    &a.parent_native_id,
                    &a.agent_id,
                    &a.history_path,
                    &a.native_id,
                    &entry.projection_id,
                ),
                limit,
            ));
            association_storage = association_storage
                .saturating_add(ids)
                .saturating_add(crate::subagents::child_storage_bytes())
                .saturating_add(cwd_bytes);
            if presentation
                .metadata_changed
                .get(index)
                .copied()
                .unwrap_or(false)
            {
                first_metadata = first_metadata
                    .saturating_add(chat::projection_value_bound(&a.snapshot.task_line, limit))
                    .saturating_add(chat::projection_value_bound(&a.snapshot.message, limit));
                wire_metadata = wire_metadata
                    .saturating_add(chat::projection_wire_bound(&a.snapshot.task_line, limit))
                    .saturating_add(chat::projection_wire_bound(&a.snapshot.message, limit));
            }
        }
    }
    let output = field
        .saturating_add(existing_output)
        .saturating_add(identities)
        .saturating_add(first_metadata);
    let wire_output = wire_field
        .saturating_add(existing_output)
        .saturating_add(wire_identities)
        .saturating_add(wire_metadata);
    // These are distinct owners in the existing consumer, not a per-frame cap:
    // cached transaction outputs; schema conversion; journal's immutable row;
    // append scanner; queued PeerCmd Value; SDK raw JSON; encoded wire buffer.
    let transaction = output
        .saturating_mul(2)
        .saturating_add(existing_output)
        .saturating_add(identities);
    let schema_conversion = output.saturating_mul(2);
    let journal_rows = output;
    // The fixed scanner is already paid by PresentationRoot before source
    // acceptance. This source only funds possible row-buffer growth.
    let append_scan = wire_output.saturating_mul(4);
    let peer_command = output
        .saturating_mul(2)
        .saturating_add(crate::gateway::peer_notify_storage_bytes());
    let sdk_raw = wire_output;
    let wire_encoding = wire_output;
    let state_replacement = if growth > 0 {
        retained.saturating_mul(2).saturating_add(growth)
    } else {
        0
    };
    let background_source = match leaf {
        SessionEvent::ToolFinished {
            call_id,
            display: Some(tools::ToolDisplayData::Execute(display)),
            ..
        } if display.task_id.is_some() => {
            if child {
                crate::subagents::child_background_source_storage_bytes(call_id.len())
            } else {
                crate::session::background_source_storage_bytes(call_id.len())
            }
        }
        _ => 0,
    };
    let cursor_and_receipts = identities.saturating_add(1024).saturating_add(
        depth.saturating_mul(2 * std::mem::size_of::<shell::SubagentWriteReceipt>()),
    );
    // A root fallback is a real native assistant append. Prepay its original
    // item, encoded row and fixed scanner on this exact source before enqueue.
    let native_fallback = if !child {
        match leaf {
            SessionEvent::ImagesOmitted => {
                chat::native_assistant_append_bound("Images omitted for this model.".len())
            }
            SessionEvent::Notice { text } => chat::native_assistant_append_bound(text.len()),
            SessionEvent::Error { message } => {
                chat::native_assistant_append_bound(message.len().saturating_add("Error: ".len()))
            }
            SessionEvent::CompactionFinished { error, .. } => chat::native_assistant_append_bound(
                retained
                    .saturating_add(error.as_ref().map_or(0, String::len))
                    .saturating_add("Compaction completed.\n\n".len()),
            ),
            _ => 0,
        }
    } else {
        0
    };
    // The paid pending fallback text and its queue slot survive while the
    // native append request and translator scratch are simultaneously live.
    let pending_fallback = if !child {
        let bytes = match leaf {
            SessionEvent::ImagesOmitted => Some("Images omitted for this model.".len()),
            SessionEvent::Notice { text } => Some(text.len()),
            SessionEvent::Error { message } => Some(message.len().saturating_add("Error: ".len())),
            SessionEvent::CompactionFinished { error, .. } => Some(
                retained
                    .saturating_add(
                        error
                            .as_ref()
                            .map_or(0, |message| message.len().saturating_add(1)),
                    )
                    .saturating_add("Compaction completed.\n\n".len()),
            ),
            _ => None,
        };
        bytes.map_or(0, |bytes| {
            bytes.saturating_add(crate::session::root_buffer_slot())
        })
    } else {
        0
    };
    // The translator's preflight is an additional live owner while the
    // pending native fallback and its durable append request are still held.
    // Fund the same conservative bound that admit_root_envelope reserves.
    let fallback_translation = if !child
        && matches!(
            leaf,
            SessionEvent::ImagesOmitted
                | SessionEvent::Notice { .. }
                | SessionEvent::Error { .. }
                | SessionEvent::CompactionFinished { .. }
        ) {
        field
            .saturating_mul(8)
            .saturating_add(retained.saturating_mul(4))
            .saturating_add(8192)
    } else {
        0
    };
    // Root fallback stages: pending text + metadata scratch + native row =3;
    // emission overlaps pending text + native row + SDK conversion scratch +
    // the SDK raw frame =4. Capacity escrow uses bytes and zero item slots.
    // Other root/child families retain their own existing admission contract.
    let wake_items = if !child && matches!(leaf, SessionEvent::BackgroundWakeStarted { .. }) {
        // Retained history turn and translation. V2 can also hold an outgoing
        // update and an SDK raw frame at the same time.
        if flavor == ProtocolFlavor::V2 {
            4
        } else {
            2
        }
    } else {
        0
    };
    // A terminal is prepaid before its report is known. Keep a prepared
    // update and its copy plus two send slots per outstanding frame. A v2
    // notice or fallback child update can overlap the final state update.
    let workspace_items = (if matches!(leaf, SessionEvent::TurnEnded { .. }) {
        if child || flavor == ProtocolFlavor::V2 {
            6
        } else {
            4
        }
    } else if crate::events::background_report(leaf).is_some() {
        // Nested inbox reports also cross one forwarding envelope per level.
        4usize.saturating_add(depth)
    } else if !child
        && matches!(
            leaf,
            SessionEvent::ImagesOmitted | SessionEvent::Notice { .. } | SessionEvent::Error { .. }
        )
    {
        4
    } else {
        0
    }) + usize::from(background_source != 0)
        + wake_items;
    let terminal_reference = if flavor == ProtocolFlavor::V1
        && matches!(
            leaf,
            SessionEvent::ToolOutputDelta { .. } | SessionEvent::ToolOutputBytes { .. }
        ) {
        tools::terminal_reference_metadata_bytes()
    } else {
        0
    };
    EventProcessingEstimate {
        workspace_items,
        workspace_bytes: [
            transaction,
            schema_conversion,
            journal_rows,
            append_scan,
            peer_command,
            sdk_raw,
            wire_encoding,
            state_replacement,
            cursor_and_receipts,
            association_storage,
            background_source,
            native_fallback,
            pending_fallback,
            fallback_translation,
            terminal_reference,
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add),
        retained_growth: growth,
    }
}

#[cfg(test)]
mod background_source_tests {
    use super::*;

    #[test]
    fn bg_contract_completion_prepares_report_slots_before_outcome_is_known() {
        for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
            let end = |report| SessionEvent::TurnEnded {
                prompt_id: "verify".into(),
                outcome: shell::TurnOutcome::Empty,
                report,
            };
            let prepaid = estimate(&end(None), 0, None, flavor, true, 0, usize::MAX);
            let report = protocol::BackgroundTaskReport {
                owner_agent_path: "/root".into(),
                reason: Some(protocol::BackgroundReportReason::ReminderLimit),
                ..Default::default()
            };
            let actual = estimate(
                &end(Some(report.into())),
                0,
                None,
                flavor,
                true,
                0,
                usize::MAX,
            );
            assert_eq!(prepaid.workspace_items, actual.workspace_items);
            let frames = if flavor == ProtocolFlavor::V2 { 2 } else { 1 };
            assert!(prepaid.workspace_items >= 2 + 2 * frames);
            assert!(actual.workspace_bytes > prepaid.workspace_bytes);
        }
    }

    #[test]
    fn bg_contract_nested_result_slots_are_prepaid_while_idle() {
        let event = SessionEvent::SubagentTranscript {
            agent_id: "child".into(),
            correlation: shell::AgentEventCorrelation {
                root_session_id: "root".into(),
                parent_session_id: Some("root".into()),
                session_id: "child".into(),
                agent_path: "/root/child".into(),
                turn_id: None,
                tool_call_id: None,
            },
            event: Box::new(SessionEvent::AgentMessageReceived {
                message_id: "turn-result:worker:turn".into(),
                sender_path: "/root/child/worker".into(),
                body: String::new(),
                is_result: true,
                truncated: false,
                background_tasks: Some(protocol::BackgroundTaskReport {
                    owner_agent_path: "/root/child/worker".into(),
                    reason: Some(protocol::BackgroundReportReason::MissingReport),
                    ..Default::default()
                }),
            }),
            source: None,
            generation: 1,
            written: None,
        };
        for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
            let cost = estimate(&event, 0, None, flavor, true, 0, usize::MAX);
            let budget = protocol::ContentBudget::new(5, cost.workspace_bytes + 4096);
            let workspace = protocol::ContentWorkspace::reserve_with_items(
                &budget,
                cost.workspace_items,
                cost.workspace_bytes,
            )
            .unwrap();
            let pressure = budget.try_reserve(5 - cost.workspace_items, 0).unwrap();
            let forwarded = workspace.take(1, 0).unwrap();
            let delivery = workspace.take(4, 0).unwrap();
            drop((delivery, forwarded, pressure, workspace));
            assert_eq!(budget.snapshot().items, 0);
        }
    }

    #[test]
    fn background_child_source_registration_has_a_prepaid_item() {
        let leaf = SessionEvent::ToolFinished {
            call_id: "child-call".into(),
            name: "bash".into(),
            ok: true,
            outcome: protocol::InvocationOutcome::Succeeded,
            summary: "background".into(),
            preview: String::new(),
            preview_truncated: false,
            display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "sleep 1".into(),
                task_id: Some("b-child".into()),
                terminal_id: None,
            })),
        };
        for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
            for depth in [1, 2] {
                let mut event = leaf.clone();
                for index in 0..depth {
                    event = SessionEvent::SubagentTranscript {
                        agent_id: format!("child-{index}"),
                        correlation: shell::AgentEventCorrelation {
                            root_session_id: String::new(),
                            parent_session_id: None,
                            session_id: format!("child-{index}"),
                            agent_path: format!("/root/child-{index}"),
                            turn_id: None,
                            tool_call_id: None,
                        },
                        event: Box::new(event),
                        source: None,
                        generation: 1,
                        written: None,
                    };
                }
                let estimate = estimate(&event, 0, None, flavor, true, 0, usize::MAX);
                let items = estimate.workspace_items.max(1);
                let metadata = std::mem::size_of::<protocol::ContentWorkspace>()
                    + 2 * std::mem::size_of::<usize>();
                let budget =
                    protocol::ContentBudget::new(items, estimate.workspace_bytes + metadata);
                let workspace = protocol::ContentWorkspace::reserve_with_items(
                    &budget,
                    estimate.workspace_items,
                    estimate.workspace_bytes,
                )
                .unwrap();
                let other = budget
                    .try_reserve(items - estimate.workspace_items, 0)
                    .unwrap();
                let registration = workspace.take(
                    1,
                    crate::subagents::child_background_source_storage_bytes("child-call".len()),
                );
                assert!(registration.is_ok(), "child registration must not acquire a fresh item after admission: {flavor:?}, depth={depth}");
                drop((registration, other, workspace));
                assert_eq!(budget.snapshot().items, 0);
                assert_eq!(budget.snapshot().bytes, 0);
            }
        }
    }

    #[test]
    fn background_source_registration_is_prepaid_with_its_event() {
        let event = SessionEvent::ToolFinished {
            call_id: "call-id".into(),
            name: "bash".into(),
            ok: true,
            outcome: protocol::InvocationOutcome::Succeeded,
            summary: "background".into(),
            preview: String::new(),
            preview_truncated: false,
            display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "sleep 1".into(),
                task_id: Some("b-1".into()),
                terminal_id: None,
            })),
        };
        for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
            let prepared = estimate(&event, 0, None, flavor, false, 0, usize::MAX);
            let mut foreground = event.clone();
            if let SessionEvent::ToolFinished {
                display: Some(tools::ToolDisplayData::Execute(display)),
                ..
            } = &mut foreground
            {
                display.task_id = None;
            }
            let foreground = estimate(&foreground, 0, None, flavor, false, 0, usize::MAX);
            // For this fixture, omitting the task id changes the serialized
            // event bound by one byte in the opposite direction.
            assert!(
                prepared.workspace_bytes.saturating_add(1)
                    >= foreground.workspace_bytes
                        + crate::session::background_source_storage_bytes("call-id".len()),
                "{flavor:?}: background={}, foreground={}, source={}",
                prepared.workspace_bytes,
                foreground.workspace_bytes,
                crate::session::background_source_storage_bytes("call-id".len())
            );
            assert!(
                prepared.workspace_items >= 1,
                "{flavor:?} must reserve the background source item before enqueue"
            );
        }
    }
}
