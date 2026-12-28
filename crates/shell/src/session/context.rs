use sha2::{Digest, Sha256};

pub(in crate::session) mod breakdown;
mod metrics;
mod text;

pub use breakdown::{Breakdown, PromptRow, SourceRow};
pub use metrics::{allocate, space, ContextReport, Space};
pub use text::CONTEXT_UNAVAILABLE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SnapshotIdentity {
    pub windows: sampler::ModelWindows,
    pub auth_generation: Option<u64>,
}

pub(super) fn snapshot_identity_stable(before: SnapshotIdentity, after: SnapshotIdentity) -> bool {
    before == after
}

#[derive(Clone, Copy)]
pub(super) struct Occupancy {
    pub used: u64,
    pub decision: u64,
    pub provider: bool,
}

pub(super) fn occupancy(
    ledger: &chat::TokenLedger,
    valid: bool,
    images: bool,
    estimate: sampler::RequestTokenEstimate,
) -> Occupancy {
    let provider = valid && ledger.authoritative_total.is_some();
    let used = if provider {
        ledger.effective_input_tokens(estimate.input_tokens())
    } else {
        estimate.input_tokens()
    };
    let decision = super::compact::compact_decision_tokens(images, used, estimate);
    Occupancy {
        used,
        decision,
        provider,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Projection {
    pub scope: protocol::ProviderScope,
    pub images: bool,
    pub revision: u64,
}

#[derive(Default)]
pub struct ContextState {
    prefix_guard: protocol::PrefixEpochGuard,
    anchor: std::sync::Mutex<Option<Projection>>,
    // Usage can be confirmed or withdrawn without changing the model or history revision.
    anchor_epoch: std::sync::atomic::AtomicU64,
    pub(super) revision: std::sync::atomic::AtomicU64,
    pub(super) system: std::sync::Mutex<Option<SystemParts>>,
}

#[derive(Clone)]
pub(super) struct SystemParts {
    pub digest: [u8; 32],
    pub spans: Vec<agent::PromptSpan>,
}

fn system_digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn valid_system_spans(text: &str, spans: &[agent::PromptSpan]) -> bool {
    let mut cursor = 0usize;
    for span in spans {
        if span.bytes.start != cursor
            || span.bytes.end < span.bytes.start
            || span.bytes.end > text.len()
            || !text.is_char_boundary(span.bytes.start)
            || !text.is_char_boundary(span.bytes.end)
        {
            return false;
        }
        cursor = span.bytes.end;
    }
    cursor == text.len()
}

const UNSPLIT_SYSTEM: &str = "System prompt (unsplit)";

fn unsplit_system_span(text: &str) -> agent::PromptSpan {
    agent::PromptSpan {
        bytes: 0..text.len(),
        kind: agent::PartKind::System,
        label: UNSPLIT_SYSTEM.to_owned(),
    }
}

impl ContextState {
    pub(super) fn guard_compaction_request(
        &self,
        request: protocol::RequestPayload,
        history_epoch: u64,
    ) -> protocol::RequestPayload {
        request.with_prefix_guard(&self.prefix_guard, history_epoch)
    }

    /// Forks may share a routing key, but never a session's diagnostic state.
    pub(super) fn guard_main_request(
        &self,
        request: protocol::RequestPayload,
        history_epoch: u64,
        is_fork: bool,
        system_spans: &[agent::PromptSpan],
    ) -> protocol::RequestPayload {
        if is_fork && request.tools.is_empty() {
            return request;
        }
        // Labels can contain arbitrary paths and skill names. The synthetic
        // fallback span is not evidence that a change came from the base prompt.
        let sections = system_spans.iter().map(|span| {
            let kind = match span.kind {
                agent::PartKind::System if span.label == UNSPLIT_SYSTEM => "unknown",
                agent::PartKind::System => "system",
                agent::PartKind::Project => "project",
                agent::PartKind::Extension => "extension",
            };
            (kind, span.bytes.clone())
        });
        request.with_prefix_guard_and_sections(&self.prefix_guard, history_epoch, sections)
    }

    pub(crate) fn set_system(&self, text: &str, spans: Vec<agent::PromptSpan>) {
        let mut system = self.system.lock().unwrap_or_else(|e| e.into_inner());
        *system = Some(SystemParts {
            digest: system_digest(text),
            spans,
        });
    }

    pub(crate) fn system_spans(&self, text: &str) -> Vec<agent::PromptSpan> {
        let system = self.system.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parts) = system.as_ref() {
            if parts.digest == system_digest(text) && valid_system_spans(text, &parts.spans) {
                return parts.spans.clone();
            }
        }
        vec![unsplit_system_span(text)]
    }

    pub(crate) fn request_system_spans(
        &self,
        assembled_system: &str,
        extension: &str,
        extension_spans: &[agent::PromptSpan],
    ) -> Vec<agent::PromptSpan> {
        if extension.is_empty() {
            return self.system_spans(assembled_system);
        }
        if !valid_system_spans(extension, extension_spans) {
            return vec![unsplit_system_span(assembled_system)];
        }
        if assembled_system == extension {
            return extension_spans.to_vec();
        }
        let Some(base_len) = assembled_system
            .len()
            .checked_sub(extension.len().saturating_add(2))
        else {
            return vec![unsplit_system_span(assembled_system)];
        };
        let Some(suffix) = assembled_system.get(base_len..) else {
            return vec![unsplit_system_span(assembled_system)];
        };
        if !suffix.starts_with("\n\n") || &suffix[2..] != extension {
            return vec![unsplit_system_span(assembled_system)];
        }
        let base = &assembled_system[..base_len];
        let mut spans = self.system_spans(base);
        let extension_start = base_len + 2;
        spans.extend(extension_spans.iter().enumerate().map(|(index, span)| {
            let start = if index == 0 && span.bytes.start == 0 {
                base_len
            } else {
                extension_start + span.bytes.start
            };
            agent::PromptSpan {
                bytes: start..extension_start + span.bytes.end,
                kind: span.kind,
                label: span.label.clone(),
            }
        }));
        if valid_system_spans(assembled_system, &spans) {
            spans
        } else {
            vec![unsplit_system_span(assembled_system)]
        }
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn anchor_epoch(&self) -> u64 {
        self.anchor_epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn matches(&self, p: &Projection) -> bool {
        let anchor = self.anchor.lock().unwrap_or_else(|e| e.into_inner());
        self.revision.load(std::sync::atomic::Ordering::Acquire) == p.revision
            && anchor.as_ref() == Some(p)
    }

    pub(super) fn confirm(&self, p: Projection, complete: bool) {
        let mut anchor = self.anchor.lock().unwrap_or_else(|e| e.into_inner());
        if self.revision.load(std::sync::atomic::Ordering::Acquire) == p.revision {
            *anchor = complete.then_some(p);
            self.anchor_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }

    pub(super) fn invalidate(&self) {
        let mut anchor = self.anchor.lock().unwrap_or_else(|e| e.into_inner());
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *anchor = None;
    }
}

pub(super) fn surface(ctx: &super::TurnCtx) -> (Vec<protocol::ToolSpec>, String) {
    let snap = ctx.extensions.turn_snapshot(&ctx.bridge);
    let extension = if ctx.inherited_fork_surface.is_some() {
        String::new()
    } else {
        snap.extension_context
    };
    let tools = request_tools(
        ctx.inherited_fork_surface
            .as_ref()
            .map(|surface| surface.tool_specs.as_slice()),
        &snap.tools,
        ctx.bridge.agent_control().is_some(),
        crate::subagents::model::SpawnModels::for_session(ctx).has_grades(),
    );
    (tools, extension)
}

pub(super) fn request_tools(
    inherited_tools: Option<&[protocol::ToolSpec]>,
    current_tools: &tools::ToolSnapshot,
    has_agent_control: bool,
    model_grades: bool,
) -> Vec<protocol::ToolSpec> {
    let Some(inherited_tools) = inherited_tools else {
        return current_tools.definitions();
    };
    let mut specs = inherited_tools.to_owned();
    if has_agent_control && current_tools.contains("spawn_agent") {
        if let Some(spawn) = specs.iter_mut().find(|spec| spec.name == "spawn_agent") {
            tools::SpawnAgentTool::set_model_grades(&mut spawn.parameters, model_grades);
            spawn.description = tools::SpawnAgentTool::DESCRIPTION.to_string();
        }
    }
    if let Some(wait) = specs.iter_mut().find(|spec| spec.name == "wait_agent") {
        if let Some(properties) = wait
            .parameters
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            properties.retain(|name, _| name == "timeout_ms");
        }
        wait.description = tools::WaitAgentTool::DESCRIPTION.to_string();
    }
    specs
}

pub(super) fn project(
    ctx: &super::TurnCtx,
    items: &[protocol::ConversationItem],
    scope: protocol::ProviderScope,
    images: bool,
    tools: Vec<protocol::ToolSpec>,
    extension: &str,
) -> chat::ChatResult<protocol::RequestBuilder> {
    let mut req = protocol::RequestBuilder::copy_model_context(
        items,
        &Default::default(),
        scope,
        tools,
        extension,
        None,
        ctx.events.budget().as_ref(),
    )
    .map_err(|_| chat::ChatError::ContentBudgetExceeded)?;
    req.filter_images(images)
        .map_err(|_| chat::ChatError::ContentBudgetExceeded)?;
    Ok(req)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn projected_usage(
    ctx: &super::TurnCtx,
    items: &[protocol::ConversationItem],
    ledger: &chat::TokenLedger,
    scope: protocol::ProviderScope,
    images: bool,
    tools: Vec<protocol::ToolSpec>,
    extension: &str,
    revision: u64,
) -> (Option<u64>, super::CacheUsageSnapshot) {
    let projection = Projection {
        scope: scope.clone(),
        images,
        revision,
    };
    let valid = ctx.context_state.matches(&projection);
    let used = projected_used_from_request(
        ledger,
        valid,
        images,
        project(ctx, items, scope, images, tools, extension),
    );
    (
        used,
        super::CacheUsageSnapshot::for_projection(ledger, valid),
    )
}

fn projected_used_from_request(
    ledger: &chat::TokenLedger,
    valid: bool,
    images: bool,
    request: chat::ChatResult<protocol::RequestBuilder>,
) -> Option<u64> {
    let req = request.ok()?;
    let estimate = sampler::estimate_request_token_budget(&req);
    Some(occupancy(ledger, valid, images, estimate).used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_diagnostics_use_part_kinds_without_exposing_labels() {
        use protocol::{ApiBackend, ConversationItem, ConversationRequest, ProviderScope};
        let state = ContextState::default();
        let backend = ApiBackend::Responses;
        let observe = |text: &str, kind| {
            let request = ConversationRequest::new(
                ProviderScope::new(backend, "provider", "model"),
                vec![
                    ConversationItem::system(text),
                    ConversationItem::user("hello"),
                ],
                vec![],
            );
            let body = protocol::conversation::responses::encode_responses(&request).unwrap();
            let span = match kind {
                Some(kind) => agent::PromptSpan {
                    kind,
                    bytes: 0..text.len(),
                    label: "private file or skill name".to_owned(),
                },
                None => unsplit_system_span(text),
            };
            state
                .guard_main_request(request.into(), 0, false, &[span])
                .prefix_diagnostic(backend, &body, 0)
        };
        for (kind, expected) in [
            (Some(agent::PartKind::Project), "project"),
            (Some(agent::PartKind::Extension), "extension"),
            (Some(agent::PartKind::System), "system"),
            (None, "unknown"),
        ] {
            let _ = observe("first", kind);
            let event = observe("second", kind).unwrap();
            assert_eq!(event.changed_sections, expected);
            assert!(!format!("{event:?}").contains("private"));
        }
    }

    #[test]
    fn empty_fork_requests_do_not_seed_or_replace_the_session_prefix() {
        use protocol::{ApiBackend, ConversationItem, ConversationRequest, ProviderScope};
        let state = ContextState::default();
        let backend = ApiBackend::Responses;
        let observe = |text: &str, fork, epoch| {
            let request = ConversationRequest::new(
                ProviderScope::new(backend, "provider", "model"),
                vec![
                    ConversationItem::system(text),
                    ConversationItem::user("hello"),
                ],
                vec![],
            );
            let body = protocol::conversation::responses::encode_responses(&request).unwrap();
            state
                .guard_main_request(request.into(), epoch, fork, &[])
                .prefix_drift(backend, &body, 0)
        };
        assert_eq!(observe("fork", true, 0), None);
        assert_eq!(observe("main", false, 0), None);
        assert_eq!(observe("fork", true, 0), None);
        assert_eq!(observe("main", false, 0), None);
        assert_eq!(observe("changed", false, 0), Some("system"));
        assert_eq!(observe("compacted", false, 1), None);
    }

    #[test]
    fn projection_rejects_old_anchor() {
        let ledger = chat::TokenLedger {
            authoritative_total: Some(100000),
            estimated_since_model: 12,
            total_input_tokens: 123,
            ..Default::default()
        };
        let e = sampler::RequestTokenEstimate::from_raw_for_test(31250, 40000);
        let b = occupancy(&ledger, false, true, e);
        assert_eq!((b.used, b.decision, b.provider), (31250, 40000, false));
        assert_eq!(occupancy(&ledger, true, true, e).decision, 100012);
        assert_eq!(occupancy(&ledger, true, false, e).decision, 40000);
        assert_eq!(ledger.total_input_tokens, 123);
    }

    #[test]
    fn context_state_rejects_stale_revision_and_scope_mismatch() {
        let state = ContextState::default();
        let scope_a =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model-a");
        let scope_b =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model-b");
        let rev0 = state.revision();
        let proj_a = Projection {
            scope: scope_a.clone(),
            images: true,
            revision: rev0,
        };
        let proj_b = Projection {
            scope: scope_b,
            images: true,
            revision: rev0,
        };
        assert!(!state.matches(&proj_a));
        let before = state.anchor_epoch();
        state.confirm(proj_a.clone(), true);
        assert_ne!(state.anchor_epoch(), before);
        assert!(state.matches(&proj_a));
        assert!(!state.matches(&proj_b));
        assert!(!state.matches(&Projection {
            scope: scope_a.clone(),
            images: false,
            revision: rev0,
        }));

        state.invalidate();
        assert!(!state.matches(&proj_a));
        // Late response from old revision must not restore the old anchor.
        state.confirm(proj_a.clone(), true);
        assert!(!state.matches(&proj_a));

        let rev1 = state.revision();
        let proj_a_v1 = Projection {
            scope: scope_a,
            images: true,
            revision: rev1,
        };
        state.confirm(proj_a_v1.clone(), false);
        assert!(!state.matches(&proj_a_v1));
        state.confirm(proj_a_v1.clone(), true);
        assert!(state.matches(&proj_a_v1));
        // Stale non-complete response from old revision must not clear the new anchor.
        state.confirm(proj_a, false);
        assert!(state.matches(&proj_a_v1));
    }

    #[test]
    fn system_spans_require_matching_digest_and_boundaries() {
        let state = ContextState::default();
        let spans = vec![agent::PromptSpan {
            bytes: 0..3,
            kind: agent::PartKind::System,
            label: "system".into(),
        }];
        state.set_system("abc", spans.clone());
        assert_eq!(state.system_spans("abc"), spans);
        assert_eq!(
            state.system_spans("abd")[0].label,
            "System prompt (unsplit)"
        );
        state.set_system(
            "中",
            vec![agent::PromptSpan {
                bytes: 1..2,
                kind: agent::PartKind::System,
                label: "invalid".into(),
            }],
        );
        assert_eq!(state.system_spans("中")[0].label, "System prompt (unsplit)");
    }

    #[test]
    fn request_spans_cover_extension_separator_and_utf8_boundaries() {
        let state = ContextState::default();
        let base_spans = vec![agent::PromptSpan {
            bytes: 0.."基".len(),
            kind: agent::PartKind::System,
            label: "base".into(),
        }];
        state.set_system("基", base_spans.clone());
        let extension = "工具";
        let extension_spans = vec![agent::PromptSpan {
            bytes: 0..extension.len(),
            kind: agent::PartKind::Extension,
            label: "extension".into(),
        }];
        let assembled = "基\n\n工具";
        let spans = state.request_system_spans(assembled, extension, &extension_spans);
        assert_eq!(spans[0], base_spans[0]);
        assert_eq!(spans[1].bytes, 3..11);
        assert_eq!(spans[1].label, "extension");
        assert_eq!(assembled.get(spans[1].bytes.clone()), Some("\n\n工具"));
        assert_eq!(
            state.request_system_spans("基\n\n改", extension, &extension_spans)[0].label,
            "System prompt (unsplit)"
        );
    }

    #[test]
    fn projection_failure_keeps_used_unknown() {
        let ledger = chat::TokenLedger {
            authoritative_total: Some(100_000),
            estimated_since_model: 12,
            ..Default::default()
        };
        assert_eq!(
            projected_used_from_request(
                &ledger,
                true,
                true,
                Err(chat::ChatError::ContentBudgetExceeded),
            ),
            None
        );
    }

    #[test]
    fn snapshot_identity_rejects_window_and_authorization_changes() {
        let initial = SnapshotIdentity {
            windows: sampler::ModelWindows::new(
                Some(sampler::WindowValue {
                    tokens: 64_000,
                    kind: sampler::WindowKind::Catalog,
                }),
                4_096,
            ),
            auth_generation: Some(7),
        };
        assert!(snapshot_identity_stable(initial, initial));
        assert!(!snapshot_identity_stable(
            initial,
            SnapshotIdentity {
                windows: sampler::ModelWindows::new(
                    Some(sampler::WindowValue {
                        tokens: 128_000,
                        kind: sampler::WindowKind::Catalog,
                    }),
                    4_096,
                ),
                ..initial
            }
        ));
        assert!(!snapshot_identity_stable(
            initial,
            SnapshotIdentity {
                auth_generation: Some(8),
                ..initial
            }
        ));
    }

    #[test]
    fn fork_request_tools_are_the_tools_used_for_projection() {
        let inherited = vec![protocol::ToolSpec {
            name: "captured_tool".into(),
            description: "captured".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let current = tools::ToolSnapshot::default();
        assert_eq!(
            request_tools(Some(&inherited), &current, false, false),
            inherited
        );
        assert_eq!(
            request_tools(None, &current, false, false),
            current.definitions()
        );
    }

    #[test]
    fn fork_visible_tools_refresh_match_turn_path() {
        let mut bridge = tools::ToolBridge::mvp();
        bridge.register_agents(
            crate::subagents::AgentControlSlot::new(),
            tools::WaitBounds::default(),
        );
        let current = bridge.snapshot();
        let mut inherited = current.definitions();
        let spawn = inherited
            .iter_mut()
            .find(|spec| spec.name == "spawn_agent")
            .expect("spawn_agent in fork surface");
        tools::SpawnAgentTool::set_model_grades(&mut spawn.parameters, false);
        spawn.description = "stale spawn declaration".into();
        let wait = inherited
            .iter_mut()
            .find(|spec| spec.name == "wait_agent")
            .expect("wait_agent in fork surface");
        wait.parameters["properties"]["stale"] = serde_json::json!({"type": "string"});
        wait.description = "stale wait declaration".into();

        let visible = request_tools(Some(&inherited), &current, true, true);
        assert_eq!(
            visible
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            inherited
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>()
        );
        let visible_spawn = visible
            .iter()
            .find(|spec| spec.name == "spawn_agent")
            .expect("visible spawn_agent");
        assert!(visible_spawn.parameters["properties"]
            .get("model")
            .is_some());
        assert_eq!(
            visible_spawn.description,
            tools::SpawnAgentTool::DESCRIPTION
        );
        let visible_wait = visible
            .iter()
            .find(|spec| spec.name == "wait_agent")
            .expect("visible wait_agent");
        assert_eq!(
            visible_wait.parameters["properties"]
                .as_object()
                .expect("wait properties")
                .keys()
                .collect::<Vec<_>>(),
            vec!["timeout_ms"]
        );
        assert_eq!(visible_wait.description, tools::WaitAgentTool::DESCRIPTION);
    }
}
