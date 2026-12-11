use std::collections::BTreeSet;

use protocol::{ApiBackend, ConversationItem, ConversationRequest, ProviderScope, ToolSpec};
use sampler::EndpointUpdate;

const MIN_SUMMARY_TOKEN_CAP: u64 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSwitchFitStatus {
    NoOp,
    DirectFit,
    Compacted,
    SkippedUnknownWindow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSwitchSuccess {
    pub route_name: String,
    pub model_id: String,
    pub fit_status: ModelSwitchFitStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSwitchError {
    ModelUnchanged { reason: String },
    CompactedModelUnchanged { reason: String },
    UnconfirmedSamplingBlocked { reason: String },
}

#[allow(dead_code)] // Consumed by Task 3 model-switch orchestrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetBudgetResolution {
    UnknownWindow,
    InvalidConfig,
    Known {
        window: u64,
        max_output: Option<u32>,
        reserve: u64,
        budget: u64,
    },
}

#[allow(dead_code)] // Consumed by Task 3 model-switch orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetPreflightDecision {
    UnknownWindow,
    DirectFit {
        input_tokens: u64,
        budget: u64,
    },
    NeedsCompaction {
        input_tokens: u64,
        budget: u64,
        min_skeleton_tokens: u64,
        summary_token_cap: u32,
        require_verbatim_current_scope: bool,
    },
    Reject {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CrossProviderSummary {
    pub requires_compaction: bool,
    pub require_verbatim_current_scope: bool,
}

/// Resolve the effective input budget for a target endpoint without treating
/// synthesized defaults (`256_000` / `8_192`) as authoritative unless discovered.
#[allow(dead_code)] // Consumed by Task 3 model-switch orchestrator.
pub(crate) fn resolve_target_budget(
    endpoint: &EndpointUpdate,
    discovered: (Option<u64>, Option<u32>),
) -> TargetBudgetResolution {
    let known_w = if endpoint.context_window_overridden {
        (endpoint.context_window > 0).then_some(endpoint.context_window)
    } else {
        discovered.0.filter(|&w| w > 0)
    };
    let Some(window) = known_w else {
        return TargetBudgetResolution::UnknownWindow;
    };

    let known_o = if endpoint.max_completion_tokens_overridden {
        (endpoint.max_completion_tokens > 0).then_some(endpoint.max_completion_tokens)
    } else {
        discovered.1.filter(|&o| o > 0)
    };
    if known_o.is_some_and(|o| u64::from(o) >= window) {
        return TargetBudgetResolution::InvalidConfig;
    }

    let floor_15 = ((u128::from(window) * 15) / 100) as u64;
    let reserve = match known_o {
        Some(o) => u64::from(o).min(floor_15),
        None => floor_15,
    };
    TargetBudgetResolution::Known {
        window,
        max_output: known_o,
        reserve,
        budget: window - reserve,
    }
}

/// Project `items` onto `target_scope` and estimate request input tokens plus
/// whether any image attachments are omitted for `target_accepts_images`.
#[allow(dead_code)] // Consumed by Task 3 model-switch orchestrator.
pub(crate) fn estimate_target_reading_view_tokens(
    items: &[ConversationItem],
    environment: &str,
    extension_context: &str,
    tool_defs: &[ToolSpec],
    target_scope: &ProviderScope,
    target_accepts_images: bool,
) -> (u64, bool) {
    let mut working = items.to_vec();
    if !environment.is_empty() && !working.iter().any(ConversationItem::is_environment_context) {
        protocol::apply_environment_context(&mut working, environment.to_owned());
    }
    chat::attach_extension_context(&mut working, extension_context);
    let protocol::ImageFilter {
        items: filtered,
        omitted,
    } = protocol::filter_images_for_model(&working, target_accepts_images);
    let request = ConversationRequest::new(target_scope.clone(), filtered, tool_defs.to_vec());
    (
        sampler::estimate_request_token_budget(&request).input_tokens(),
        omitted,
    )
}

pub(crate) fn is_target_replayable_reasoning(
    reasoning: &protocol::ReasoningItem,
    target_scope: &ProviderScope,
) -> bool {
    reasoning.scope == *target_scope
}

pub(crate) fn is_target_replayable_backend_tool_call(
    call: &protocol::BackendToolCallItem,
    target_scope: &ProviderScope,
) -> bool {
    call.scope == *target_scope && target_scope.backend == ApiBackend::Responses
}

fn is_assistant_turn_item(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Reasoning(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
    )
}

fn assistant_has_non_empty_output(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Assistant(a) if !a.content.trim().is_empty() || !a.tool_calls.is_empty()
    )
}

/// Inspect assistant turns in `items` for items that `target_scope` will drop on
/// wire replay, classifying whether compaction can preserve them or must reject.
pub(crate) fn inspect_cross_provider_history(
    items: &[ConversationItem],
    current_scope: &ProviderScope,
    target_scope: &ProviderScope,
) -> Result<CrossProviderSummary, String> {
    let mut requires_compaction = false;
    let mut require_verbatim_current_scope = false;
    let mut idx = 0usize;

    while idx < items.len() {
        if !is_assistant_turn_item(&items[idx]) {
            idx += 1;
            continue;
        }
        let mut end = idx + 1;
        while end < items.len() && is_assistant_turn_item(&items[end]) {
            end += 1;
        }
        let group = &items[idx..end];
        let has_non_empty_assistant = group.iter().any(assistant_has_non_empty_output);

        for item in group {
            match item {
                ConversationItem::Reasoning(reasoning) => {
                    if is_target_replayable_reasoning(reasoning, target_scope)
                        || has_non_empty_assistant
                        || reasoning.is_empty()
                    {
                        continue;
                    }
                    requires_compaction = true;
                    if reasoning
                        .display_text()
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty())
                    {
                        continue;
                    }
                    if reasoning.scope == *current_scope {
                        require_verbatim_current_scope = true;
                    } else {
                        return Err(
                            "cannot switch models: conversation contains unconvertible reasoning from another provider"
                                .into(),
                        );
                    }
                }
                ConversationItem::BackendToolCall(call) => {
                    if is_target_replayable_backend_tool_call(call, target_scope) {
                        continue;
                    }
                    requires_compaction = true;
                    if call
                        .summary
                        .as_deref()
                        .is_some_and(|summary| !summary.trim().is_empty())
                    {
                        continue;
                    }
                    if call.scope == *current_scope
                        && current_scope.backend == ApiBackend::Responses
                    {
                        require_verbatim_current_scope = true;
                    } else {
                        return Err(
                            "cannot switch models: conversation contains a summaryless foreign backend tool call"
                                .into(),
                        );
                    }
                }
                ConversationItem::Assistant(_) => {}
                _ => unreachable!("filtered by is_assistant_turn_item"),
            }
        }
        idx = end;
    }

    Ok(CrossProviderSummary {
        requires_compaction,
        require_verbatim_current_scope,
    })
}

