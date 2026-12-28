use chat::{ChatError, ChatResult};
use protocol::{
    normalize_prompt_cache_key, ApiBackend, PromptCachePolicy, PromptCacheWireOptions,
    ProviderScope, RequestBuilder, RequestPayload,
};
use sampler::{
    NativeTurnBinding, RequestTokenEstimate, SamplerHandle, SamplingAccessError, SamplingPermit,
};

use super::TurnCtx;

pub(super) enum SampleBinding<'a> {
    Native(NativeTurnBinding),
    Guarded(&'a SamplingPermit, sampler::AttemptWindow),
}

impl<'a> SampleBinding<'a> {
    pub(super) async fn select(
        ctx: &TurnCtx,
        permit: Option<&'a SamplingPermit>,
    ) -> Result<Self, SamplingAccessError> {
        match permit {
            Some(permit) => {
                let attempt = ctx.sampler.bind_guarded_attempt(permit).await?;
                Ok(Self::Guarded(permit, attempt))
            }
            None => {
                let mut binding = ctx
                    .sampler
                    .bind_native_turn()
                    .await?
                    .for_context(&ctx.provider_scope)?;
                if let Some(global) = ctx.aux_model.root_cache_switch.current() {
                    binding = binding.with_prompt_cache_switch(global);
                }
                Ok(Self::Native(binding))
            }
        }
    }

    pub(super) fn attempt(&self) -> &sampler::AttemptWindow {
        match self {
            Self::Native(b) => b.attempt(),
            Self::Guarded(_, a) => a,
        }
    }

    pub(super) fn window(&self) -> Option<u64> {
        self.attempt().known()
    }

    pub(super) fn scope(&self) -> &ProviderScope {
        match self {
            Self::Native(b) => b.replay_scope(),
            Self::Guarded(p, _) => p.replay_scope(),
        }
    }

    pub(super) fn diagnostic_provider<'b>(&self, route: &'b str) -> &'b str {
        // The implicit route is a reserved label, independent of any user
        // identifier. Dynamic headers must not change its credential hints.
        if route.is_empty() || route == "default" {
            return "default";
        }
        match self {
            Self::Native(binding) => binding.diagnostic_provider(route),
            Self::Guarded(permit, _) => permit.diagnostic_provider(route),
        }
    }

    pub(super) fn policy(&self) -> &PromptCachePolicy {
        match self {
            Self::Native(b) => b.prompt_cache_policy(),
            Self::Guarded(p, _) => p.prompt_cache_policy(),
        }
    }
    pub(super) fn can_persist_cache_overrides(
        &self,
        local: &protocol::PromptCacheOverrides,
    ) -> bool {
        match self {
            Self::Native(b) => b.can_persist_cache_overrides(local),
            Self::Guarded(p, _) => p.can_persist_cache_overrides(local),
        }
    }
    pub(super) fn fork_policy(&self) -> ForkCachePolicy {
        let pinned = match self {
            Self::Native(b) => b.child_cache_pinned_seed(),
            Self::Guarded(p, _) => p.child_cache_pinned_seed(),
        };
        ForkCachePolicy {
            pinned,
            shared: self.policy().shared_prompt_cache,
        }
    }

    pub(super) fn submit(
        &self,
        sampler: &SamplerHandle,
        id: String,
        request: RequestPayload,
        estimate: Option<RequestTokenEstimate>,
    ) -> Result<(), SamplingAccessError> {
        let trace = request.trace_context().cloned();
        let result = match self {
            Self::Native(binding) => {
                sampler.submit_bound_turn(binding.clone(), id.clone(), request, estimate)
            }
            Self::Guarded(permit, attempt) => {
                sampler.submit_guarded_attempt(permit, attempt, id.clone(), request, estimate)
            }
        };
        if let (Err(error), Some(trace)) = (&result, trace) {
            tracing::warn!(target: "sampler::request", kind = "request_failed",
                request_id = id.as_str(), session_id = trace.session_id.as_str(),
                request_kind = trace.request_kind, turn_id = trace.turn_id.as_deref(),
                epoch = trace.history_epoch, stage = "submit", attempt = 0, error_kind = ?error);
        }
        result
    }
}

