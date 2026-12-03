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
    Guarded(&'a SamplingPermit),
}

impl<'a> SampleBinding<'a> {
    pub(super) async fn select(
        ctx: &TurnCtx,
        permit: Option<&'a SamplingPermit>,
    ) -> Result<Self, SamplingAccessError> {
        match permit {
            Some(permit) => Ok(Self::Guarded(permit)),
            None => Ok(Self::Native(
                ctx.sampler
                    .bind_native_turn()
                    .await?
                    .for_context(&ctx.provider_scope)?,
            )),
        }
    }

    pub(super) fn scope(&self) -> &ProviderScope {
        match self {
            Self::Native(b) => b.replay_scope(),
            Self::Guarded(p) => p.replay_scope(),
        }
    }
    pub(super) fn policy(&self) -> &PromptCachePolicy {
        match self {
            Self::Native(b) => b.prompt_cache_policy(),
            Self::Guarded(p) => p.prompt_cache_policy(),
        }
    }
    pub(super) fn can_persist_cache_overrides(
        &self,
        local: &protocol::PromptCacheOverrides,
    ) -> bool {
        match self {
            Self::Native(b) => b.can_persist_cache_overrides(local),
            Self::Guarded(p) => p.can_persist_cache_overrides(local),
        }
    }
    pub(super) fn fork_policy(&self) -> ForkCachePolicy {
        let pinned = match self {
            Self::Native(b) => b.child_cache_pinned_seed(),
            Self::Guarded(p) => p.child_cache_pinned_seed(),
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
        match self {
            Self::Native(binding) => {
                sampler.submit_bound_turn(binding.clone(), id, request, estimate)
            }
            Self::Guarded(permit) => sampler.submit_for_turn(id, request, estimate, Some(permit)),
        }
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

pub(super) enum CacheRequestKind {
    Main,
    Compaction,
}

pub(super) async fn stamp_prompt_cache(
    ctx: &TurnCtx,
    req: &mut RequestBuilder,
    policy: &PromptCachePolicy,
    kind: CacheRequestKind,
) -> ChatResult<()> {
    let send_key = policy.enabled
        && policy.supports_prompt_cache_key
        && req.provider_scope.backend != ApiBackend::Messages;
    let key = if send_key {
        if let Some(pinned) = policy
            .pinned_key
            .as_deref()
            .and_then(normalize_prompt_cache_key)
        {
            Some(pinned)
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
                .filter(|raw| !raw.trim().is_empty())
                .and_then(|raw| normalize_prompt_cache_key(&format!("{raw}:m:{}", req.model)))
        }
    } else {
        None
    };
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
        .map_err(|_| ChatError::ContentBudgetExceeded)
}