fn build_target_skeleton(
    visible_items: &[ConversationItem],
    summary_seed: &str,
    environment: &str,
) -> Result<Vec<ConversationItem>, String> {
    let assembled = chat::assemble_compacted_history_with(
        visible_items,
        summary_seed,
        chat::CompactAssembleOptions {
            tail_token_budget: 0,
            extra_reminders: Vec::new(),
        },
    )
    .map_err(|err| format!("cannot compact conversation for target model: {err:?}"))?;
    let dropped = chat::drop_working_tail(assembled);
    let mut skeleton = chat::overlay_live_envelope(dropped, visible_items);
    if !environment.is_empty() {
        protocol::apply_environment_context(&mut skeleton, environment.to_owned());
    }
    Ok(skeleton)
}

/// Evaluate whether `items` can switch directly to `target_endpoint`, requires
/// target-constrained compaction first, or must be rejected before switching.
#[allow(dead_code)] // Consumed by Task 3 model-switch orchestrator.
#[allow(clippy::too_many_arguments)]
pub(crate) fn preflight_target_switch(
    items: &[ConversationItem],
    excluded_prompt_indexes: &BTreeSet<u64>,
    environment: &str,
    extension_context: &str,
    tool_defs: &[ToolSpec],
    current_scope: &ProviderScope,
    target_scope: &ProviderScope,
    target_endpoint: &EndpointUpdate,
    discovered_windows: (Option<u64>, Option<u32>),
) -> TargetPreflightDecision {
    let budget = match resolve_target_budget(target_endpoint, discovered_windows) {
        TargetBudgetResolution::UnknownWindow => return TargetPreflightDecision::UnknownWindow,
        TargetBudgetResolution::InvalidConfig => {
            return TargetPreflightDecision::Reject {
                reason: "target model configuration has max output tokens >= context window".into(),
            }
        }
        TargetBudgetResolution::Known { budget, .. } => budget,
    };

    let visible = chat::omit_excluded_turns(items, excluded_prompt_indexes);
    let compat = match inspect_cross_provider_history(&visible, current_scope, target_scope) {
        Ok(compat) => compat,
        Err(reason) => return TargetPreflightDecision::Reject { reason },
    };

    let (input_tokens, _) = estimate_target_reading_view_tokens(
        &visible,
        environment,
        extension_context,
        tool_defs,
        target_scope,
        target_endpoint.accepts_images,
    );

    if !compat.requires_compaction && input_tokens <= budget {
        return TargetPreflightDecision::DirectFit {
            input_tokens,
            budget,
        };
    }

    if !chat::is_compactable(&visible) {
        return TargetPreflightDecision::Reject {
            reason: format!(
                "non-compactable conversation ({input_tokens} tokens) exceeds target budget ({budget} tokens)"
            ),
        };
    }

    let anchor_slice = chat::last_turn_anchor_index(&visible)
        .map_or(visible.as_slice(), |anchor| &visible[anchor..]);
    if let Err(reason) = inspect_cross_provider_history(anchor_slice, current_scope, target_scope) {
        return TargetPreflightDecision::Reject { reason };
    }

    let seed = "x".repeat(super::compact::MIN_SUMMARY_SEED_CHARS);
    let min_skeleton = match build_target_skeleton(&visible, &seed, environment) {
        Ok(skeleton) => skeleton,
        Err(reason) => return TargetPreflightDecision::Reject { reason },
    };
    let (min_skeleton_tokens, _) = estimate_target_reading_view_tokens(
        &min_skeleton,
        environment,
        extension_context,
        tool_defs,
        target_scope,
        target_endpoint.accepts_images,
    );
    if min_skeleton_tokens > budget {
        return TargetPreflightDecision::Reject {
            reason: format!(
                "minimal compacted context ({min_skeleton_tokens} tokens) exceeds target budget ({budget} tokens)"
            ),
        };
    }

    let base_skeleton = match build_target_skeleton(&visible, "", environment) {
        Ok(skeleton) => skeleton,
        Err(reason) => return TargetPreflightDecision::Reject { reason },
    };
    let (base_without_seed_tokens, _) = estimate_target_reading_view_tokens(
        &base_skeleton,
        environment,
        extension_context,
        tool_defs,
        target_scope,
        target_endpoint.accepts_images,
    );
    let remaining = budget.saturating_sub(base_without_seed_tokens);
    if remaining < MIN_SUMMARY_TOKEN_CAP {
        return TargetPreflightDecision::Reject {
            reason: format!(
                "insufficient summary budget ({remaining} tokens) inside target budget ({budget} tokens)"
            ),
        };
    }

    let summary_token_cap = remaining.clamp(MIN_SUMMARY_TOKEN_CAP, u64::from(u32::MAX)) as u32;
    TargetPreflightDecision::NeedsCompaction {
        input_tokens,
        budget,
        min_skeleton_tokens,
        summary_token_cap,
        require_verbatim_current_scope: compat.require_verbatim_current_scope,
    }
}