/// Only committed parent lineages and a credential-safe pinned seed may reach a child.
#[derive(Clone, Default)]
pub(crate) struct ForkCachePolicy {
    pinned: Option<String>,
    shared: bool,
}

impl std::fmt::Debug for ForkCachePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ForkCachePolicy(<redacted>)")
    }
}

impl ForkCachePolicy {
    pub(crate) fn from_native_endpoint(endpoint: &sampler::EndpointUpdate) -> Self {
        Self {
            pinned: endpoint.child_cache_pinned_seed(),
            shared: endpoint.prompt_cache.shared_prompt_cache,
        }
    }

    pub(crate) fn seed(&self, lineage: &chat::CacheLineage, parent_id: &str) -> Option<String> {
        self.pinned
            .as_ref()
            .or(lineage
                .task_prompt_cache_key
                .as_ref()
                .filter(|_| self.shared))
            .or(lineage.inherited_prompt_cache_key.as_ref())
            .map(String::as_str)
            .or(Some(parent_id))
            .filter(|raw| !raw.trim().is_empty())
            .map(str::to_owned)
    }
}

#[derive(Clone, Copy)]
pub(super) enum CacheRequestKind {
    Main,
    Compaction,
}

pub(super) async fn stamp_prompt_cache(
    ctx: &TurnCtx,
    req: &mut RequestBuilder,
    binding: &SampleBinding<'_>,
    kind: CacheRequestKind,
) -> ChatResult<sampler::CacheTraceFields> {
    use std::borrow::Cow;
    let policy = binding.policy();
    let send_key = policy.enabled
        && policy.supports_prompt_cache_key
        && req.provider_scope.backend != ApiBackend::Messages;
    let raw = if !send_key {
        None
    } else if let Some(pinned) = policy
        .pinned_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        Some(Cow::Borrowed(pinned))
    } else {
        ctx.chat
            .resolve_cache_lineage(
                policy.shared_prompt_cache,
                matches!(kind, CacheRequestKind::Main),
            )
            .await?
            .or_else(|| {
                (!ctx.executor_session_id.is_empty()).then(|| ctx.executor_session_id.clone())
            })
            .filter(|seed| !seed.trim().is_empty())
            .map(|seed| Cow::Owned(format!("{seed}:m:{}", req.model)))
    };
    let key = raw.as_deref().and_then(normalize_prompt_cache_key);
    let session_id = (policy.enabled && policy.session_header.is_some())
        .then(|| normalize_prompt_cache_key(&ctx.executor_session_id))
        .flatten();
    let options = PromptCacheWireOptions {
        enabled: policy.enabled,
        send_prompt_cache_key: send_key,
        apply_messages_cache_control: policy.enabled
            && req.provider_scope.backend == ApiBackend::Messages,
        openai_breakpoints: policy.openai_breakpoints.filter(|_| policy.enabled),
    };
    req.set_prompt_cache(key.as_deref(), session_id.as_deref(), options)
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    let wire = req.prompt_cache_key.as_deref();
    Ok(match binding {
        SampleBinding::Native(b) => {
            b.cache_trace_fields(&ctx.executor_session_id, raw.as_deref(), wire)
        }
        SampleBinding::Guarded(p, _) => {
            p.cache_trace_fields(&ctx.executor_session_id, raw.as_deref(), wire)
        }
    })
}

pub(super) fn trace_context(
    ctx: &TurnCtx,
    cache: &sampler::CacheTraceFields,
    request_kind: &'static str,
) -> protocol::RequestTraceContext {
    let correlation = ctx.event_correlation.as_ref();
    protocol::RequestTraceContext {
        session_id: cache.session_id.clone(),
        turn_id: ctx.trace_turn_id(),
        parent_session_id: correlation.and_then(|c| c.parent_session_id.clone()),
        tool_call_id: correlation.and_then(|c| c.tool_call_id.clone()),
        history_epoch: Some(ctx.events.history_epoch()),
        successful_attempt: Some(cache.successful_attempt.clone()),
        summary_history: None,
        request_kind,
    }
}

