use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use protocol::{clamp_thinking_level, ConversationItem, RouteItem, ThinkingLevel};
use sampler::{derive_provider_scope, EndpointUpdate, SamplerConfig, SamplerHandle};

use super::{RouteSnapshot, TurnCtx};

/// Memory route after a resume or rewind bind. The sampler is already on this
/// endpoint when `sampling_blocked` is false.
#[derive(Clone)]
pub(crate) struct RouteMemoryState {
    pub route_name: String,
    pub provider_scope: protocol::ProviderScope,
    pub accepts_images: bool,
    pub reasoning: bool,
    pub thinking: Option<ThinkingLevel>,
    pub thinking_map: BTreeMap<ThinkingLevel, String>,
}

#[derive(Clone)]
pub(crate) struct RouteBind {
    pub state: RouteMemoryState,
    pub sampling_blocked: bool,
    pub notices: Vec<String>,
}

pub fn route_snapshot_from_sampler(config: &SamplerConfig) -> RouteSnapshot {
    RouteSnapshot {
        route_name: String::new(),
        model_id: config.model.clone(),
        endpoint: endpoint_from_sampler(config),
        parallel_tool_calls: config.parallel_tool_calls,
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

pub fn sampler_config_from_route(
    snapshot: &RouteSnapshot,
    auto_compact_threshold_percent: u8,
) -> Result<SamplerConfig, String> {
    let endpoint = &snapshot.endpoint;
    let provider_scope = derive_provider_scope(
        endpoint.api_backend,
        None,
        endpoint.model.clone(),
        &endpoint.base_url,
    )
    .map_err(|err| err.to_string())?;
    Ok(SamplerConfig {
        base_url: endpoint.base_url.clone(),
        api_key: endpoint.api_key.clone(),
        model: endpoint.model.clone(),
        api_backend: endpoint.api_backend,
        auth_scheme: endpoint.auth_scheme,
        headers: endpoint.headers.clone(),
        header_values: endpoint.header_values,
        command_cwd: endpoint.command_cwd.clone(),
        query_params: endpoint.query_params.clone(),
        context_window: endpoint.context_window,
        context_window_overridden: endpoint.context_window_overridden,
        max_completion_tokens: endpoint.max_completion_tokens,
        max_completion_tokens_overridden: endpoint.max_completion_tokens_overridden,
        parallel_tool_calls: snapshot
            .parallel_tool_calls
            .or(endpoint.parallel_tool_calls),
        parallel_tool_calls_overridden: snapshot.parallel_tool_calls.is_some()
            || endpoint.parallel_tool_calls_overridden,
        auto_compact_threshold_percent,
        model_discovery: endpoint.model_discovery,
        models_url: endpoint.models_url.clone(),
        models_inherit_request_config: endpoint.models_inherit_request_config,
        prompt_cache: endpoint.prompt_cache.clone(),
        prompt_cache_overrides: endpoint.prompt_cache_overrides.clone(),
        include_stream_options: endpoint.include_stream_options,
        accepts_images: endpoint.accepts_images,
        generation: 0,
        provider_scope,
    })
}

pub(crate) fn endpoint_from_sampler(config: &SamplerConfig) -> EndpointUpdate {
    EndpointUpdate {
        base_url: config.base_url.clone(),
        api_key: config.api_key.clone(),
        api_backend: config.api_backend,
        auth_scheme: config.auth_scheme,
        headers: config.headers.clone(),
        header_values: config.header_values,
        command_cwd: config.command_cwd.clone(),
        query_params: config.query_params.clone(),
        model: config.model.clone(),
        context_window: config.context_window,
        max_completion_tokens: config.max_completion_tokens,
        context_window_overridden: config.context_window_overridden,
        max_completion_tokens_overridden: config.max_completion_tokens_overridden,
        parallel_tool_calls: config.parallel_tool_calls,
        parallel_tool_calls_overridden: config.parallel_tool_calls_overridden,
        model_discovery: config.model_discovery,
        models_url: config.models_url.clone(),
        models_inherit_request_config: config.models_inherit_request_config,
        prompt_cache: config.prompt_cache.clone(),
        prompt_cache_overrides: config.prompt_cache_overrides.clone(),
        include_stream_options: config.include_stream_options,
        accepts_images: config.accepts_images,
    }
}

pub fn clamp_retained_thinking(
    reasoning: bool,
    map: &BTreeMap<ThinkingLevel, String>,
    current: Option<ThinkingLevel>,
) -> Option<ThinkingLevel> {
    if !reasoning {
        return None;
    }
    let current = current?;
    let available: Vec<ThinkingLevel> = map.keys().copied().collect();
    clamp_thinking_level(current, &available)
}

pub(crate) fn thinking_for_snapshot(
    snapshot: &RouteSnapshot,
    default_level: ThinkingLevel,
) -> Option<ThinkingLevel> {
    clamped_thinking(snapshot, snapshot.startup_thinking, default_level)
}

pub(crate) fn last_route(items: &[ConversationItem]) -> Option<RouteItem> {
    items.iter().rev().find_map(|item| match item {
        ConversationItem::Route(route) => Some(route.clone()),
        _ => None,
    })
}

pub(crate) fn memory_from_parts(
    route_name: String,
    provider_scope: protocol::ProviderScope,
    accepts_images: bool,
    reasoning: bool,
    thinking: Option<ThinkingLevel>,
    thinking_map: BTreeMap<ThinkingLevel, String>,
) -> RouteMemoryState {
    RouteMemoryState {
        route_name,
        provider_scope,
        accepts_images,
        reasoning,
        thinking,
        thinking_map,
    }
}

/// Bind the sampler to the last stored route, or to `startup` when that pair is
/// missing. Does not append a route. A failed ack leaves `current` in place and
/// blocks sampling.
pub(crate) fn bind_recorded_route(
    sampler: &SamplerHandle,
    routes: &[RouteSnapshot],
    startup: Option<&RouteSnapshot>,
    recorded: Option<&RouteItem>,
    default_thinking: ThinkingLevel,
    current: RouteMemoryState,
) -> RouteBind {
    let Some(recorded) = recorded else {
        return bind_startup(sampler, startup, default_thinking, current, Vec::new());
    };
    if let Some(snapshot) = routes
        .iter()
        .find(|route| route.route_name == recorded.provider && route.model_id == recorded.model)
    {
        let thinking = clamped_thinking(snapshot, recorded.thinking, default_thinking);
        return ack_snapshot(sampler, snapshot, thinking, current, Vec::new());
    }
    let notices = vec![format!(
        "route not in config: {}/{}",
        recorded.provider, recorded.model
    )];
    bind_startup(sampler, startup, default_thinking, current, notices)
}

pub(crate) fn publish_live(
    slot: &Option<Arc<Mutex<RouteSnapshot>>>,
    snapshot: &RouteSnapshot,
    thinking: Option<ThinkingLevel>,
) {
    let Some(slot) = slot else {
        return;
    };
    let mut live = snapshot.clone();
    live.startup_thinking = thinking;
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = live;
}

/// Write the route just bound onto the process live slot. A failed ack must not call this.
pub(crate) fn publish_in_effect(
    slot: &Option<Arc<Mutex<RouteSnapshot>>>,
    routes: &[RouteSnapshot],
    startup: Option<&RouteSnapshot>,
    state: &RouteMemoryState,
    mut endpoint: EndpointUpdate,
) {
    let Some(slot) = slot else {
        return;
    };
    let model = state.provider_scope.model.clone();
    endpoint.accepts_images = state.accepts_images;
    let mut live = routes
        .iter()
        .find(|route| route.route_name == state.route_name && route.model_id == model)
        .cloned()
        .or_else(|| {
            startup
                .filter(|route| route.route_name == state.route_name && route.model_id == model)
                .cloned()
        })
        .unwrap_or_else(|| RouteSnapshot {
            route_name: state.route_name.clone(),
            model_id: model.clone(),
            endpoint: endpoint.clone(),
            parallel_tool_calls: endpoint.parallel_tool_calls,
            reasoning: state.reasoning,
            startup_thinking: state.thinking,
            thinking_map: state.thinking_map.clone(),
        });
    live.route_name = state.route_name.clone();
    live.model_id = model;
    live.endpoint = endpoint;
    live.reasoning = state.reasoning;
    live.startup_thinking = state.thinking;
    live.thinking_map = state.thinking_map.clone();
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = live;
}

/// `/effort` keeps the slot's endpoint when the sampler was never moved onto it.
pub(crate) fn publish_effort_level(
    slot: &Option<Arc<Mutex<RouteSnapshot>>>,
    routes: &[RouteSnapshot],
    startup: Option<&RouteSnapshot>,
    state: &RouteMemoryState,
    endpoint: EndpointUpdate,
    sampler_model: &str,
) {
    let Some(live) = slot else {
        return;
    };
    let model = state.provider_scope.model.clone();
    let aligned = {
        let mut guard = live.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.route_name == state.route_name && guard.model_id == model {
            guard.startup_thinking = state.thinking;
            guard.reasoning = state.reasoning;
            guard.thinking_map = state.thinking_map.clone();
            guard.endpoint.accepts_images = state.accepts_images;
            if sampler_model == model {
                guard.endpoint.context_window = endpoint.context_window;
                guard.endpoint.max_completion_tokens = endpoint.max_completion_tokens;
                guard.endpoint.accepts_images = endpoint.accepts_images;
            }
            true
        } else {
            false
        }
    };
    if !aligned {
        publish_in_effect(slot, routes, startup, state, endpoint);
    }
}

pub(crate) fn in_effect_endpoint(sampler: &SamplerHandle, accepts_images: bool) -> EndpointUpdate {
    let mut endpoint = sampler.current_endpoint();
    let windows = sampler.active_windows();
    endpoint.context_window = windows.context_window;
    endpoint.max_completion_tokens = windows.max_completion_tokens;
    endpoint.accepts_images = accepts_images;
    endpoint
}

pub(crate) fn current_route_snapshot(ctx: &TurnCtx) -> RouteSnapshot {
    let endpoint = in_effect_endpoint(&ctx.sampler, ctx.accepts_images);
    let startup_thinking = *ctx.thinking_level.lock().unwrap_or_else(|p| p.into_inner());
    RouteSnapshot {
        route_name: ctx.route_name.clone(),
        model_id: endpoint.model.clone(),
        parallel_tool_calls: endpoint.parallel_tool_calls,
        endpoint,
        reasoning: ctx.reasoning,
        startup_thinking,
        thinking_map: ctx.thinking_map.clone(),
    }
}

fn bind_startup(
    sampler: &SamplerHandle,
    startup: Option<&RouteSnapshot>,
    default_thinking: ThinkingLevel,
    current: RouteMemoryState,
    notices: Vec<String>,
) -> RouteBind {
    let Some(startup) = startup else {
        return RouteBind {
            state: current,
            sampling_blocked: false,
            notices,
        };
    };
    let thinking = thinking_for_snapshot(startup, default_thinking);
    ack_snapshot(sampler, startup, thinking, current, notices)
}

fn ack_snapshot(
    sampler: &SamplerHandle,
    snapshot: &RouteSnapshot,
    thinking: Option<ThinkingLevel>,
    current: RouteMemoryState,
    mut notices: Vec<String>,
) -> RouteBind {
    let endpoint = snapshot
        .endpoint
        .clone()
        .with_parallel_tool_calls(snapshot.parallel_tool_calls);
    let scope = match derive_provider_scope(
        endpoint.api_backend,
        None,
        snapshot.model_id.clone(),
        &endpoint.base_url,
    ) {
        Ok(scope) => scope,
        Err(_) => {
            notices.push("model switch failed".to_string());
            return RouteBind {
                state: current,
                sampling_blocked: true,
                notices,
            };
        }
    };
    if (sampler.current_endpoint() != endpoint || current.route_name != snapshot.route_name)
        && sampler
            .update_endpoint_for_route(endpoint, &snapshot.route_name)
            .is_err()
    {
        notices.push("model switch failed".to_string());
        return RouteBind {
            state: current,
            sampling_blocked: true,
            notices,
        };
    }
    RouteBind {
        state: memory_from_parts(
            snapshot.route_name.clone(),
            scope,
            snapshot.endpoint.accepts_images,
            snapshot.reasoning,
            thinking,
            snapshot.thinking_map.clone(),
        ),
        sampling_blocked: false,
        notices,
    }
}

fn clamped_thinking(
    snapshot: &RouteSnapshot,
    recorded: Option<ThinkingLevel>,
    default_level: ThinkingLevel,
) -> Option<ThinkingLevel> {
    if !snapshot.reasoning {
        return None;
    }
    let requested = match recorded {
        Some(level) => level,
        None => match snapshot.startup_thinking {
            Some(level) => level,
            None => default_level,
        },
    };
    let available: Vec<ThinkingLevel> = snapshot.thinking_map.keys().copied().collect();
    protocol::clamp_thinking_level(requested, &available)
}