/// Re-verify post-compaction history against the target budget and compatibility
/// invariants, returning `Ok(images_omitted)` on success.
#[allow(dead_code)] // Consumed by Task 3 model-switch orchestrator.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_final_target_fit(
    items: &[ConversationItem],
    excluded_prompt_indexes: &BTreeSet<u64>,
    environment: &str,
    extension_context: &str,
    tool_defs: &[ToolSpec],
    target_scope: &ProviderScope,
    target_accepts_images: bool,
    current_scope: &ProviderScope,
    budget: u64,
) -> Result<bool, String> {
    let visible = chat::omit_excluded_turns(items, excluded_prompt_indexes);
    let compat = inspect_cross_provider_history(&visible, current_scope, target_scope)?;
    if compat.requires_compaction {
        return Err("compacted history still contains non-target-compatible turn items".into());
    }
    let (tokens, omitted) = estimate_target_reading_view_tokens(
        &visible,
        environment,
        extension_context,
        tool_defs,
        target_scope,
        target_accepts_images,
    );
    if tokens > budget {
        return Err(format!(
            "post-compaction target context ({tokens} tokens) exceeds target budget ({budget} tokens)"
        ));
    }
    Ok(omitted)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use chat::{TokenLedger, CONTINUATION_PREFIX};
    use protocol::{
        ApiBackend, AuthScheme, BackendToolCallItem, ConversationItem, ImageRef, ProviderRawItem,
        ProviderScope, ReasoningItem, ToolSpec,
    };
    use sampler::{EndpointUpdate, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS};

    use super::*;

    fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
        ProviderScope::new(backend, provider_id, model)
    }

    fn test_endpoint(
        backend: ApiBackend,
        model: &str,
        context_window: u64,
        context_window_overridden: bool,
        max_completion_tokens: u32,
        max_completion_tokens_overridden: bool,
        accepts_images: bool,
    ) -> EndpointUpdate {
        EndpointUpdate {
            base_url: "https://api.example.com/v1".into(),
            api_key: None,
            api_backend: backend,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            query_params: Vec::new(),
            model: model.into(),
            context_window,
            max_completion_tokens,
            context_window_overridden,
            max_completion_tokens_overridden,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images,
        }
    }

    fn raw_json(json: &str) -> ProviderRawItem {
        ProviderRawItem::new(json.to_owned()).expect("valid json")
    }

    fn env_tag(cwd: &str) -> String {
        format!(
            "{}\n<cwd>{cwd}</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        )
    }

    #[test]
    fn budget_treats_unoverridden_defaults_as_unknown_and_small_window_omitted_max_output_as_valid()
    {
        let unoverridden = test_endpoint(
            ApiBackend::ChatCompletions,
            "m",
            DEFAULT_CONTEXT_WINDOW,
            false,
            DEFAULT_MAX_COMPLETION_TOKENS,
            false,
            true,
        );
        assert_eq!(
            resolve_target_budget(&unoverridden, (None, None)),
            TargetBudgetResolution::UnknownWindow
        );

        let zero_window = test_endpoint(
            ApiBackend::ChatCompletions,
            "m",
            0,
            true,
            DEFAULT_MAX_COMPLETION_TOKENS,
            false,
            true,
        );
        assert_eq!(
            resolve_target_budget(&zero_window, (Some(64_000), None)),
            TargetBudgetResolution::UnknownWindow
        );

        let small_window_omitted_output = test_endpoint(
            ApiBackend::ChatCompletions,
            "m",
            4_096,
            true,
            DEFAULT_MAX_COMPLETION_TOKENS,
            false,
            true,
        );
        assert_eq!(
            resolve_target_budget(&small_window_omitted_output, (None, None)),
            TargetBudgetResolution::Known {
                window: 4_096,
                max_output: None,
                reserve: 614,
                budget: 3_482,
            }
        );

        for invalid_out in [4_096u32, 8_192u32] {
            let invalid = test_endpoint(
                ApiBackend::ChatCompletions,
                "m",
                4_096,
                true,
                invalid_out,
                true,
                true,
            );
            assert_eq!(
                resolve_target_budget(&invalid, (None, None)),
                TargetBudgetResolution::InvalidConfig
            );
        }

        let cases = [
            (
                (128_000, true, 16_384, true),
                (None, None),
                Some(16_384),
                16_384,
                111_616,
            ),
            (
                (32_000, true, 16_000, true),
                (None, None),
                Some(16_000),
                4_800,
                27_200,
            ),
            (
                (32_000, true, DEFAULT_MAX_COMPLETION_TOKENS, false),
                (None, None),
                None,
                4_800,
                27_200,
            ),
            (
                (32_768, true, DEFAULT_MAX_COMPLETION_TOKENS, false),
                (None, None),
                None,
                4_915,
                27_853,
            ),
        ];
        for ((w, w_ov, o, o_ov), discovered, exp_o, exp_r, exp_b) in cases {
            let ep = test_endpoint(ApiBackend::ChatCompletions, "m", w, w_ov, o, o_ov, true);
            assert_eq!(
                resolve_target_budget(&ep, discovered),
                TargetBudgetResolution::Known {
                    window: w,
                    max_output: exp_o,
                    reserve: exp_r,
                    budget: exp_b,
                }
            );
        }

        let target_scope = scope(ApiBackend::ChatCompletions, "target", "small");
        let current_scope = scope(ApiBackend::ChatCompletions, "cur", "big");
        let padded_items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("hello", 1),
            ConversationItem::assistant("x".repeat(4_000), Vec::new()),
            ConversationItem::indexed_user("tail", 2),
        ];
        let env = env_tag("/repo");
        let (padded_tokens, _) =
            estimate_target_reading_view_tokens(&padded_items, &env, "", &[], &target_scope, true);
        let fit_ep = test_endpoint(
            ApiBackend::ChatCompletions,
            "small",
            padded_tokens + 16,
            true,
            16,
            true,
            true,
        );
        assert_eq!(
            preflight_target_switch(
                &padded_items,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &fit_ep,
                (None, None),
            ),
            TargetPreflightDecision::DirectFit {
                input_tokens: padded_tokens,
                budget: padded_tokens,
            }
        );
        let overflow_ep = test_endpoint(
            ApiBackend::ChatCompletions,
            "small",
            padded_tokens - 1 + 16,
            true,
            16,
            true,
            true,
        );
        assert!(matches!(
            preflight_target_switch(
                &padded_items,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &overflow_ep,
                (None, None),
            ),
            TargetPreflightDecision::NeedsCompaction { input_tokens, budget, .. }
            if input_tokens == padded_tokens && budget == padded_tokens - 1
        ));
    }

    #[test]
    fn target_reading_view_applies_target_image_filtering_and_excluded_turns() {
        let current_scope = scope(ApiBackend::ChatCompletions, "old", "old-model");
        let target_scope = scope(ApiBackend::ChatCompletions, "new", "new-model");
        let mut img_user = ConversationItem::indexed_user("look at screenshot", 1);
        if let ConversationItem::User(ref mut u) = img_user {
            u.images.push(ImageRef::path("/tmp/shot.png"));
        }
        let items = vec![
            ConversationItem::system("sys"),
            img_user,
            ConversationItem::assistant("saw it", Vec::new()),
            ConversationItem::indexed_user("large excluded turn ".repeat(200), 2),
            ConversationItem::assistant("large excluded reply ".repeat(200), Vec::new()),
            ConversationItem::indexed_user("final question", 3),
        ];
        let env = env_tag("/repo");

        let (tokens_text_only, omitted_text_only) =
            estimate_target_reading_view_tokens(&items, &env, "", &[], &target_scope, false);
        let (tokens_with_images, omitted_with_images) =
            estimate_target_reading_view_tokens(&items, &env, "", &[], &target_scope, true);
        assert!(omitted_text_only);
        assert!(!omitted_with_images);
        assert!(tokens_with_images > tokens_text_only + 5_000);
        // Persisted items remain untouched with ImageRef intact.
        assert!(matches!(
            &items[1],
            ConversationItem::User(u) if u.images.len() == 1
        ));

        let mut excluded = BTreeSet::new();
        excluded.insert(2);
        // Artificially tiny old-model TokenLedger must never mask target reading view.
        let _tiny_ledger = TokenLedger {
            authoritative_total: Some(10),
            last_input_tokens: Some(10),
            ..Default::default()
        };
        let ep_fits_after_exclusion = test_endpoint(
            ApiBackend::ChatCompletions,
            "new-model",
            4_000,
            true,
            100,
            true,
            false,
        );
        let decision = preflight_target_switch(
            &items,
            &excluded,
            &env,
            "",
            &[],
            &current_scope,
            &target_scope,
            &ep_fits_after_exclusion,
            (None, None),
        );
        assert!(matches!(
            decision,
            TargetPreflightDecision::DirectFit { input_tokens, budget: 3_900 }
            if input_tokens < 500
        ));

        let ep_small = test_endpoint(
            ApiBackend::ChatCompletions,
            "new-model",
            2_000,
            true,
            100,
            true,
            true,
        );
        // With target_accepts_images = true and small budget, tiny old-model ledger does NOT mask the image weight.
        let img_overflow = preflight_target_switch(
            &items,
            &BTreeSet::new(),
            &env,
            "",
            &[],
            &current_scope,
            &target_scope,
            &ep_small,
            (None, None),
        );
        assert!(matches!(
            img_overflow,
            TargetPreflightDecision::NeedsCompaction { input_tokens, budget: 1_900, .. }
            if input_tokens > 6_000
        ));
    }

    #[test]
    fn preflight_classifies_cross_provider_reasoning_and_backend_tool_calls_and_irreducible_skeleton(
    ) {
        let current_scope = scope(ApiBackend::Responses, "openai", "gpt-cur");
        let target_scope = scope(ApiBackend::ChatCompletions, "other", "deepseek-target");
        let third_scope = scope(ApiBackend::Messages, "anthropic", "claude-third");
        let env = env_tag("/repo");
        let big_ep = test_endpoint(
            ApiBackend::ChatCompletions,
            "deepseek-target",
            64_000,
            true,
            4_096,
            true,
            false,
        );

        // 1. Foreign Reasoning alongside non-empty Assistant text with I <= B -> DirectFit
        let with_assistant = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::Reasoning(ReasoningItem {
                scope: current_scope.clone(),
                text: None,
                encrypted: Some("enc".into()),
                id: Some("rs1".into()),
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::assistant("visible answer", Vec::new()),
        ];
        assert!(matches!(
            preflight_target_switch(
                &with_assistant,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::DirectFit { .. }
        ));

        // 2. Sole-output foreign Reasoning with display_text().is_some() -> NeedsCompaction { require_verbatim_current_scope: false }
        let sole_display_reasoning = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::Reasoning(ReasoningItem {
                scope: third_scope.clone(),
                text: Some("visible thought".into()),
                encrypted: None,
                id: None,
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::indexed_user("u2", 2),
        ];
        assert!(matches!(
            preflight_target_switch(
                &sole_display_reasoning,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::NeedsCompaction {
                require_verbatim_current_scope: false,
                ..
            }
        ));

        // 3. Sole-output foreign Reasoning with display_text().is_none() and r.scope == current_scope -> require_verbatim_current_scope: true
        let sole_current_encrypted = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::Reasoning(ReasoningItem {
                scope: current_scope.clone(),
                text: None,
                encrypted: Some("opaque".into()),
                id: Some("rs2".into()),
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::indexed_user("u2", 2),
        ];
        assert!(matches!(
            preflight_target_switch(
                &sole_current_encrypted,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::NeedsCompaction {
                require_verbatim_current_scope: true,
                ..
            }
        ));

        // 4. Sole-output foreign Reasoning with display_text().is_none() and r.scope != current_scope -> Reject
        let sole_third_encrypted = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::Reasoning(ReasoningItem {
                scope: third_scope.clone(),
                text: None,
                encrypted: Some("opaque".into()),
                id: Some("rs3".into()),
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::indexed_user("u2", 2),
        ];
        assert!(matches!(
            preflight_target_switch(
                &sole_third_encrypted,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::Reject { .. }
        ));

        // 5. Foreign BackendToolCall with summary: Some("ran web search") -> NeedsCompaction { require_verbatim_current_scope: false }
        let btc_with_summary = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: third_scope.clone(),
                id: "btc1".into(),
                name: "web_search".into(),
                raw: raw_json(r#"{"type":"web_search_call"}"#),
                summary: Some("ran web search".into()),
            }),
            ConversationItem::assistant("answer", Vec::new()),
        ];
        assert!(matches!(
            preflight_target_switch(
                &btc_with_summary,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::NeedsCompaction {
                require_verbatim_current_scope: false,
                ..
            }
        ));

        // 6. Foreign BackendToolCall with summary: None and b.scope == current_scope && current_scope.backend == Responses -> require_verbatim_current_scope: true
        let btc_current_no_summary = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: current_scope.clone(),
                id: "btc2".into(),
                name: "web_search".into(),
                raw: raw_json(r#"{"type":"web_search_call"}"#),
                summary: None,
            }),
            ConversationItem::assistant("answer", Vec::new()),
        ];
        assert!(matches!(
            preflight_target_switch(
                &btc_current_no_summary,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::NeedsCompaction {
                require_verbatim_current_scope: true,
                ..
            }
        ));

        // 7. Foreign BackendToolCall with summary: None from a non-current scope -> Reject
        let btc_third_no_summary = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: third_scope.clone(),
                id: "btc3".into(),
                name: "web_search".into(),
                raw: raw_json(r#"{"type":"web_search_call"}"#),
                summary: None,
            }),
            ConversationItem::assistant("answer", Vec::new()),
        ];
        assert!(matches!(
            preflight_target_switch(
                &btc_third_no_summary,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &big_ep,
                (None, None),
            ),
            TargetPreflightDecision::Reject { .. }
        ));

        // 8. Non-compactable history (!is_compactable(&items), including empty startup [System]) with I > B -> Reject
        let startup_only = vec![ConversationItem::system("S".repeat(2_000))];
        let tiny_ep = test_endpoint(
            ApiBackend::ChatCompletions,
            "deepseek-target",
            400,
            true,
            50,
            true,
            false,
        );
        assert!(matches!(
            preflight_target_switch(
                &startup_only,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &current_scope,
                &target_scope,
                &tiny_ep,
                (None, None),
            ),
            TargetPreflightDecision::Reject { .. }
        ));

        // 9. Compactable history whose minimal irreducible target skeleton exceeds B -> Reject
        let huge_skeleton = vec![
            ConversationItem::system("S".repeat(4_000)),
            ConversationItem::system_reminder("<fork_context session_id=\"s1\">ctx</fork_context>"),
            ConversationItem::indexed_user("U".repeat(4_000), 1),
            ConversationItem::assistant("old", Vec::new()),
            ConversationItem::indexed_user("L".repeat(4_000), 2),
            ConversationItem::assistant("tail", Vec::new()),
        ];
        let tool_defs = vec![ToolSpec {
            name: "read_file".into(),
            description: "D".repeat(400),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let tight_skeleton_ep = test_endpoint(
            ApiBackend::ChatCompletions,
            "deepseek-target",
            1_500,
            true,
            100,
            true,
            false,
        );
        assert!(matches!(
            preflight_target_switch(
                &huge_skeleton,
                &BTreeSet::new(),
                &env,
                "ext",
                &tool_defs,
                &current_scope,
                &target_scope,
                &tight_skeleton_ep,
                (None, None),
            ),
            TargetPreflightDecision::Reject { .. }
        ));

        // 9b. Even if min_skeleton_tokens (500-char seed = 125 tokens) <= B, remaining < 128 -> Reject
        let base_skeleton = build_target_skeleton(&huge_skeleton, "", &env).unwrap();
        let (base_tokens, _) = estimate_target_reading_view_tokens(
            &base_skeleton,
            &env,
            "ext",
            &tool_defs,
            &target_scope,
            false,
        );
        let tiny_headroom_ep = test_endpoint(
            ApiBackend::ChatCompletions,
            "deepseek-target",
            base_tokens + 127 + 200,
            true,
            200,
            true,
            false,
        );
        assert!(matches!(
            preflight_target_switch(
                &huge_skeleton,
                &BTreeSet::new(),
                &env,
                "ext",
                &tool_defs,
                &current_scope,
                &target_scope,
                &tiny_headroom_ep,
                (None, None),
            ),
            TargetPreflightDecision::Reject { .. }
        ));

        // 10. verify_final_target_fit rejects remaining foreign BackendToolCall and oversized result,
        //     and returns Ok(omitted) on clean fit.
        let mut clean_compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}{}", "x".repeat(500))),
        ];
        assert_eq!(
            verify_final_target_fit(
                &clean_compacted,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &target_scope,
                false,
                &current_scope,
                4_000,
            ),
            Ok(false)
        );
        if let ConversationItem::User(ref mut u) = clean_compacted[1] {
            u.images.push(ImageRef::path("/tmp/tail.png"));
        }
        assert_eq!(
            verify_final_target_fit(
                &clean_compacted,
                &BTreeSet::new(),
                &env,
                "",
                &[],
                &target_scope,
                false,
                &current_scope,
                4_000,
            ),
            Ok(true)
        );
        assert!(verify_final_target_fit(
            &clean_compacted,
            &BTreeSet::new(),
            &env,
            "",
            &[],
            &target_scope,
            true,
            &current_scope,
            4_000,
        )
        .is_err());
    }
}