fn cache_metrics(input: Option<u64>, cached: Option<u64>) -> (Option<u64>, Option<f64>) {
    let Some((n, c)) = input.zip(cached).filter(|(n, c)| c <= n) else {
        return (None, None);
    };
    (Some(n - c), (n > 0).then(|| c as f64 * 100.0 / n as f64))
}

/// Record this response's own usage, including a completion with no readings.
pub(super) fn record_completion(
    context: &sampler::CacheTraceFields,
    request_id: &str,
    kind: CacheRequestKind,
    usage: Option<&protocol::TokenUsage>,
) {
    let input = usage.and_then(protocol::TokenUsage::measured_input);
    let cached = usage.and_then(|u| u.cached_input_tokens);
    let (uncached_input_tokens, percent) = cache_metrics(input, cached);
    let kind = match kind {
        CacheRequestKind::Main => "main",
        CacheRequestKind::Compaction => "compaction",
    };
    let attempt = context
        .successful_attempt
        .load(std::sync::atomic::Ordering::Acquire);
    tracing::info!(target: "tandrio::prompt_cache", kind, request_id, attempt = (attempt != 0).then_some(attempt),
        session_id = context.session_id.as_str(), model = context.model.as_str(), backend = context.backend.as_str(),
        prompt_cache_key = context.prompt_cache_key.as_deref(), input_tokens = input, cached_input_tokens = cached,
        uncached_input_tokens, cache_hit_percent = percent, cache_creation_input_tokens = usage.and_then(|u| u.cache_creation_input_tokens));
}

#[test]
fn cache_metrics_distinguish_partial_input_from_missing_output() {
    let mut usage = protocol::TokenUsage {
        input_tokens: Some(8),
        input_tokens_synthesized: true,
        cached_input_tokens: Some(5),
        cache_creation_input_tokens: Some(3),
        completeness: protocol::UsageCompleteness::Partial,
        ..Default::default()
    };
    let metrics =
        |u: &protocol::TokenUsage| cache_metrics(u.measured_input(), u.cached_input_tokens);
    assert_eq!(metrics(&usage), (None, None));
    usage.input_tokens_synthesized = false;
    assert_eq!(metrics(&usage), (Some(3), Some(62.5)));
    usage.completeness = protocol::UsageCompleteness::Missing;
    assert_eq!(metrics(&usage), (None, None));
}

#[test]
fn cache_metrics_require_valid_provider_readings() {
    assert_eq!(cache_metrics(Some(200), Some(50)), (Some(150), Some(25.0)));
    assert_eq!(cache_metrics(Some(0), Some(0)), (Some(0), None));
    assert_eq!(cache_metrics(None, Some(0)), (None, None));
    assert_eq!(cache_metrics(Some(200), None), (None, None));
    assert_eq!(cache_metrics(Some(200), Some(201)), (None, None));
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_observe_trace_bound_credentials() {
    let (sampler, _) = sampler::scripted_handle(vec![]);
    let seed = "ordinary seed with spaces";
    let wire_key = normalize_prompt_cache_key(seed).unwrap();
    let mut endpoint = sampler.current_endpoint();
    endpoint.headers = vec![("x-private".into(), format!(" {wire_key}\t"))];
    endpoint.model = "old-bound-model".into();
    sampler.update_endpoint(endpoint.clone()).unwrap();
    let old = sampler.bind_native_turn().await.unwrap();
    endpoint.headers.clear();
    endpoint.model = "new-bound-model".into();
    sampler.update_endpoint(endpoint).unwrap();
    let current = sampler.bind_native_turn().await.unwrap();
    let trace = old.cache_trace_fields("session", Some(seed), Some(&wire_key));
    assert_eq!(trace.model, "old-bound-model");
    assert_eq!(trace.prompt_cache_key.as_deref(), Some("<redacted>"));
    let trace = current.cache_trace_fields("session", Some(seed), Some(&wire_key));
    assert_eq!(trace.model, "new-bound-model");
    assert_eq!(trace.prompt_cache_key.as_deref(), Some(wire_key.as_str()));
}
