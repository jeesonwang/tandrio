use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::messages_cache::{next_cache_format, CacheLimit, MessagesCacheFormat};
use crate::request_trace::{request_event, RequestTrace};
use futures::StreamExt;
use protocol::conversation::chat_completions::encode_chat_completions_with_options;
use protocol::conversation::messages::encode_messages_with_cache_control;
use protocol::conversation::responses::encode_responses_with_options;
use protocol::{
    ApiBackend, ContentReservation, ConversationRequest, ConversationResponse, ProviderScope,
    RequestPayload, StopReason,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::access::{GuardedAccess, PermitSnapshot};
use crate::budget::{bound_output, minimum_output_tokens, RequestTokenEstimate};
use crate::client::{
    apply_auth, apply_headers, blocked_redirect_error, endpoint_url, execute_tracked,
    untracked_redirect_client_message, RedirectOutcome, RedirectScope, SamplingHttpClient,
};
use crate::config::{derive_provider_scope, SamplerConfig};
use crate::events::{is_context_overflow_hint, SamplingError, SamplingEvent};
use crate::handle::{
    build_model_update, lock_endpoint, lock_runtime, publish_model_windows, spawn_model_discovery,
    spawn_model_recheck, AttemptWindow, EndpointUpdate, PendingDiscovery, ProbeKey, RegularQueue,
    SamplerCommand, SamplerRuntimeConfig,
};
use crate::headers::ResolvedRequestHeaders;
use crate::provider_error::{normalize_provider_error, truncate_provider_error_body};
use crate::redact::ErrorRedactor;
use crate::retry::{
    backoff_ms, classify_http_retry_reason, classify_stream_payload, classify_stream_retry_reason,
    classify_with_retry_hint, to_error, RetryClass, RetryReasonKind, MAX_RETRIES,
};
use crate::stream::chat_completions::{push_sse_line, ChatCompletionsAccumulator};
use crate::stream::messages::MessagesAccumulator;
use crate::stream::responses::ResponsesAccumulator;
use crate::stream::{Delta, ParsedSseEvent, SseParseError, SseParser, StreamFault, StreamKind};
use crate::windows::{source_fingerprint, AuthOrigin, SourceId, SourceKeyInput};
use crate::{ModelWindows, WindowKind, WindowValue};

const MAX_PENDING_CANCELS: usize = 4096;
const STREAM_ERROR_BODY_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

struct PendingCancels {
    map: HashMap<String, u64>,
    order: VecDeque<(String, u64)>,
    next_seq: u64,
    max: usize,
}

impl PendingCancels {
    fn new(max: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            next_seq: 0,
            max,
        }
    }

    fn insert(&mut self, id: String) {
        if self.max == 0 || self.map.contains_key(&id) {
            return;
        }
        while self.map.len() >= self.max {
            let Some((oldest, seq)) = self.order.pop_front() else {
                break;
            };
            if self.map.get(&oldest) == Some(&seq) {
                self.map.remove(&oldest);
                break;
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.order.push_back((id.clone(), seq));
        self.map.insert(id, seq);
        if self.order.len() > self.max.saturating_mul(2) {
            self.order.retain(|(item, s)| self.map.get(item) == Some(s));
        }
    }

    fn remove(&mut self, id: &str) -> bool {
        self.map.remove(id).is_some()
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    mut cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    event_tx: crate::delivery::SamplingSink,
    runtime: Arc<Mutex<SamplerRuntimeConfig>>,
    windows_tx: tokio::sync::watch::Sender<ModelWindows>,
    client: SamplingHttpClient,
    initial: SamplerConfig,
    initial_route: Option<String>,
    access: Option<Arc<GuardedAccess>>,
) {
    let mut config = initial;
    let mut current_route = initial_route.filter(|route| !route.is_empty());
    let mut current_auth: Option<u64> = lock_runtime(&runtime).active_auth_gen;
    let initial_auth = match access.as_ref() {
        Some(access) => AuthOrigin::Guarded {
            owner_id: access.owner_id(),
            generation: current_auth.unwrap_or(0),
            api_key: config.api_key.as_deref(),
        },
        None => AuthOrigin::Native {
            api_key: config.api_key.as_deref(),
        },
    };
    let initial_route_label = current_route.as_deref().unwrap_or("");
    let mut current_fingerprint = source_fingerprint(&SourceKeyInput::from_config(
        initial_route_label,
        &config,
        initial_auth,
    ));
    let (mut current_source, first, first_deadline) = {
        let now = tokio::time::Instant::now();
        let mut rt = lock_runtime(&runtime);
        let Some(source) = rt
            .active_source
            .or_else(|| rt.sources.intern(initial_route_label, current_fingerprint))
        else {
            return;
        };
        let explicit = config
            .context_window_overridden
            .then_some(config.context_window);
        let selected = rt.book.get(source, &config.model, explicit, now);
        let first = ModelWindows::new(selected, config.max_completion_tokens);
        config.context_window = first.context_window;
        let (cat_exp, run_exp) = rt.book.expiry_times(source, &config.model);
        sync_runtime_fields(&mut rt, &config);
        rt.active_window = selected;
        rt.active_source = Some(source);
        rt.active_generation = config.generation;
        rt.active_model = config.model.clone();
        rt.active_catalog_expires_at = cat_exp;
        rt.active_runtime_expires_at = run_exp;
        (
            source,
            first,
            next_ttl_deadline(selected, cat_exp, run_exp, now),
        )
    };
    publish_model_windows(&windows_tx, first);

    let mut cache_limit = CacheLimit::default();
    let mut tokens: HashMap<String, CancellationToken> = HashMap::new();
    let mut pending_cancels = PendingCancels::new(MAX_PENDING_CANCELS);
    let mut queues: HashMap<SourceId, RegularQueue> = HashMap::new();
    let mut ttl_task: Option<tokio::task::AbortHandle> = None;
    let mut ttl_deadline: Option<tokio::time::Instant> = None;
    let mut expired_refresh_pending = false;
    let mut primary_recheck_enabled = false;
    let mut pending_recheck: Option<(ProbeKey, Option<u64>)> = None;
    let stop = CancellationToken::new();
    let mut recheck_tasks: Vec<(ProbeKey, tokio::task::AbortHandle)> = Vec::new();

    reschedule_ttl(
        &mut ttl_task,
        &mut ttl_deadline,
        first_deadline,
        current_source,
        config.generation,
        &config.model,
        &cmd_tx,
    );
    maybe_enqueue_rediscovery(
        &mut queues,
        current_source,
        &config,
        current_auth,
        &client,
        &cmd_tx,
        access.clone(),
        None,
    );

    while let Some(cmd) = cmd_rx.recv().await {
        let (cmd, keep_current_route, prepared_preview) = match cmd {
            SamplerCommand::UpdateModel {
                model,
                context_window,
                max_completion_tokens,
                endpoint,
                ack,
            } => {
                let update =
                    build_model_update(&endpoint, model, context_window, max_completion_tokens);
                (
                    SamplerCommand::UpdateEndpoint {
                        update,
                        scope: None,
                        route_name: None,
                        endpoint,
                        ack,
                    },
                    true,
                    None,
                )
            }
            SamplerCommand::UpdatePreparedEndpoint {
                update,
                scope,
                route_name,
                endpoint,
                preview,
                ack,
            } => (
                SamplerCommand::UpdateEndpoint {
                    update,
                    scope,
                    route_name,
                    endpoint,
                    ack,
                },
                false,
                Some(preview),
            ),
            other => (other, false, None),
        };
        match cmd {
            SamplerCommand::UpdateModel { .. } => {
                unreachable!("model update is resolved before dispatch")
            }
            SamplerCommand::UpdatePreparedEndpoint { .. } => {
                unreachable!("prepared endpoint is normalized before dispatch")
            }
            SamplerCommand::PromptCacheSwitch {
                global,
                endpoint,
                ack,
            } => {
                let mut update = lock_endpoint(&endpoint).as_ref().clone();
                if update.apply_prompt_cache_switch(global) {
                    let Some(generation) = config.generation.checked_add(1) else {
                        let _ = ack.send(Err("sampler endpoint generation exhausted".into()));
                        continue;
                    };
                    config.generation = generation;
                    cache_limit = CacheLimit::default();
                    config.prompt_cache.enabled = update.prompt_cache.enabled;
                    let next_deadline = {
                        let mut rt = lock_runtime(&runtime);
                        rt.active_generation = generation;
                        next_ttl_deadline(
                            rt.active_window,
                            rt.active_catalog_expires_at,
                            rt.active_runtime_expires_at,
                            tokio::time::Instant::now(),
                        )
                    };
                    reschedule_ttl(
                        &mut ttl_task,
                        &mut ttl_deadline,
                        next_deadline,
                        current_source,
                        config.generation,
                        &config.model,
                        &cmd_tx,
                    );
                    *lock_endpoint(&endpoint) = Arc::new(update);
                    if let Some(access) = &access {
                        access.reset_resolution();
                    }
                    maybe_enqueue_rediscovery(
                        &mut queues,
                        current_source,
                        &config,
                        current_auth,
                        &client,
                        &cmd_tx,
                        access.clone(),
                        None,
                    );
                }
                let _ = ack.send(Ok(()));
            }
            SamplerCommand::BindNative(reply) => {
                if access.is_none() {
                    let now = tokio::time::Instant::now();
                    let (next_deadline, just_expired, selected) = refresh_runtime_window(
                        &runtime,
                        &windows_tx,
                        current_source,
                        &mut config,
                        now,
                    );
                    if just_expired {
                        reschedule_ttl(
                            &mut ttl_task,
                            &mut ttl_deadline,
                            next_deadline,
                            current_source,
                            config.generation,
                            &config.model,
                            &cmd_tx,
                        );
                    }
                    if just_expired || expired_refresh_pending {
                        expired_refresh_pending = false;
                        maybe_enqueue_rediscovery(
                            &mut queues,
                            current_source,
                            &config,
                            current_auth,
                            &client,
                            &cmd_tx,
                            None,
                            None,
                        );
                    }
                    let attempt = AttemptWindow {
                        generation: config.generation,
                        scope: config.provider_scope.clone(),
                        value: selected,
                        max_output: config.max_completion_tokens,
                        auth: current_auth,
                        source: current_source,
                    };
                    reply.send(&config, cache_limit.clone(), attempt, false);
                }
            }
            SamplerCommand::BindGuarded { permit, reply } => {
                if let Some(access) = &access {
                    let attempt = compute_guarded_attempt(
                        access,
                        &permit,
                        &runtime,
                        &windows_tx,
                        &mut config,
                        &mut current_source,
                        current_route.as_deref(),
                        &mut current_auth,
                        &mut current_fingerprint,
                        &mut pending_recheck,
                        &mut queues,
                        &mut ttl_task,
                        &mut ttl_deadline,
                        &mut expired_refresh_pending,
                        &client,
                        &cmd_tx,
                    );
                    let _ = reply.send(attempt);
                }
            }
            SamplerCommand::SubmitBound {
                cache_limit,
                attempt,
                config,
                request_id,
                request,
                token_estimate,
            } => {
                spawn_request(
                    &config,
                    &attempt,
                    cache_limit.clone(),
                    &client,
                    request_id,
                    request,
                    token_estimate,
                    &mut tokens,
                    &mut pending_cancels,
                    &cmd_tx,
                    &event_tx,
                );
            }
            SamplerCommand::Submit {
                request_id,
                request,
                token_estimate,
                permit,
                attempt,
            } => {
                if let Some(access) = &access {
                    let Some(permit) = permit else {
                        let error = SamplingError::Config {
                            message: "authentication required".into(),
                        };
                        RequestTrace::streaming(&config, &request, &request_id).fail(&error);
                        let _ = event_tx.send(SamplingEvent::Error { request_id, error });
                        continue;
                    };
                    let bound = match attempt {
                        Some(bound) => bound,
                        None => compute_guarded_attempt(
                            access,
                            &permit,
                            &runtime,
                            &windows_tx,
                            &mut config,
                            &mut current_source,
                            current_route.as_deref(),
                            &mut current_auth,
                            &mut current_fingerprint,
                            &mut pending_recheck,
                            &mut queues,
                            &mut ttl_task,
                            &mut ttl_deadline,
                            &mut expired_refresh_pending,
                            &client,
                            &cmd_tx,
                        ),
                    };
                    let cache_limit = permit.cache_limit(bound.generation);
                    let mut execution_config = permit.config.clone();
                    execution_config.provider_scope = permit.replay_scope.clone();
                    execution_config.max_completion_tokens = bound.max_output;
                    spawn_request(
                        &execution_config,
                        &bound,
                        cache_limit,
                        &client,
                        request_id,
                        request,
                        token_estimate,
                        &mut tokens,
                        &mut pending_cancels,
                        &cmd_tx,
                        &event_tx,
                    );
                    continue;
                }
                let bound = match attempt {
                    Some(bound) => bound,
                    None => {
                        let now = tokio::time::Instant::now();
                        let (next_deadline, just_expired, selected) = refresh_runtime_window(
                            &runtime,
                            &windows_tx,
                            current_source,
                            &mut config,
                            now,
                        );
                        if just_expired {
                            reschedule_ttl(
                                &mut ttl_task,
                                &mut ttl_deadline,
                                next_deadline,
                                current_source,
                                config.generation,
                                &config.model,
                                &cmd_tx,
                            );
                        }
                        if just_expired || expired_refresh_pending {
                            expired_refresh_pending = false;
                            maybe_enqueue_rediscovery(
                                &mut queues,
                                current_source,
                                &config,
                                current_auth,
                                &client,
                                &cmd_tx,
                                None,
                                None,
                            );
                        }
                        AttemptWindow {
                            generation: config.generation,
                            scope: config.provider_scope.clone(),
                            value: selected,
                            max_output: config.max_completion_tokens,
                            auth: current_auth,
                            source: current_source,
                        }
                    }
                };
                spawn_request(
                    &config,
                    &bound,
                    cache_limit.clone(),
                    &client,
                    request_id,
                    request,
                    token_estimate,
                    &mut tokens,
                    &mut pending_cancels,
                    &cmd_tx,
                    &event_tx,
                );
            }
            SamplerCommand::GuardedReady {
                cache_limit,
                attempt,
                request_id,
                request,
                token_estimate,
                config: resolved,
                batch,
                discovered_windows,
                permit,
                endpoint_generation,
            } => {
                let Some(cancel) = tokens.remove(&request_id) else {
                    continue;
                };
                if cancel.is_cancelled() {
                    RequestTrace::streaming(&resolved, &request, &request_id)
                        .fail(&SamplingError::Cancelled);
                    emit_cancelled(&event_tx, request_id);
                    continue;
                }
                if let Some(access) = &access {
                    if access.current_snapshot(&permit)
                        && config.generation == endpoint_generation
                        && config.provider_scope == resolved.provider_scope
                    {
                        let now = tokio::time::Instant::now();
                        let route = current_route
                            .as_deref()
                            .unwrap_or(&resolved.provider_scope.provider_id);
                        let mut key_input = SourceKeyInput::from_config(
                            route,
                            &resolved,
                            AuthOrigin::Guarded {
                                owner_id: access.owner_id(),
                                generation: permit.auth_generation,
                                api_key: resolved.api_key.as_deref(),
                            },
                        );
                        key_input.endpoint_generation = endpoint_generation;
                        let fp = source_fingerprint(&key_input);
                        let target_source = lock_runtime(&runtime).sources.intern(route, fp);
                        if let Some(target_source) = target_source {
                            let prev_source = current_source;
                            let prev_overridden = config.context_window_overridden;
                            let (active_adopted, active_unloaded) =
                                if let Some((batch, fetched_at)) = batch.as_ref() {
                                    merge_batch(
                                        &runtime,
                                        target_source,
                                        batch,
                                        &config.model,
                                        *fetched_at,
                                        now,
                                    )
                                } else {
                                    (false, false)
                                };
                            install_guarded_windows(&mut config, &resolved);
                            if let Some((batch, fetched_at)) = batch.as_ref() {
                                if now.saturating_duration_since(*fetched_at) < crate::windows::TTL
                                {
                                    crate::models::apply_model_capabilities(
                                        &mut config,
                                        batch.active,
                                    );
                                }
                            }
                            current_source = target_source;
                            current_auth = Some(permit.auth_generation);
                            current_fingerprint = fp;
                            {
                                let mut rt = lock_runtime(&runtime);
                                rt.active_seed_source = None;
                                rt.active_auth_gen = current_auth;
                            }
                            let next_deadline = apply_runtime_after_discovery(
                                &runtime,
                                &windows_tx,
                                target_source,
                                &mut config,
                                discovered_windows,
                                now,
                            );
                            if active_adopted
                                || active_unloaded
                                || target_source != prev_source
                                || config.context_window_overridden != prev_overridden
                            {
                                if active_adopted {
                                    expired_refresh_pending = false;
                                }
                                reschedule_ttl(
                                    &mut ttl_task,
                                    &mut ttl_deadline,
                                    next_deadline,
                                    target_source,
                                    config.generation,
                                    &config.model,
                                    &cmd_tx,
                                );
                            }
                        }
                    }
                    // Authentication keeps the configured provider name, while
                    // streamed opaque state belongs to the endpoint actually used.
                    // The current request keeps its pre-preflight AttemptWindow.
                    let mut execution_config = resolved;
                    execution_config.provider_scope = permit.replay_scope.clone();
                    execution_config.max_completion_tokens = attempt.max_output;
                    spawn_request(
                        &execution_config,
                        &attempt,
                        cache_limit.clone(),
                        &client,
                        request_id,
                        request,
                        token_estimate,
                        &mut tokens,
                        &mut pending_cancels,
                        &cmd_tx,
                        &event_tx,
                    );
                }
            }
            SamplerCommand::Cancel { request_id } => {
                if let Some(token) = tokens.get(&request_id) {
                    token.cancel();
                } else {
                    pending_cancels.insert(request_id);
                }
            }
            SamplerCommand::RequestFinished { request_id } => {
                tokens.remove(&request_id);
                pending_cancels.remove(&request_id);
            }
            SamplerCommand::UpdateEndpoint {
                update,
                scope,
                route_name,
                endpoint,
                ack,
            } => {
                let Some(next_generation) = config.generation.checked_add(1) else {
                    let _ = ack.send(Err("sampler endpoint generation exhausted".to_string()));
                    continue;
                };
                let mut built = match config_from_endpoint_update(
                    &update,
                    config.auto_compact_threshold_percent,
                    next_generation,
                ) {
                    Ok(built) => built,
                    Err(error) => {
                        let _ = ack.send(Err(error));
                        continue;
                    }
                };
                let explicit_scope = scope.is_some();
                if let Some(scope) = scope.clone() {
                    built.provider_scope = scope;
                }
                let target_scope = access.as_ref().map(|access| {
                    let guard_scope = access.scope.lock().unwrap_or_else(|p| p.into_inner());
                    let provider_id = if explicit_scope {
                        built.provider_scope.provider_id.clone()
                    } else {
                        guard_scope.provider_id.clone()
                    };
                    ProviderScope::new(built.api_backend, provider_id, built.model.clone())
                });
                let seed = access
                    .as_ref()
                    .zip(target_scope.as_ref())
                    .and_then(|(access, scope)| access.source.directory_seed(scope));
                let next_auth = seed.as_ref().map(|s| s.auth_generation).or_else(|| {
                    if target_scope.as_ref() == Some(&config.provider_scope)
                        && config.api_key == built.api_key
                    {
                        current_auth
                    } else {
                        None
                    }
                });
                let auth_origin = match access.as_ref() {
                    Some(access) => AuthOrigin::Guarded {
                        owner_id: access.owner_id(),
                        generation: next_auth.unwrap_or(0),
                        api_key: built.api_key.as_deref(),
                    },
                    None => AuthOrigin::Native {
                        api_key: built.api_key.as_deref(),
                    },
                };
                let named_route = route_name.filter(|route| !route.is_empty());
                let (next_route, next_fp, next_source) = {
                    let mut rt = lock_runtime(&runtime);
                    let resolved = if keep_current_route {
                        let route_label = current_route.as_deref().unwrap_or("");
                        let fp = source_fingerprint(&SourceKeyInput::from_endpoint(
                            route_label,
                            &update,
                            built.generation,
                            auth_origin,
                        ));
                        let source = if current_route.is_some() {
                            rt.sources.intern(route_label, fp)
                        } else if fp == current_fingerprint {
                            Some(current_source)
                        } else {
                            rt.sources.fresh()
                        };
                        (current_route.clone(), fp, source)
                    } else if let Some(route) = named_route {
                        let fp = source_fingerprint(&SourceKeyInput::from_endpoint(
                            &route,
                            &update,
                            built.generation,
                            auth_origin,
                        ));
                        let source = rt.sources.intern(&route, fp);
                        (Some(route), fp, source)
                    } else if let Some(provider) = scope.as_ref().or(target_scope.as_ref()) {
                        // An unnamed guarded update keeps the configured provider,
                        // the same route key used to preview its windows.
                        let route = provider.provider_id.clone();
                        let fp = source_fingerprint(&SourceKeyInput::from_endpoint(
                            &route,
                            &update,
                            built.generation,
                            auth_origin,
                        ));
                        let source = rt.sources.intern(&route, fp);
                        (Some(route), fp, source)
                    } else {
                        let fp = source_fingerprint(&SourceKeyInput::from_endpoint(
                            "",
                            &update,
                            built.generation,
                            auth_origin,
                        ));
                        (None, fp, rt.sources.fresh())
                    };
                    resolved
                };
                let Some(next_source) = next_source else {
                    let _ = ack.send(Err("sampler source id exhausted".to_string()));
                    continue;
                };
                let now = tokio::time::Instant::now();
                if let Some(preview) = prepared_preview.as_ref() {
                    if preview.endpoint_generation != next_generation
                        || preview.auth_generation != next_auth
                        || preview.source.is_some_and(|source| source != next_source)
                        || preview.valid_until.is_some_and(|deadline| deadline <= now)
                    {
                        let _ = ack.send(Err("sampler route preview is stale".into()));
                        continue;
                    }
                }
                if let Some(access) = &access {
                    let mut guard_scope = access.scope.lock().unwrap_or_else(|p| p.into_inner());
                    // Legacy endpoint replacement changes the same configured provider.
                    if !explicit_scope {
                        built.provider_scope.provider_id = guard_scope.provider_id.clone();
                    }
                    guard_scope.provider_id = built.provider_scope.provider_id.clone();
                    guard_scope.backend = built.api_backend;
                    guard_scope.model = built.model.clone();
                    built.provider_scope = guard_scope.clone();
                }
                cache_limit = CacheLimit::default();
                expired_refresh_pending = false;
                pending_recheck = None;
                let next_deadline = if let Some(preview) = prepared_preview {
                    let selected = preview
                        .windows
                        .known()
                        .zip(preview.window_kind)
                        .map(|(tokens, kind)| WindowValue { tokens, kind });
                    let deadline = preview.valid_until;
                    {
                        let mut rt = lock_runtime(&runtime);
                        rt.set_active_auth(next_source, next_auth, seed.as_ref());
                        built.context_window = preview.windows.context_window;
                        sync_runtime_fields(&mut rt, &built);
                        rt.discovered_context_window = (!built.context_window_overridden)
                            .then_some(preview.windows.known())
                            .flatten();
                        rt.discovered_max_completion_tokens = None;
                        rt.active_window = selected;
                        rt.active_source = Some(next_source);
                        rt.active_generation = built.generation;
                        rt.active_model = built.model.clone();
                        rt.active_catalog_expires_at = (preview.window_kind
                            == Some(WindowKind::Catalog))
                        .then_some(deadline)
                        .flatten();
                        rt.active_runtime_expires_at = (preview.window_kind
                            == Some(WindowKind::Runtime))
                        .then_some(deadline)
                        .flatten();
                    }
                    publish_model_windows(&windows_tx, preview.windows);
                    deadline
                } else {
                    sync_runtime_endpoint(
                        &runtime,
                        &windows_tx,
                        next_source,
                        &mut built,
                        next_auth,
                        seed.as_ref(),
                        now,
                    )
                };
                reschedule_ttl(
                    &mut ttl_task,
                    &mut ttl_deadline,
                    next_deadline,
                    next_source,
                    built.generation,
                    &built.model,
                    &cmd_tx,
                );
                current_route = next_route;
                current_source = next_source;
                current_fingerprint = next_fp;
                current_auth = next_auth;
                maybe_enqueue_rediscovery(
                    &mut queues,
                    current_source,
                    &built,
                    current_auth,
                    &client,
                    &cmd_tx,
                    access.clone(),
                    None,
                );
                config = built;
                // Publish in actor order before acknowledging; concurrent callers
                // must not overwrite a later accepted endpoint after an earlier ack.
                #[cfg(test)]
                let drop_ack = update.model == crate::handle::DROP_APPLIED_ENDPOINT_ACK_MODEL
                    && crate::handle::DROP_APPLIED_ENDPOINT_ACK
                        .swap(false, std::sync::atomic::Ordering::SeqCst);
                *lock_endpoint(&endpoint) = Arc::new(update);
                #[cfg(test)]
                if drop_ack {
                    drop(ack);
                    continue;
                }
                let _ = ack.send(Ok(()));
            }
            SamplerCommand::EnablePrimaryRecheck => {
                primary_recheck_enabled = true;
            }
            SamplerCommand::PrimarySuccess { attempt } => {
                if !primary_recheck_enabled {
                    continue;
                }
                let matches_route = attempt.generation == config.generation
                    && attempt.source == current_source
                    && attempt.auth == current_auth
                    && if access.is_some() {
                        attempt.scope.backend == config.api_backend
                            && attempt.scope.model == config.model
                    } else {
                        attempt.scope == config.provider_scope
                    };
                if !matches_route {
                    continue;
                }
                let current_key = ProbeKey {
                    source: current_source,
                    generation: config.generation,
                    model: config.model.clone(),
                    auth: current_auth,
                };
                if queues
                    .get(&current_source)
                    .is_some_and(|q| q.running.is_some())
                {
                    if !lock_runtime(&runtime)
                        .book
                        .first_consumed(current_source, &config.model)
                        && pending_recheck
                            .as_ref()
                            .is_none_or(|(k, _)| k != &current_key)
                    {
                        pending_recheck = Some((current_key, attempt.auth));
                    }
                    continue;
                }
                maybe_try_recheck(
                    primary_recheck_enabled,
                    &mut queues,
                    &runtime,
                    current_source,
                    current_route.as_deref(),
                    &config,
                    current_auth,
                    attempt.auth,
                    &client,
                    &cmd_tx,
                    access.as_ref(),
                    &stop,
                    &mut recheck_tasks,
                );
            }
            SamplerCommand::DiscoveryFinished {
                key,
                backend,
                provider_id,
                discovered,
                batch,
                discovered_windows,
                permit,
            } => {
                let next_to_spawn = queues.get_mut(&key.source).and_then(|q| q.finish(&key));
                if queues
                    .get(&key.source)
                    .is_some_and(|q| q.running.is_none() && q.pending.is_none())
                {
                    queues.remove(&key.source);
                }

                let mut guarded_auth_gen = None;
                if let Some(access) = &access {
                    let Some(permit) = permit.as_ref() else {
                        if pending_recheck.as_ref().is_some_and(|(k, _)| k == &key) {
                            pending_recheck = None;
                        }
                        schedule_pending(
                            &mut queues,
                            next_to_spawn,
                            current_source,
                            &config,
                            current_auth,
                            &client,
                            &cmd_tx,
                            Some(access.clone()),
                        );
                        continue;
                    };
                    if access.validate(permit, &discovered.provider_scope).is_err()
                        || !access.source.is_current(permit)
                    {
                        if pending_recheck.as_ref().is_some_and(|(k, _)| k == &key) {
                            pending_recheck = None;
                        }
                        schedule_pending(
                            &mut queues,
                            next_to_spawn,
                            current_source,
                            &config,
                            current_auth,
                            &client,
                            &cmd_tx,
                            Some(access.clone()),
                        );
                        continue;
                    }
                    guarded_auth_gen = Some(permit.auth_generation());
                }

                let matches_current = key.source == current_source
                    && key.generation == config.generation
                    && key.model == config.model
                    && key.auth == current_auth
                    && config.api_backend == backend
                    && config.provider_scope.provider_id == provider_id
                    && (access.is_none() || config.provider_scope == discovered.provider_scope);

                if matches_current {
                    let now = tokio::time::Instant::now();
                    let target_source = if let Some(access) = &access {
                        let auth_gen = guarded_auth_gen.expect("guarded validated above");
                        let route = current_route
                            .as_deref()
                            .unwrap_or(&discovered.provider_scope.provider_id);
                        let mut key_input = SourceKeyInput::from_config(
                            route,
                            &discovered,
                            AuthOrigin::Guarded {
                                owner_id: access.owner_id(),
                                generation: auth_gen,
                                api_key: discovered.api_key.as_deref(),
                            },
                        );
                        key_input.endpoint_generation = key.generation;
                        let fp = source_fingerprint(&key_input);
                        lock_runtime(&runtime)
                            .sources
                            .intern(route, fp)
                            .map(|source| (source, fp))
                    } else {
                        Some((current_source, current_fingerprint))
                    };

                    if let Some((target_source, target_fp)) = target_source {
                        let prev_source = current_source;
                        let prev_overridden = config.context_window_overridden;
                        let (active_adopted, active_unloaded) =
                            if let Some((batch, fetched_at)) = batch.as_ref() {
                                merge_batch(
                                    &runtime,
                                    target_source,
                                    batch,
                                    &config.model,
                                    *fetched_at,
                                    now,
                                )
                            } else {
                                (false, false)
                            };
                        if access.is_some() {
                            install_guarded_windows(&mut config, &discovered);
                            current_source = target_source;
                            current_auth = guarded_auth_gen;
                            current_fingerprint = target_fp;
                            let mut rt = lock_runtime(&runtime);
                            rt.active_seed_source = None;
                            rt.active_auth_gen = guarded_auth_gen;
                        }
                        if let Some((batch, fetched_at)) = batch.as_ref() {
                            if now.saturating_duration_since(*fetched_at) < crate::windows::TTL {
                                crate::models::apply_model_capabilities(&mut config, batch.active);
                            }
                        }
                        let next_deadline = apply_runtime_after_discovery(
                            &runtime,
                            &windows_tx,
                            target_source,
                            &mut config,
                            discovered_windows,
                            now,
                        );
                        if active_adopted
                            || active_unloaded
                            || target_source != prev_source
                            || config.context_window_overridden != prev_overridden
                        {
                            if active_adopted {
                                expired_refresh_pending = false;
                            }
                            reschedule_ttl(
                                &mut ttl_task,
                                &mut ttl_deadline,
                                next_deadline,
                                target_source,
                                config.generation,
                                &config.model,
                                &cmd_tx,
                            );
                        }
                    }
                }

                schedule_pending(
                    &mut queues,
                    next_to_spawn,
                    current_source,
                    &config,
                    current_auth,
                    &client,
                    &cmd_tx,
                    access.clone(),
                );
                let current_key_after = ProbeKey {
                    source: current_source,
                    generation: config.generation,
                    model: config.model.clone(),
                    auth: current_auth,
                };
                // A regular probe may reveal a different private source. A success
                // belongs only to the source that actually served that request.
                if key != current_key_after
                    && pending_recheck.as_ref().is_some_and(|(k, _)| k == &key)
                {
                    pending_recheck = None;
                }
                if queues
                    .get(&current_source)
                    .is_none_or(|q| q.running.is_none())
                    && pending_recheck
                        .as_ref()
                        .is_some_and(|(k, _)| k == &current_key_after)
                {
                    if let Some((_, expected_auth)) = pending_recheck.take() {
                        maybe_try_recheck(
                            primary_recheck_enabled,
                            &mut queues,
                            &runtime,
                            current_source,
                            current_route.as_deref(),
                            &config,
                            current_auth,
                            expected_auth,
                            &client,
                            &cmd_tx,
                            access.as_ref(),
                            &stop,
                            &mut recheck_tasks,
                        );
                    }
                }
            }
            SamplerCommand::RecheckFinished {
                key,
                backend,
                provider_id,
                discovered,
                batch,
                discovered_context,
                permit,
            } => {
                recheck_tasks.retain(|(k, _)| k != &key);
                let next_to_spawn = queues.get_mut(&key.source).and_then(|q| q.finish(&key));
                if queues
                    .get(&key.source)
                    .is_some_and(|q| q.running.is_none() && q.pending.is_none())
                {
                    queues.remove(&key.source);
                }

                let mut guarded_auth_gen = None;
                if let Some(access) = &access {
                    let Some(permit) = permit.as_ref() else {
                        schedule_pending(
                            &mut queues,
                            next_to_spawn,
                            current_source,
                            &config,
                            current_auth,
                            &client,
                            &cmd_tx,
                            Some(access.clone()),
                        );
                        continue;
                    };
                    if access.validate(permit, &discovered.provider_scope).is_err()
                        || !access.source.is_current(permit)
                    {
                        schedule_pending(
                            &mut queues,
                            next_to_spawn,
                            current_source,
                            &config,
                            current_auth,
                            &client,
                            &cmd_tx,
                            Some(access.clone()),
                        );
                        continue;
                    }
                    guarded_auth_gen = Some(permit.auth_generation());
                }

                let matches_current = key.source == current_source
                    && key.generation == config.generation
                    && key.model == config.model
                    && key.auth == current_auth
                    && config.api_backend == backend
                    && config.provider_scope.provider_id == provider_id
                    && (access.is_none() || config.provider_scope == discovered.provider_scope);

                if matches_current {
                    if let Some((batch, fetched_at)) = batch.as_ref() {
                        let now = tokio::time::Instant::now();
                        let target_source = if let Some(access) = &access {
                            let auth_gen = guarded_auth_gen.expect("guarded validated above");
                            let route = current_route
                                .as_deref()
                                .unwrap_or(&discovered.provider_scope.provider_id);
                            let mut key_input = SourceKeyInput::from_config(
                                route,
                                &discovered,
                                AuthOrigin::Guarded {
                                    owner_id: access.owner_id(),
                                    generation: auth_gen,
                                    api_key: discovered.api_key.as_deref(),
                                },
                            );
                            key_input.endpoint_generation = key.generation;
                            let fp = source_fingerprint(&key_input);
                            lock_runtime(&runtime)
                                .sources
                                .intern(route, fp)
                                .map(|source| (source, fp))
                        } else {
                            Some((current_source, current_fingerprint))
                        };

                        if let Some((target_source, target_fp)) = target_source {
                            let prev_source = current_source;
                            let prev_overridden = config.context_window_overridden;
                            let (active_adopted, active_unloaded) = merge_batch(
                                &runtime,
                                target_source,
                                batch,
                                &config.model,
                                *fetched_at,
                                now,
                            );
                            if access.is_some() {
                                // Recheck updates only window metadata; keep output cap and parallel flags untouched.
                                current_source = target_source;
                                current_auth = guarded_auth_gen;
                                current_fingerprint = target_fp;
                                let mut rt = lock_runtime(&runtime);
                                rt.active_seed_source = None;
                                rt.active_auth_gen = guarded_auth_gen;
                            }
                            let next_deadline = apply_runtime_after_discovery(
                                &runtime,
                                &windows_tx,
                                target_source,
                                &mut config,
                                (discovered_context, None),
                                now,
                            );
                            if active_adopted
                                || active_unloaded
                                || target_source != prev_source
                                || config.context_window_overridden != prev_overridden
                            {
                                if active_adopted {
                                    expired_refresh_pending = false;
                                }
                                reschedule_ttl(
                                    &mut ttl_task,
                                    &mut ttl_deadline,
                                    next_deadline,
                                    target_source,
                                    config.generation,
                                    &config.model,
                                    &cmd_tx,
                                );
                            }
                        }
                    }
                }

                schedule_pending(
                    &mut queues,
                    next_to_spawn,
                    current_source,
                    &config,
                    current_auth,
                    &client,
                    &cmd_tx,
                    access.clone(),
                );
                let current_key_after = ProbeKey {
                    source: current_source,
                    generation: config.generation,
                    model: config.model.clone(),
                    auth: current_auth,
                };
                if queues
                    .get(&current_source)
                    .is_none_or(|q| q.running.is_none())
                    && pending_recheck
                        .as_ref()
                        .is_some_and(|(k, _)| k == &current_key_after)
                {
                    if let Some((_, expected_auth)) = pending_recheck.take() {
                        maybe_try_recheck(
                            primary_recheck_enabled,
                            &mut queues,
                            &runtime,
                            current_source,
                            current_route.as_deref(),
                            &config,
                            current_auth,
                            expected_auth,
                            &client,
                            &cmd_tx,
                            access.as_ref(),
                            &stop,
                            &mut recheck_tasks,
                        );
                    }
                }
            }
            SamplerCommand::TtlExpired {
                source,
                generation,
                model,
                deadline,
            } => {
                if source != current_source
                    || generation != config.generation
                    || model != config.model
                    || ttl_deadline != Some(deadline)
                {
                    continue;
                }
                let now = tokio::time::Instant::now();
                let (next_deadline, expired_any, _selected) =
                    refresh_runtime_window(&runtime, &windows_tx, current_source, &mut config, now);
                if expired_any {
                    expired_refresh_pending = true;
                }
                reschedule_ttl(
                    &mut ttl_task,
                    &mut ttl_deadline,
                    next_deadline,
                    current_source,
                    config.generation,
                    &config.model,
                    &cmd_tx,
                );
            }
            SamplerCommand::Stop => {
                stop.cancel();
                for (_, handle) in recheck_tasks.drain(..) {
                    handle.abort();
                }
                if let Some(handle) = ttl_task.take() {
                    handle.abort();
                }
                for token in tokens.values() {
                    token.cancel();
                }
                break;
            }
        }
    }
}

fn install_guarded_windows(current: &mut SamplerConfig, resolved: &SamplerConfig) {
    current.context_window = resolved.context_window;
    current.max_completion_tokens = resolved.max_completion_tokens;
    current.context_window_overridden = resolved.context_window_overridden;
    current.max_completion_tokens_overridden = resolved.max_completion_tokens_overridden;
}

#[allow(clippy::too_many_arguments)]
fn compute_guarded_attempt(
    access: &Arc<GuardedAccess>,
    permit: &Arc<PermitSnapshot>,
    runtime: &Mutex<SamplerRuntimeConfig>,
    windows_tx: &tokio::sync::watch::Sender<ModelWindows>,
    config: &mut SamplerConfig,
    current_source: &mut SourceId,
    current_route: Option<&str>,
    current_auth: &mut Option<u64>,
    current_fingerprint: &mut [u8; 32],
    pending_recheck: &mut Option<(ProbeKey, Option<u64>)>,
    queues: &mut HashMap<SourceId, RegularQueue>,
    ttl_task: &mut Option<tokio::task::AbortHandle>,
    ttl_deadline: &mut Option<tokio::time::Instant>,
    expired_refresh_pending: &mut bool,
    client: &SamplingHttpClient,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
) -> AttemptWindow {
    let route = current_route.unwrap_or(&permit.config.provider_scope.provider_id);
    let permit_fp = permit.source_fingerprint(route, config.generation);
    let now = tokio::time::Instant::now();
    let same_route = config.provider_scope == permit.config.provider_scope
        && config.model == permit.config.model;
    let current_permit = same_route && access.current_snapshot(permit);
    let mut matches_active_source = same_route
        && permit_fp == *current_fingerprint
        && *current_auth == Some(permit.auth_generation);

    // Bind a current permit before queuing discovery. The public endpoint may
    // omit private headers, and a rotated permit must never wait on the old
    // source's queue or spend its first-success allowance.
    if current_permit && !matches_active_source {
        let seed = access
            .source
            .directory_seed(&permit.config.provider_scope)
            .filter(|seed| seed.auth_generation == permit.auth_generation);
        let source = lock_runtime(runtime).sources.intern(route, permit_fp);
        if let Some(source) = source {
            matches_active_source = true;
            *current_source = source;
            *current_fingerprint = permit_fp;
            *current_auth = Some(permit.auth_generation);
            *pending_recheck = None;
            *expired_refresh_pending = false;
            install_guarded_windows(config, &permit.config);
            let deadline = sync_runtime_endpoint(
                runtime,
                windows_tx,
                source,
                config,
                *current_auth,
                seed.as_ref(),
                now,
            );
            reschedule_ttl(
                ttl_task,
                ttl_deadline,
                deadline,
                source,
                config.generation,
                &config.model,
                cmd_tx,
            );
            if permit.config.model_discovery || seed.is_some() {
                maybe_enqueue_rediscovery(
                    queues,
                    source,
                    config,
                    *current_auth,
                    client,
                    cmd_tx,
                    Some(access.clone()),
                    Some(permit.clone()),
                );
            }
        }
    } else if current_permit {
        let current_source = *current_source;
        let (next_deadline, just_expired, _selected) =
            refresh_runtime_window(runtime, windows_tx, current_source, config, now);
        if just_expired {
            reschedule_ttl(
                ttl_task,
                ttl_deadline,
                next_deadline,
                current_source,
                config.generation,
                &config.model,
                cmd_tx,
            );
        }
        if just_expired || *expired_refresh_pending {
            *expired_refresh_pending = false;
            access.reset_resolution();
            maybe_enqueue_rediscovery(
                queues,
                current_source,
                config,
                *current_auth,
                client,
                cmd_tx,
                Some(access.clone()),
                Some(permit.clone()),
            );
        }
    }

    let current_source = *current_source;
    let (source, value, max_output) = {
        let rt = lock_runtime(runtime);
        let explicit = permit
            .config
            .context_window_overridden
            .then_some(permit.config.context_window);
        let (source, value) = if matches_active_source {
            let val = rt
                .book
                .get(current_source, &permit.config.model, explicit, now);
            (current_source, val)
        } else if let Some(found) = rt.sources.lookup(route, permit_fp) {
            let val = rt.book.get(found, &permit.config.model, explicit, now);
            (found, val)
        } else {
            let val = explicit.filter(|&w| w > 0).map(|tokens| WindowValue {
                tokens,
                kind: WindowKind::Explicit,
            });
            (SourceId(0), val)
        };
        let max_output = if permit.config.max_completion_tokens_overridden {
            permit.config.max_completion_tokens
        } else if matches_active_source {
            rt.discovered_max_completion_tokens
                .unwrap_or(permit.config.max_completion_tokens)
        } else {
            permit.config.max_completion_tokens
        };
        (source, value, max_output)
    };
    AttemptWindow {
        generation: config.generation,
        scope: permit.replay_scope.clone(),
        value,
        max_output,
        auth: Some(permit.auth_generation),
        source,
    }
}

pub(crate) fn config_from_endpoint_update(
    update: &EndpointUpdate,
    auto_compact_threshold_percent: u8,
    generation: u64,
) -> Result<SamplerConfig, String> {
    let provider_scope = derive_provider_scope(
        update.api_backend,
        None,
        update.model.clone(),
        &update.base_url,
    )
    .map_err(|err| err.to_string())?;
    Ok(SamplerConfig {
        base_url: update.base_url.clone(),
        api_key: update.api_key.clone(),
        model: update.model.clone(),
        api_backend: update.api_backend,
        auth_scheme: update.auth_scheme,
        headers: update.headers.clone(),
        header_values: update.header_values,
        command_cwd: update.command_cwd.clone(),
        query_params: update.query_params.clone(),
        context_window: update.context_window,
        context_window_overridden: update.context_window_overridden,
        max_completion_tokens: update.max_completion_tokens,
        max_completion_tokens_overridden: update.max_completion_tokens_overridden,
        parallel_tool_calls: update.parallel_tool_calls,
        parallel_tool_calls_overridden: update.parallel_tool_calls_overridden,
        auto_compact_threshold_percent,
        model_discovery: update.model_discovery,
        models_url: update.models_url.clone(),
        models_inherit_request_config: update.models_inherit_request_config,
        prompt_cache: update.prompt_cache.clone(),
        prompt_cache_overrides: update.prompt_cache_overrides.clone(),
        include_stream_options: update.include_stream_options,
        accepts_images: update.accepts_images,
        generation,
        provider_scope,
    })
}

fn next_ttl_deadline(
    selected: Option<WindowValue>,
    cat_exp: Option<tokio::time::Instant>,
    run_exp: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let exp = match selected?.kind {
        WindowKind::Explicit => return None,
        WindowKind::Runtime => run_exp,
        WindowKind::Catalog => cat_exp,
    }?;
    (exp > now).then_some(exp)
}

fn reschedule_ttl(
    ttl_task: &mut Option<tokio::task::AbortHandle>,
    ttl_deadline: &mut Option<tokio::time::Instant>,
    deadline: Option<tokio::time::Instant>,
    source: SourceId,
    generation: u64,
    model: &str,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
) {
    if let Some(handle) = ttl_task.take() {
        handle.abort();
    }
    *ttl_deadline = deadline;
    let Some(deadline) = deadline else {
        return;
    };
    let cmd_tx = cmd_tx.clone();
    let model = model.to_owned();
    let handle = tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let _ = cmd_tx.send(SamplerCommand::TtlExpired {
            source,
            generation,
            model,
            deadline,
        });
    })
    .abort_handle();
    *ttl_task = Some(handle);
}

fn merge_batch(
    runtime: &Mutex<SamplerRuntimeConfig>,
    source: SourceId,
    batch: &crate::models::DiscoveryBatch,
    active_model: &str,
    fetched_at: tokio::time::Instant,
    now: tokio::time::Instant,
) -> (bool, bool) {
    let mut rt = lock_runtime(runtime);
    let mut active_adopted = false;
    let mut active_unloaded = false;
    let is_fresh = now.saturating_duration_since(fetched_at) < crate::windows::TTL;
    for (id, card) in &batch.cards {
        rt.book.merge_at(source, id, *card, fetched_at);
        if id == active_model {
            if is_fresh
                && (card.catalog.is_some_and(|n| n > 0)
                    || (card.runtime.is_some_and(|n| n > 0) && !card.unloaded))
            {
                active_adopted = true;
            }
            if card.unloaded {
                active_unloaded = true;
            }
        }
    }
    (active_adopted, active_unloaded)
}

fn sync_runtime_endpoint(
    runtime: &Mutex<SamplerRuntimeConfig>,
    windows_tx: &tokio::sync::watch::Sender<ModelWindows>,
    source: SourceId,
    config: &mut SamplerConfig,
    auth: Option<u64>,
    seed: Option<&crate::DirectorySeed>,
    now: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let explicit = config
        .context_window_overridden
        .then_some(config.context_window);
    let (model_windows, next_deadline) = {
        let mut rt = lock_runtime(runtime);
        rt.set_active_auth(source, auth, seed);
        let selected = rt.book.get(source, &config.model, explicit, now);
        let (cat_exp, run_exp) = rt.book.expiry_times(source, &config.model);
        let model_windows = ModelWindows::new(selected, config.max_completion_tokens);
        config.context_window = model_windows.context_window;
        sync_runtime_fields(&mut rt, config);
        rt.discovered_context_window = (!config.context_window_overridden)
            .then_some(selected.map(|v| v.tokens))
            .flatten();
        rt.discovered_max_completion_tokens = None;
        rt.active_window = selected;
        rt.active_source = Some(source);
        rt.active_generation = config.generation;
        rt.active_model = config.model.clone();
        rt.active_catalog_expires_at = cat_exp;
        rt.active_runtime_expires_at = run_exp;
        (
            model_windows,
            next_ttl_deadline(selected, cat_exp, run_exp, now),
        )
    };
    publish_model_windows(windows_tx, model_windows);
    next_deadline
}

fn apply_runtime_after_discovery(
    runtime: &Mutex<SamplerRuntimeConfig>,
    windows_tx: &tokio::sync::watch::Sender<ModelWindows>,
    source: SourceId,
    config: &mut SamplerConfig,
    discovered_windows: (Option<u64>, Option<u32>),
    now: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let explicit = config
        .context_window_overridden
        .then_some(config.context_window);
    let (model_windows, next_deadline) = {
        let mut rt = lock_runtime(runtime);
        let selected = rt.book.get(source, &config.model, explicit, now);
        let (cat_exp, run_exp) = rt.book.expiry_times(source, &config.model);
        let model_windows = ModelWindows::new(selected, config.max_completion_tokens);
        config.context_window = model_windows.context_window;
        sync_runtime_fields(&mut rt, config);
        if !config.context_window_overridden {
            rt.discovered_context_window = selected.map(|v| v.tokens).filter(|&w| w > 0);
        }
        if !config.max_completion_tokens_overridden {
            if let Some(max_out) = discovered_windows.1.filter(|&m| m > 0) {
                rt.discovered_max_completion_tokens = Some(max_out);
            }
        }
        rt.active_window = selected;
        rt.active_source = Some(source);
        rt.active_generation = config.generation;
        rt.active_model = config.model.clone();
        rt.active_catalog_expires_at = cat_exp;
        rt.active_runtime_expires_at = run_exp;
        (
            model_windows,
            next_ttl_deadline(selected, cat_exp, run_exp, now),
        )
    };
    publish_model_windows(windows_tx, model_windows);
    next_deadline
}

fn refresh_runtime_window(
    runtime: &Mutex<SamplerRuntimeConfig>,
    windows_tx: &tokio::sync::watch::Sender<ModelWindows>,
    source: SourceId,
    config: &mut SamplerConfig,
    now: tokio::time::Instant,
) -> (Option<tokio::time::Instant>, bool, Option<WindowValue>) {
    let explicit = config
        .context_window_overridden
        .then_some(config.context_window);
    let (model_windows, next_deadline, expired_any, selected) = {
        let mut rt = lock_runtime(runtime);
        let prev = rt.active_window;
        let selected = rt.book.get(source, &config.model, explicit, now);
        let (cat_exp, run_exp) = rt.book.expiry_times(source, &config.model);
        let expired_any = !config.context_window_overridden
            && prev.is_some_and(|old| selected != Some(old))
            && rt.book.has_expired_slot(source, &config.model, now);
        let model_windows = ModelWindows::new(selected, config.max_completion_tokens);
        config.context_window = model_windows.context_window;
        sync_runtime_fields(&mut rt, config);
        rt.discovered_context_window = (!config.context_window_overridden)
            .then_some(selected.map(|v| v.tokens))
            .flatten();
        rt.active_window = selected;
        rt.active_source = Some(source);
        rt.active_generation = config.generation;
        rt.active_model = config.model.clone();
        rt.active_catalog_expires_at = cat_exp;
        rt.active_runtime_expires_at = run_exp;
        (
            model_windows,
            next_ttl_deadline(selected, cat_exp, run_exp, now),
            expired_any,
            selected,
        )
    };
    publish_model_windows(windows_tx, model_windows);
    (next_deadline, expired_any, selected)
}

fn sync_runtime_fields(runtime: &mut SamplerRuntimeConfig, config: &SamplerConfig) {
    runtime.context_window = config.context_window;
    runtime.max_completion_tokens = config.max_completion_tokens;
    runtime.context_window_overridden = config.context_window_overridden;
    runtime.max_completion_tokens_overridden = config.max_completion_tokens_overridden;
    runtime.parallel_tool_calls = config.parallel_tool_calls;
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn merge_discovered_windows(
    current: &mut SamplerConfig,
    generation: u64,
    backend: ApiBackend,
    provider_id: &str,
    model: &str,
    context_window: u64,
    max_completion_tokens: u32,
    parallel_tool_calls: Option<bool>,
) -> bool {
    if current.generation != generation
        || current.api_backend != backend
        || current.provider_scope.provider_id != provider_id
        || current.model != model
    {
        return false;
    }
    if !current.context_window_overridden {
        current.context_window = context_window;
    }
    if !current.max_completion_tokens_overridden {
        current.max_completion_tokens = max_completion_tokens;
    }
    if !current.parallel_tool_calls_overridden {
        current.parallel_tool_calls = parallel_tool_calls;
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecheckEligibility {
    Eligible,
    IneligibleConsumeFirst,
    SkipWithoutConsume,
}

fn can_recheck_discovery(
    config: &SamplerConfig,
    access: Option<&Arc<GuardedAccess>>,
    permit: Option<&crate::SamplingPermit>,
) -> RecheckEligibility {
    if let Some(access) = access {
        let Some(permit) = permit else {
            return RecheckEligibility::SkipWithoutConsume;
        };
        if access.stop.is_cancelled() || !access.source.is_current(permit) {
            return RecheckEligibility::SkipWithoutConsume;
        }
        let permit_cfg = &permit.snapshot.config;
        if permit_cfg.context_window_overridden {
            return RecheckEligibility::IneligibleConsumeFirst;
        }
        if let Some(seed) = access.source.directory_seed(&permit_cfg.provider_scope) {
            if seed.auth_generation != permit.auth_generation() {
                RecheckEligibility::SkipWithoutConsume
            } else if seed.refresh_allowed {
                RecheckEligibility::Eligible
            } else {
                RecheckEligibility::IneligibleConsumeFirst
            }
        } else if crate::models::can_discover(permit_cfg) {
            RecheckEligibility::Eligible
        } else {
            RecheckEligibility::IneligibleConsumeFirst
        }
    } else if !config.context_window_overridden && crate::models::can_discover(config) {
        RecheckEligibility::Eligible
    } else {
        RecheckEligibility::IneligibleConsumeFirst
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_try_recheck(
    recheck_enabled: bool,
    queues: &mut HashMap<SourceId, RegularQueue>,
    runtime: &Mutex<SamplerRuntimeConfig>,
    current_source: SourceId,
    current_route: Option<&str>,
    config: &SamplerConfig,
    current_auth: Option<u64>,
    expected_attempt_auth: Option<u64>,
    client: &SamplingHttpClient,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    access: Option<&Arc<GuardedAccess>>,
    stop: &CancellationToken,
    recheck_tasks: &mut Vec<(ProbeKey, tokio::task::AbortHandle)>,
) {
    if !recheck_enabled
        || stop.is_cancelled()
        || queues
            .get(&current_source)
            .is_some_and(|q| q.running.is_some())
    {
        return;
    }
    if lock_runtime(runtime)
        .book
        .first_consumed(current_source, &config.model)
    {
        return;
    }
    // Wait for regular discovery to bind the source first. With an explicit
    // window on that same generation there is nothing to probe, and acquiring
    // another guarded permit could re-enter a revoked turn's authority.
    if config.context_window_overridden && current_auth == expected_attempt_auth {
        lock_runtime(runtime)
            .book
            .consume_first(current_source, &config.model);
        return;
    }
    let permit = match access {
        Some(access) => {
            if access.stop.is_cancelled() {
                return;
            }
            let Ok(permit) = access.begin_at(&config.provider_scope, config.generation, None)
            else {
                return;
            };
            if !access.source.is_current(&permit) {
                return;
            }
            if expected_attempt_auth.is_some_and(|expected| expected != permit.auth_generation()) {
                return;
            }
            if current_auth.is_some_and(|auth| auth != permit.auth_generation()) {
                return;
            }
            // A new permit may carry different private headers even under the
            // same auth generation. Its success must earn its own recheck.
            let route = current_route.unwrap_or(&config.provider_scope.provider_id);
            let fp = permit.snapshot.source_fingerprint(route, config.generation);
            if lock_runtime(runtime).sources.lookup(route, fp) != Some(current_source) {
                return;
            }
            Some(permit)
        }
        None => None,
    };
    match can_recheck_discovery(config, access, permit.as_ref()) {
        RecheckEligibility::Eligible => {}
        RecheckEligibility::IneligibleConsumeFirst => {
            lock_runtime(runtime)
                .book
                .consume_first(current_source, &config.model);
            return;
        }
        RecheckEligibility::SkipWithoutConsume => return,
    }
    let now = tokio::time::Instant::now();
    let key = ProbeKey {
        source: current_source,
        generation: config.generation,
        model: config.model.clone(),
        auth: current_auth,
    };
    let claimed =
        lock_runtime(runtime)
            .book
            .claim_recheck(current_source, &config.model, true, false, now);
    if !claimed {
        return;
    }
    if let Some(dispatch) = queues.entry(current_source).or_default().enqueue(key, None) {
        let abort = spawn_model_recheck(
            dispatch.clone(),
            config.clone(),
            client.clone(),
            cmd_tx.clone(),
            access.cloned(),
            permit,
            stop.clone(),
        );
        recheck_tasks.push((dispatch, abort));
    }
}

fn should_enqueue_discovery(config: &SamplerConfig, access: Option<&Arc<GuardedAccess>>) -> bool {
    if let Some(access) = access {
        if let Some(seed) = access.source.directory_seed(&config.provider_scope) {
            let now = tokio::time::Instant::now();
            let active_fresh = crate::access::card_window_fresh(
                seed.cards.get(&config.model),
                seed.observed_at,
                now,
            );
            if !seed.refresh_allowed || active_fresh || config.context_window_overridden {
                return false;
            }
        }
        true
    } else {
        crate::models::can_discover(config)
    }
}

// A bind can supply its own immutable permit. Other callers resolve access at dispatch.
#[allow(clippy::too_many_arguments)]
fn maybe_enqueue_rediscovery(
    queues: &mut HashMap<SourceId, RegularQueue>,
    source: SourceId,
    config: &SamplerConfig,
    auth: Option<u64>,
    client: &SamplingHttpClient,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    access: Option<Arc<GuardedAccess>>,
    bound: Option<Arc<PermitSnapshot>>,
) {
    if !should_enqueue_discovery(config, access.as_ref()) {
        return;
    }
    let key = ProbeKey {
        source,
        generation: config.generation,
        model: config.model.clone(),
        auth,
    };
    if let Some(dispatch) = queues
        .entry(source)
        .or_default()
        .enqueue(key, bound.as_ref())
    {
        spawn_model_discovery(
            dispatch,
            config.clone(),
            client.clone(),
            cmd_tx.clone(),
            access,
            bound,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn schedule_pending(
    queues: &mut HashMap<SourceId, RegularQueue>,
    pending: Option<PendingDiscovery>,
    current_source: SourceId,
    config: &SamplerConfig,
    current_auth: Option<u64>,
    client: &SamplingHttpClient,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    access: Option<Arc<GuardedAccess>>,
) {
    let Some(PendingDiscovery { key, bound }) = pending else {
        return;
    };
    if key.source != current_source
        || key.generation != config.generation
        || key.model != config.model
        || key.auth != current_auth
    {
        return;
    }
    maybe_enqueue_rediscovery(
        queues,
        current_source,
        config,
        current_auth,
        client,
        cmd_tx,
        access,
        bound,
    );
}

fn emit_cancelled(event_tx: &crate::delivery::SamplingSink, request_id: String) {
    let _ = event_tx.send(SamplingEvent::Error {
        request_id,
        error: SamplingError::Cancelled,
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_request(
    config: &SamplerConfig,
    attempt: &AttemptWindow,
    cache_limit: CacheLimit,
    client: &SamplingHttpClient,
    request_id: String,
    request: RequestPayload,
    token_estimate: RequestTokenEstimate,
    tokens: &mut HashMap<String, CancellationToken>,
    pending_cancels: &mut PendingCancels,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    event_tx: &crate::delivery::SamplingSink,
) {
    let cancel = CancellationToken::new();
    if pending_cancels.remove(&request_id) {
        cancel.cancel();
    }
    let mut config = config.clone();
    let window = attempt.known();
    let max_output = attempt.max_output;
    tokens.insert(request_id.clone(), cancel.clone());
    let client = client.clone();
    let event_tx = event_tx.clone();
    let cmd_tx = cmd_tx.clone();
    let finished_id = request_id.clone();
    tokio::spawn(async move {
        let submit = async {
            let token_estimate = if crate::ImageBudget::needs_measurement(&request.items) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => token_estimate,
                    budget = crate::ImageBudget::for_payload(&request) => budget.estimate(&request),
                }
            } else {
                token_estimate
            };
            if !cancel.is_cancelled() {
                let mut cap = max_output;
                if let Some(req_cap) = request.max_output_tokens().filter(|&cap| cap > 0) {
                    cap = cap.min(req_cap);
                }
                match bound_output(
                    token_estimate,
                    window,
                    cap,
                    minimum_output_tokens(config.api_backend),
                ) {
                    Ok(output_tokens) => config.max_completion_tokens = output_tokens,
                    Err(short) => {
                        let error = SamplingError::OutputBudget {
                            available: short.available,
                            minimum: short.minimum,
                            backend: config.api_backend,
                        };
                        RequestTrace::streaming(&config, &request, &request_id).fail(&error);
                        let _ = event_tx.send(SamplingEvent::Error { request_id, error });
                        return;
                    }
                }
            }
            run_request(
                config,
                cache_limit,
                client,
                request_id,
                request,
                cancel,
                event_tx,
            )
            .await;
        };
        submit.await;
        let _ = cmd_tx.send(SamplerCommand::RequestFinished {
            request_id: finished_id,
        });
    });
}

struct Terminal {
    trace: RequestTrace,
    request_id: String,
    event_tx: crate::delivery::SamplingSink,
    sent: bool,
}

impl Terminal {
    fn complete(&mut self, response: ConversationResponse) {
        if self.sent {
            return;
        }
        self.sent = true;
        self.trace.complete(&response);
        let _ = self.event_tx.send(SamplingEvent::Completed {
            request_id: self.request_id.clone(),
            response,
        });
    }

    fn error(&mut self, error: SamplingError) {
        if self.sent {
            return;
        }
        self.sent = true;
        self.trace.fail(&error);
        let _ = self.event_tx.send(SamplingEvent::Error {
            request_id: self.request_id.clone(),
            error,
        });
    }
}

pub(crate) enum AttemptOutcome {
    Success(ConversationResponse),
    Retry {
        reason: RetryReasonKind,
        retry_after_ms: Option<u64>,
        final_error: SamplingError,
    },
    Fatal(SamplingError),
    Cancelled,
}

struct RetryWaitState {
    delay: Duration,
    started_at: tokio::time::Instant,
}

pub(crate) enum StreamSession {
    Chat(Box<ChatCompletionsAccumulator>),
    Responses(Box<ResponsesAccumulator>),
    Messages(Box<MessagesAccumulator>),
}

impl StreamSession {
    pub(crate) fn new(kind: StreamKind, scope: ProviderScope) -> Self {
        match kind {
            StreamKind::ChatCompletions => {
                Self::Chat(Box::new(ChatCompletionsAccumulator::new(scope)))
            }
            StreamKind::Responses => Self::Responses(Box::new(ResponsesAccumulator::new(scope))),
            StreamKind::Messages => Self::Messages(Box::new(MessagesAccumulator::new(scope))),
        }
    }

    fn for_request(kind: StreamKind, scope: ProviderScope, request: &RequestPayload) -> Self {
        let mut session = Self::new(kind, scope);
        if let Self::Messages(messages) = &mut session {
            messages.preserve_pause_turn = request.preserves_pause_turn();
        }
        session
    }

    pub(crate) fn apply(&mut self, ev: &ParsedSseEvent) -> Result<Vec<Delta>, SamplingError> {
        match self {
            Self::Chat(acc) => push_sse_line(acc, &format!("data: {}", ev.raw_data)),
            Self::Responses(acc) => acc
                .apply(&ev.event, &parse_sse_data(&ev.raw_data)?, &ev.raw_data)
                .map_err(SamplingError::from_provider_state),
            Self::Messages(acc) => acc
                .apply(&ev.event, &parse_sse_data(&ev.raw_data)?)
                .map_err(SamplingError::from_provider_state),
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        match self {
            Self::Chat(acc) => acc.saw_done || acc.fault.is_some(),
            Self::Responses(acc) => acc.completed || acc.fault.is_some(),
            Self::Messages(acc) => acc.stopped || acc.fault.is_some(),
        }
    }

    pub(crate) fn fault(&self) -> Option<&StreamFault> {
        match self {
            Self::Chat(acc) => acc.fault.as_ref(),
            Self::Responses(acc) => acc.fault.as_ref(),
            Self::Messages(acc) => acc.fault.as_ref(),
        }
    }

    pub(crate) fn saw_output(&self) -> bool {
        match self {
            Self::Chat(acc) => acc.saw_output,
            Self::Responses(acc) => acc.saw_output,
            Self::Messages(acc) => acc.saw_output,
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        match self {
            Self::Chat(acc) => acc.retained_bytes(),
            Self::Responses(acc) => acc.retained_bytes(),
            Self::Messages(acc) => acc.retained_bytes(),
        }
    }

    pub(crate) fn into_response(self) -> Result<ConversationResponse, SamplingError> {
        let mut response = match self {
            Self::Chat(acc) => acc.into_response(),
            Self::Responses(acc) => acc.into_response(),
            Self::Messages(acc) => acc.into_response(),
        }
        .map_err(SamplingError::from_provider_state)?;
        // Length and context-window stops must survive tool-call fragments.
        if !response.tool_calls().is_empty()
            && !matches!(
                response.stop_reason,
                Some(StopReason::MaxTokens)
                    | Some(StopReason::ModelContextWindowExceeded)
                    | Some(StopReason::ProviderRefusal)
            )
        {
            response.stop_reason = Some(StopReason::ToolCalls);
        }
        Ok(response)
    }

    pub(crate) fn incomplete_message(&self) -> &'static str {
        match self {
            Self::Chat(_) => "stream ended without [DONE]",
            Self::Responses(_) => "stream ended without response.completed",
            Self::Messages(_) => "stream ended without message_stop",
        }
    }
}

pub(crate) fn parse_sse_data(data: &str) -> Result<serde_json::Value, SamplingError> {
    if data.trim().is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_str(data).map_err(|e| SamplingError::Transport {
        message: e.to_string(),
    })
}

pub(crate) type EncodedBody = (serde_json::Value, Vec<ContentReservation>, Duration);

pub(crate) fn encode_body(
    backend: ApiBackend,
    request: &RequestPayload,
    max_completion_tokens: u32,
    include_stream_options: bool,
    allow_messages_cache: bool,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
) -> Result<EncodedBody, SamplingError> {
    protocol::enter_encode_budget(budget);
    let mut images = Duration::ZERO;
    let encoded = (|| {
        let start = std::time::Instant::now();
        let prepared = crate::image_prepare::prepare_images_owned(request).map_err(|message| {
            if message == "content budget exceeded" {
                SamplingError::BudgetExceeded { bytes: 0 }
            } else {
                SamplingError::Image { message }
            }
        })?;
        images = start.elapsed();
        encode_prepared_body(
            backend,
            &prepared,
            max_completion_tokens,
            include_stream_options,
            allow_messages_cache,
        )
    })();
    let charges = protocol::take_encode_charges().unwrap_or_default();
    match encoded {
        Ok(body) => Ok((body, charges, images)),
        Err(error) => {
            drop(charges);
            Err(error)
        }
    }
}

/// `fit_image` can take seconds for a screenshot. Run it on the blocking pool
/// so one worker is not stuck, and let cancel win without waiting for it.
pub(crate) async fn encode_body_off_runtime(
    cancel: &CancellationToken,
    backend: ApiBackend,
    request: RequestPayload,
    max_completion_tokens: u32,
    include_stream_options: bool,
    allow_messages_cache: bool,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
) -> Result<EncodedBody, Box<AttemptOutcome>> {
    select_blocking(cancel, move || {
        encode_body(
            backend,
            &request,
            max_completion_tokens,
            include_stream_options,
            allow_messages_cache,
            budget,
        )
    })
    .await
}

async fn select_blocking<T, F>(
    cancel: &CancellationToken,
    work: F,
) -> Result<T, Box<AttemptOutcome>>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, SamplingError> + Send + 'static,
{
    let task = tokio::task::spawn_blocking(work);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Box::new(AttemptOutcome::Cancelled)),
        joined = task => match joined {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(Box::new(AttemptOutcome::Fatal(error))),
            Err(_) => Err(Box::new(AttemptOutcome::Fatal(SamplingError::Transport {
                message: "image prepare failed".into(),
            }))),
        },
    }
}

pub(crate) fn encode_prepared_body(
    backend: ApiBackend,
    prepared: &ConversationRequest,
    max_completion_tokens: u32,
    include_stream_options: bool,
    allow_messages_cache: bool,
) -> Result<serde_json::Value, SamplingError> {
    let body = match backend {
        ApiBackend::ChatCompletions => encode_chat_completions_with_options(
            prepared,
            Some(max_completion_tokens),
            include_stream_options,
        ),
        ApiBackend::Responses => {
            encode_responses_with_options(prepared, Some(max_completion_tokens))
        }
        ApiBackend::Messages => encode_messages_with_cache_control(
            prepared,
            Some(max_completion_tokens),
            allow_messages_cache,
        ),
    }
    .map_err(|error| match error {
        budget_error @ protocol::ProviderStateError::BudgetExceeded { .. } => {
            SamplingError::from_provider_state(budget_error)
        }
        other => SamplingError::from(other),
    })?;
    if crate::image_prepare::request_has_images(prepared) {
        crate::image_prepare::reject_encoded_body(&body)
            .map_err(|message| SamplingError::Image { message })?;
    }
    Ok(body)
}

pub(crate) fn header_text(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

// Preserve a concise normalized overflow explanation ahead of a large echo.
// This is still attempt-local raw text; redaction precedes the actual display cap.
pub(crate) fn diagnostic_provider_body(
    body: &str,
    message: Option<&str>,
    code: Option<&str>,
    hint: &str,
) -> String {
    // SamplingError can be classified again after redaction and truncation.
    // Do not reintroduce an overflow marker from an echoed request.
    if body.trim().is_empty() {
        return "Provider returned an empty error".into();
    }
    // JSON escapes may hide a genuine error, and echoed input may
    // introduce a false one. Keep the provider fields in either case.
    let raw_overflow = is_context_overflow_hint(body, code);
    if raw_overflow != is_context_overflow_hint(hint, code) {
        return if hint.trim().is_empty() {
            "Provider returned an unrecognized JSON error".into()
        } else {
            hint.to_owned()
        };
    }
    if raw_overflow && !is_context_overflow_hint(&truncate_provider_error_body(body), code) {
        if let Some(message) = message.filter(|message| !message.is_empty()) {
            return format!("{message}\n{body}");
        }
    }
    body.to_string()
}

pub(crate) fn header_bool(headers: &reqwest::header::HeaderMap, name: &str) -> Option<bool> {
    let value = headers.get(name)?.to_str().ok()?;
    if value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

async fn run_request(
    config: SamplerConfig,
    cache_limit: CacheLimit,
    client: SamplingHttpClient,
    request_id: String,
    mut request: RequestPayload,
    cancel: CancellationToken,
    event_tx: crate::delivery::SamplingSink,
) {
    let mut terminal = Terminal {
        trace: RequestTrace::streaming(&config, &request, &request_id),
        request_id: request_id.clone(),
        event_tx: event_tx.clone(),
        sent: false,
    };
    if request.provider_scope.provider_id.trim().is_empty() || request.model.is_empty() {
        let scope = if request.provider_scope.provider_id.trim().is_empty() {
            &config.provider_scope
        } else {
            &request.provider_scope
        };
        let routed = (|| {
            let mut builder = request.try_to_builder()?;
            builder.set_route(scope)?;
            Ok::<_, protocol::BudgetExceeded>(builder.freeze())
        })();
        match routed {
            Ok(routed) => request = routed,
            Err(_) => {
                terminal.error(SamplingError::BudgetExceeded { bytes: 0 });
                return;
            }
        }
    }
    if cancel.is_cancelled() {
        terminal.error(SamplingError::Cancelled);
        return;
    }

    let mut redactor = ErrorRedactor::from_config_for_request(&config);
    terminal.trace.stage("auth");
    let mut headers = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            terminal.error(SamplingError::Cancelled);
            return;
        }
        resolved = crate::headers::resolve_request_headers_in_dir(
            &config.headers,
            config.header_values,
            config.command_cwd.as_deref(),
        ) => resolved,
    };
    terminal.trace.authenticated();
    redactor.add_resolved_headers(&headers);
    let mut format = RequestCacheFormat::new(cache_limit.format());
    let mut retry_wait: Option<RetryWaitState> = None;
    let mut refreshed_commands_on_401 = false;
    let mut emit_retry_started = false;
    let mut attempt: u32 = 0;
    while attempt <= MAX_RETRIES {
        if emit_retry_started {
            emit_retry_started = false;
            retry_wait.take();
            if cancel.is_cancelled() {
                terminal.error(SamplingError::Cancelled);
                return;
            }
            let _ = event_tx.send(SamplingEvent::RetryAttemptStarted {
                request_id: request_id.clone(),
                attempt,
            });
        }
        // No provider error or retry text crosses the event boundary raw.
        let outcome = do_attempt(
            &config,
            &client,
            &request_id,
            &request,
            &headers,
            &cancel,
            &event_tx,
            &mut format,
            &mut terminal.trace,
        )
        .await;
        match outcome {
            AttemptOutcome::Success(response) => {
                if let Some(counter) = &terminal.trace.context.successful_attempt {
                    counter.store(terminal.trace.attempt, std::sync::atomic::Ordering::Release);
                }
                if let Some(history) = format.history.take() {
                    if let Some(summaries) = &terminal.trace.context.summary_history {
                        summaries.commit(history, terminal.trace.attempt, &terminal.trace.id);
                    } else {
                        history.commit();
                    }
                }
                if format.accepted_directly && format.current != format.initial {
                    cache_limit.confirm(format.current);
                }
                if let Some(wire) = request.prompt_cache_options {
                    let cache_mode = if !wire.enabled {
                        "disabled"
                    } else if config.api_backend == ApiBackend::Messages {
                        match format.sent {
                            MessagesCacheFormat::Disabled => "disabled",
                            MessagesCacheFormat::Full | MessagesCacheFormat::Basic => "explicit",
                        }
                    } else {
                        match wire.openai_breakpoints.map(|options| options.mode) {
                            Some(protocol::PromptCacheMode::Explicit) => "explicit",
                            _ => "implicit",
                        }
                    };
                    tracing::info!(target: "tandrio::prompt_cache", kind = "request_policy",
                        request_id = terminal.trace.id.as_str(), session_id = terminal.trace.session(), turn_id = terminal.trace.context.turn_id.as_deref(), cache_mode,
                        cache_key_expected = wire.enabled && wire.send_prompt_cache_key);
                }
                terminal.complete(response);
                return;
            }
            AttemptOutcome::Cancelled => {
                terminal.error(SamplingError::Cancelled);
                return;
            }
            AttemptOutcome::Fatal(
                SamplingError::Auth {
                    status: 401 | 403, ..
                }
                | SamplingError::Api {
                    status: 401 | 403, ..
                },
            ) if !refreshed_commands_on_401 && !headers.command_keys.is_empty() => {
                refreshed_commands_on_401 = true;
                terminal.trace.retry("refresh_auth");
                terminal.trace.stage("auth");
                crate::headers::invalidate_header_command_keys(&headers.command_keys);
                headers = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        terminal.error(SamplingError::Cancelled);
                        return;
                    }
                    resolved = crate::headers::resolve_request_headers_in_dir(
                        &config.headers,
                        config.header_values,
                        config.command_cwd.as_deref(),
                    ) => resolved,
                };
                terminal.trace.authenticated();
                redactor.add_resolved_headers(&headers);
                continue;
            }
            AttemptOutcome::Fatal(error) => {
                terminal.error(redactor.error(error));
                return;
            }
            AttemptOutcome::Retry {
                reason,
                retry_after_ms,
                final_error,
            } => {
                let final_error = redactor.error(final_error);
                if reason == RetryReasonKind::StreamInterrupted && attempt < MAX_RETRIES {
                    terminal.trace.interrupted(true);
                }
                if attempt == MAX_RETRIES {
                    terminal.error(final_error);
                    return;
                }
                let delay = Duration::from_millis(backoff_ms(attempt, retry_after_ms));
                let state = retry_wait.insert(RetryWaitState {
                    delay,
                    started_at: tokio::time::Instant::now(),
                });
                let scheduled_attempt = attempt + 1;
                terminal.trace.stage("backoff");
                request_event!(terminal.trace, INFO, "request_retry",
                    retry_number = scheduled_attempt, status = terminal.trace.status,
                    max_retries = MAX_RETRIES,
                    delay_ms = state.delay.as_millis() as u64,
                    reason = ?reason,
                    label = reason.display_label(),
                    "scheduling request retry"
                );
                let _ = event_tx.send(SamplingEvent::Retrying {
                    request_id: request_id.clone(),
                    attempt: scheduled_attempt,
                    max_retries: MAX_RETRIES,
                    delay: state.delay,
                    reason,
                });
                let deadline = state.started_at + state.delay;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        terminal.error(SamplingError::Cancelled);
                        return;
                    }
                    _ = tokio::time::sleep_until(deadline) => {}
                }
                attempt += 1;
                emit_retry_started = true;
            }
        }
    }
}

// Keep the original block layout throughout the logical request. A later
// request whose endpoint limit is already Disabled skips marker encoding.
struct RequestCacheFormat {
    initial: MessagesCacheFormat,
    current: MessagesCacheFormat,
    sent: MessagesCacheFormat,
    accepted_directly: bool,
    prefix_checked: bool,
    history: Option<protocol::HistoryObservation>,
}

impl RequestCacheFormat {
    fn new(initial: MessagesCacheFormat) -> Self {
        Self {
            initial,
            current: initial,
            sent: MessagesCacheFormat::Disabled,
            accepted_directly: false,
            prefix_checked: false,
            history: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn do_attempt(
    config: &SamplerConfig,
    client: &SamplingHttpClient,
    request_id: &str,
    request: &RequestPayload,
    headers: &ResolvedRequestHeaders,
    cancel: &CancellationToken,
    event_tx: &crate::delivery::SamplingSink,
    format: &mut RequestCacheFormat,
    trace: &mut RequestTrace,
) -> AttemptOutcome {
    let url = match endpoint_url(
        &config.base_url,
        config.api_backend.path(),
        &config.query_params,
    ) {
        Ok(url) => url,
        Err(message) => return AttemptOutcome::Fatal(SamplingError::Config { message }),
    };
    let budget = event_tx.budget();
    let allow_messages_cache =
        config.prompt_cache.enabled && format.initial != MessagesCacheFormat::Disabled;
    trace.stage("encode");
    let (body, encode_charges, images) = if crate::image_prepare::request_has_images(request) {
        match encode_body_off_runtime(
            cancel,
            config.api_backend,
            request.clone(),
            config.max_completion_tokens,
            config.include_stream_options,
            allow_messages_cache,
            budget.clone(),
        )
        .await
        {
            Ok(body) => body,
            Err(outcome) => return *outcome,
        }
    } else {
        match encode_body(
            config.api_backend,
            request,
            config.max_completion_tokens,
            config.include_stream_options,
            allow_messages_cache,
            budget.clone(),
        ) {
            Ok(body) => body,
            Err(error) => return AttemptOutcome::Fatal(error),
        }
    };
    trace.encoded(images);
    let (response, redirected, sent) = match send_encoded(
        config, client, &url, request, trace, headers, cancel, format, body,
    )
    .await
    {
        Ok(response) => response,
        Err(outcome) => return *outcome,
    };
    drop(encode_charges);

    format.accepted_directly = !redirected;
    format.sent = sent;
    let _ = event_tx.send(SamplingEvent::StreamStarted {
        request_id: request_id.to_string(),
    });
    let mut session = StreamSession::for_request(
        StreamKind::from_backend(config.api_backend),
        config.provider_scope.clone(),
        request,
    );
    let mut parser = SseParser::default();
    let mut stream = response.bytes_stream();
    let mut parser_budget: Option<ContentReservation> = None;
    let mut retained_budget: Option<ContentReservation> = None;
    let mut charged_retained_bytes: usize = 0;

    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return AttemptOutcome::Cancelled,
            next = stream.next() => next,
        };
        match chunk {
            None => break,
            Some(Err(e)) => {
                let message = e.to_string();
                if session.saw_output() {
                    return AttemptOutcome::Fatal(SamplingError::Transport { message });
                }
                return AttemptOutcome::Retry {
                    reason: RetryReasonKind::StreamInterrupted,
                    retry_after_ms: None,
                    final_error: SamplingError::Transport { message },
                };
            }
            Some(Ok(bytes)) => {
                let pending_parser_bytes = parser.buffered_bytes().saturating_add(bytes.len());
                if let Err(bytes) = crate::one_shot::sync_parser_budget_raw(
                    budget.as_ref(),
                    &mut parser_budget,
                    pending_parser_bytes,
                ) {
                    return AttemptOutcome::Fatal(SamplingError::BudgetExceeded { bytes });
                }
                let events = match parser.push(&bytes) {
                    Ok(events) => events,
                    Err(error) => return AttemptOutcome::Fatal(map_sse_error(error)),
                };
                let batch_bytes: usize = events
                    .iter()
                    .map(|ev| ev.event.len().saturating_add(ev.raw_data.len()))
                    .sum();
                let _batch_held =
                    match crate::one_shot::reserve_sse_copy_raw(budget.as_ref(), batch_bytes) {
                        Ok(held) => held,
                        Err(bytes) => {
                            return AttemptOutcome::Fatal(SamplingError::BudgetExceeded { bytes })
                        }
                    };
                if let Err(bytes) = crate::one_shot::sync_parser_budget_raw(
                    budget.as_ref(),
                    &mut parser_budget,
                    parser.buffered_bytes(),
                ) {
                    return AttemptOutcome::Fatal(SamplingError::BudgetExceeded { bytes });
                }
                for ev in events {
                    if let Err(error) = apply_sse(&mut session, &ev, request_id, event_tx, trace) {
                        return AttemptOutcome::Fatal(error);
                    }
                    if let Err(bytes) = crate::one_shot::charge_retained_session_raw(
                        budget.as_ref(),
                        &mut retained_budget,
                        &mut charged_retained_bytes,
                        session.retained_bytes(),
                    ) {
                        return AttemptOutcome::Fatal(SamplingError::BudgetExceeded { bytes });
                    }
                    if session.is_finished() {
                        return finish_session(session);
                    }
                }
            }
        }
    }

    match parser.finish() {
        Ok(Some(ev)) => {
            let _held = match crate::one_shot::reserve_sse_copy_raw(
                budget.as_ref(),
                ev.event.len().saturating_add(ev.raw_data.len()),
            ) {
                Ok(held) => held,
                Err(bytes) => {
                    return AttemptOutcome::Fatal(SamplingError::BudgetExceeded { bytes })
                }
            };
            drop(parser_budget.take());
            if let Err(error) = apply_sse(&mut session, &ev, request_id, event_tx, trace) {
                return AttemptOutcome::Fatal(error);
            }
            if let Err(bytes) = crate::one_shot::charge_retained_session_raw(
                budget.as_ref(),
                &mut retained_budget,
                &mut charged_retained_bytes,
                session.retained_bytes(),
            ) {
                return AttemptOutcome::Fatal(SamplingError::BudgetExceeded { bytes });
            }
        }
        Ok(None) => drop(parser_budget.take()),
        Err(error) => return AttemptOutcome::Fatal(map_sse_error(error)),
    }

    if session.is_finished() {
        return finish_session(session);
    }
    let message = session.incomplete_message().to_string();
    if session.saw_output() {
        AttemptOutcome::Fatal(SamplingError::Transport { message })
    } else {
        AttemptOutcome::Retry {
            reason: RetryReasonKind::StreamInterrupted,
            retry_after_ms: None,
            final_error: SamplingError::Transport { message },
        }
    }
}

// A matching 400 retries the same encoded payload, changing only cache
// metadata. The caller retains its encode reservations through the stream.
#[allow(clippy::too_many_arguments)]
async fn send_encoded(
    config: &SamplerConfig,
    client: &SamplingHttpClient,
    url: &str,
    request: &RequestPayload,
    trace: &mut RequestTrace,
    headers: &ResolvedRequestHeaders,
    cancel: &CancellationToken,
    format: &mut RequestCacheFormat,
    mut body: serde_json::Value,
) -> Result<(reqwest::Response, bool, MessagesCacheFormat), Box<AttemptOutcome>> {
    loop {
        let sent = if config.api_backend == ApiBackend::Messages {
            format.current.apply(&mut body)
        } else {
            MessagesCacheFormat::Disabled
        };
        let builder = client.post(url).json(&body);
        let builder = match apply_auth(builder, config.auth_scheme, config.api_key.as_deref()) {
            Ok(builder) => builder,
            Err(message) => {
                return Err(Box::new(AttemptOutcome::Fatal(SamplingError::Config {
                    message,
                })))
            }
        };
        let builder = match apply_headers(builder, &headers.pairs) {
            Ok(builder) => builder,
            Err(message) => {
                return Err(Box::new(AttemptOutcome::Fatal(SamplingError::Config {
                    message,
                })))
            }
        };

        let mut http = match builder.build() {
            Ok(http) => http,
            Err(error) => {
                return Err(Box::new(AttemptOutcome::Fatal(SamplingError::Config {
                    message: error.to_string(),
                })))
            }
        };
        let mut cache_identified = body.get("prompt_cache_key").is_some();
        if config.prompt_cache.enabled {
            if let (Some(name), Some(id)) = (
                config.prompt_cache.session_header.as_deref(),
                request
                    .prompt_cache_session_id
                    .as_deref()
                    .and_then(protocol::normalize_prompt_cache_key),
            ) {
                let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
                    return Err(Box::new(AttemptOutcome::Fatal(SamplingError::Config {
                        message: "invalid prompt cache session header".into(),
                    })));
                };
                // HTTP can add its routing and framing headers after this map is built.
                if !matches!(
                    name.as_str(),
                    "host"
                        | "content-length"
                        | "transfer-encoding"
                        | "connection"
                        | "te"
                        | "trailer"
                        | "upgrade"
                        | "expect"
                        | "proxy-connection"
                        | "accept"
                        | "accept-encoding"
                        | "proxy-authorization"
                ) {
                    http.headers_mut().entry(name).or_insert_with(|| {
                        cache_identified = true;
                        reqwest::header::HeaderValue::from_str(&id)
                            .expect("normalized printable ASCII session id")
                    });
                }
            }
        }
        let auth_same_origin = crate::client::auth_requires_same_origin_redirect(
            config.auth_scheme,
            config.api_key.as_deref(),
        );
        let has_sensitive_headers = (headers.requires_same_origin_redirect() || auth_same_origin)
            && !headers.has_dynamic_values;
        let same_origin_only =
            cache_identified || headers.requires_same_origin_redirect() || auth_same_origin;
        if same_origin_only && !client.tracks_redirects() {
            return Err(Box::new(AttemptOutcome::Fatal(SamplingError::Config {
                message: untracked_redirect_client_message(
                    cache_identified,
                    headers.has_dynamic_values,
                    has_sensitive_headers,
                )
                .into(),
            })));
        }
        // Compatibility retries rewrite cache markers on the same logical request.
        if !format.prefix_checked && !cancel.is_cancelled() {
            format.prefix_checked = true;
            let backend = config.api_backend;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(event) = request.prefix_diagnostic(backend, &body, sent as u8) {
                    macro_rules! prefix_event {
                        ($level:ident, $kind:literal) => {
                            tracing::$level!(target: "tandrio::prompt_cache", kind = $kind,
                                request_id = trace.id.as_str(), session_id = trace.session(),
                                turn_id = trace.context.turn_id.as_deref(), model = trace.model.as_str(),
                                provider = trace.provider.as_str(), backend = backend.as_str(),
                                request_kind = trace.context.request_kind, epoch = event.epoch,
                                previous_epoch = event.previous_epoch, reason = event.reset_reason,
                                changed = event.changed, changed_sections = event.changed_sections,
                                previous_bytes = event.previous_bytes, current_bytes = event.current_bytes,
                                previous_tool_count = event.previous_tool_count, current_tool_count = event.current_tool_count)
                        };
                    }
                    if event.reset_reason.is_some() {
                        prefix_event!(debug, "prefix_epoch_reset");
                    } else {
                        prefix_event!(warn, "prefix_drift");
                    }
                }
            }));
        }
        let encoded_bytes = http
            .body()
            .and_then(|body| body.as_bytes())
            .map(<[u8]>::len);
        let (response, redirect) = tokio::select! {
            _ = cancel.cancelled() => return Err(Box::new(AttemptOutcome::Cancelled)),
            res = async {
                trace.sending();
                execute_tracked(client, http, RedirectScope::for_request(same_origin_only)).await
            } => match res {
                Ok(r) => r,
                Err(e) => {
                    let message = e.to_string();
                    return Err(Box::new(AttemptOutcome::Retry {
                        reason: RetryReasonKind::NetworkError,
                        retry_after_ms: None,
                        final_error: SamplingError::Transport { message },
                    }));
                }
            },
        };

        let status = response.status().as_u16();
        trace.headers(status);
        if redirect == RedirectOutcome::Blocked {
            return Err(Box::new(AttemptOutcome::Fatal(blocked_redirect_error(
                status,
                cache_identified,
                headers.has_dynamic_values,
                has_sensitive_headers,
            ))));
        }
        let redirected = redirect == RedirectOutcome::Followed;
        if status == 200 {
            // A retry after an interrupted HTTP 200 has the same logical ID.
            // Compare each accepted encoding to the previous completed main.
            format.history = None;
            if tracing::enabled!(target: "tandrio::prompt_cache", tracing::Level::INFO) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    format.history = request.prepare_history_prefix(
                        config.api_backend,
                        &body,
                        trace.context.request_kind,
                        encoded_bytes,
                    );
                    let Some(history) = &format.history else {
                        return;
                    };
                    if trace.context.summary_history.is_some() {
                        tracing::info!(target: "tandrio::prompt_cache", kind = "summary_encoding",
                            request_id = trace.id.as_str(), attempt = trace.attempt,
                            reasoning_wire_blocks = history.encoded_reasoning_blocks());
                    }
                    if let Some((previous_request_id, previous_attempt, d)) = trace
                        .context
                        .summary_history
                        .as_ref()
                        .and_then(|s| s.compare(history))
                    {
                        tracing::info!(target: "tandrio::prompt_cache", kind = "summary_prefix",
                            request_id = trace.id.as_str(), session_id = trace.session(),
                            request_kind = trace.context.request_kind, previous_request_kind = "compaction",
                            attempt = trace.attempt, previous_attempt, previous_request_id = previous_request_id.as_str(),
                            previous_items = d.previous_items, current_items = d.current_items,
                            matched_items = d.matched_items, matched_json_bytes = d.matched_json_bytes,
                            comparison_truncated = d.comparison_truncated, same_route = d.same_route,
                            same_epoch = d.same_epoch, same_system = d.same_system, same_tools = d.same_tools,
                            same_cache_key = d.same_cache_key, same_tool_choice = d.same_tool_choice,
                            same_output_limit = d.same_output_limit);
                    }
                    if history.skipped() {
                        tracing::info!(target: "tandrio::prompt_cache", kind = "history_prefix",
                            request_id = trace.id.as_str(), session_id = trace.session(),
                            request_kind = trace.context.request_kind, attempt = trace.attempt,
                            comparison_truncated = true, encoded_bytes);
                    } else if let Some(event) = history.diagnostic() {
                        tracing::info!(target: "tandrio::prompt_cache", kind = "history_prefix",
                            attempt = trace.attempt,
                            request_id = trace.id.as_str(), session_id = trace.session(),
                            request_kind = trace.context.request_kind,
                            previous_main_items = event.previous_items, current_items = event.current_items,
                            matched_items = event.matched_items, matched_json_bytes = event.matched_json_bytes,
                            comparison_truncated = event.comparison_truncated,
                            same_route = event.same_route, same_epoch = event.same_epoch,
                            same_system = event.same_system, same_tools = event.same_tools,
                            same_cache_key = event.same_cache_key, same_tool_choice = event.same_tool_choice,
                            same_output_limit = event.same_output_limit);
                    }
                }));
            }
            return Ok((response, redirected, sent));
        }
        let retry_after_ms_header = header_text(response.headers(), "retry-after-ms");
        let retry_after = header_text(response.headers(), reqwest::header::RETRY_AFTER.as_str());
        let should_retry = header_bool(response.headers(), "x-should-retry");
        let body_deadline = tokio::time::Instant::now() + STREAM_ERROR_BODY_GRACE;
        let body = match crate::one_shot::read_error_body_bounded_raw(
            response,
            crate::one_shot::MAX_DIAGNOSTIC_ERROR_BODY_BYTES,
            body_deadline,
            cancel,
            false,
        )
        .await
        {
            Ok(body) => body,
            Err(crate::one_shot::ErrorBodyAbort::Cancelled) => {
                return Err(Box::new(AttemptOutcome::Cancelled));
            }
            Err(crate::one_shot::ErrorBodyAbort::Timeout) => String::new(),
        };
        if !redirected {
            if let Some(next) = next_cache_format(sent, status, &body) {
                request_event!(
                    trace,
                    WARN,
                    "provider_fallback",
                    status,
                    reason = "cache_control",
                    ?sent,
                    ?next,
                    "provider rejected Messages cache controls"
                );
                format.current = next;
                continue;
            }
        }
        let normalized = normalize_provider_error(&body);
        let hint_message = normalized.classification(&body);
        let error_code = &normalized.code;
        let context_overflow = is_context_overflow_hint(hint_message, error_code.as_deref());
        let class = classify_with_retry_hint(
            status,
            hint_message,
            error_code.as_deref(),
            retry_after_ms_header.as_deref(),
            retry_after.as_deref(),
            should_retry,
        );
        // Classify the full error fields, then redact before the display cap at
        // the request's event boundary. These values never leave the attempt.
        let diagnostic = diagnostic_provider_body(
            &body,
            normalized.message.as_deref(),
            error_code.as_deref(),
            hint_message,
        );
        let error = || {
            let error = to_error(class, status, &diagnostic, error_code.clone(), should_retry);
            if context_overflow && !error.is_context_overflow_hint() {
                SamplingError::ContextOverflow(Box::new(error))
            } else {
                error
            }
        };
        let reason = classify_http_retry_reason(status, hint_message, error_code.as_deref());
        return Err(Box::new(match class {
            RetryClass::FatalAuth
            | RetryClass::FatalHttp
            | RetryClass::RetryDelayRejected { .. } => AttemptOutcome::Fatal(error()),
            RetryClass::RetryRateLimit { retry_after_ms } => AttemptOutcome::Retry {
                reason,
                retry_after_ms: Some(retry_after_ms),
                final_error: error(),
            },
            RetryClass::RetryTransient => AttemptOutcome::Retry {
                reason,
                retry_after_ms: None,
                final_error: error(),
            },
        }));
    }
}

pub(crate) fn finish_session(session: StreamSession) -> AttemptOutcome {
    let fault = session.fault().cloned();
    let saw_output = session.saw_output();
    if let Some(fault) = fault {
        return outcome_for_stream_fault(&fault, saw_output);
    }
    let response = match session.into_response() {
        Ok(response) => response,
        Err(error) => {
            if let SamplingError::Protocol { kind, bytes, limit } = &error {
                tracing::warn!(kind, bytes, limit, "protocol limit exceeded");
            }
            return AttemptOutcome::Fatal(error);
        }
    };
    // Length stays Completed so the shell can keep the text and fail the whole
    // tool batch. A context-window stop stays fatal even when tool fragments exist.
    if response.stop_reason == Some(StopReason::ModelContextWindowExceeded) {
        return AttemptOutcome::Fatal(SamplingError::ContextWindowExceeded);
    }
    AttemptOutcome::Success(response)
}

fn is_provider_refusal(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("content_filter")
        || lower.contains("stop_reason: refusal")
        || lower.contains("finish_reason: refusal")
        || lower.contains("stop_reason: sensitive")
        || lower.contains("incomplete: refusal")
        || lower.contains("incomplete: content_filter")
}

fn outcome_for_stream_fault(fault: &StreamFault, saw_output: bool) -> AttemptOutcome {
    let normalized = normalize_provider_error(&fault.body);
    let hint = normalized.classification(&fault.body);
    if is_provider_refusal(hint)
        || normalized
            .code
            .as_deref()
            .is_some_and(|code| code.eq_ignore_ascii_case("content_filter"))
    {
        return AttemptOutcome::Fatal(SamplingError::ProviderRefusal {
            message: hint.to_owned(),
        });
    }
    let message = if hint.trim().is_empty() {
        diagnostic_provider_body(
            &fault.body,
            normalized.message.as_deref(),
            normalized.code.as_deref(),
            hint,
        )
    } else {
        hint.to_owned()
    };
    let class = if fault.fatal {
        RetryClass::FatalHttp
    } else {
        classify_stream_payload(hint, normalized.code.as_deref())
    };
    let should_retry = match class {
        RetryClass::FatalAuth | RetryClass::FatalHttp | RetryClass::RetryDelayRejected { .. } => {
            Some(false)
        }
        RetryClass::RetryRateLimit { .. } | RetryClass::RetryTransient => None,
    };
    let reason = classify_stream_retry_reason(class, hint, normalized.code.as_deref());
    let error = SamplingError::Stream {
        message,
        error_code: normalized.code.clone(),
        should_retry,
    };
    match class {
        RetryClass::FatalAuth | RetryClass::FatalHttp | RetryClass::RetryDelayRejected { .. } => {
            AttemptOutcome::Fatal(error)
        }
        RetryClass::RetryRateLimit { retry_after_ms } if !saw_output => AttemptOutcome::Retry {
            reason,
            retry_after_ms: Some(retry_after_ms),
            final_error: error,
        },
        RetryClass::RetryTransient if !saw_output => AttemptOutcome::Retry {
            reason,
            retry_after_ms: None,
            final_error: error,
        },
        RetryClass::RetryRateLimit { .. } | RetryClass::RetryTransient => {
            AttemptOutcome::Fatal(error)
        }
    }
}

pub(crate) fn map_sse_error(error: SseParseError) -> SamplingError {
    match error {
        SseParseError::InvalidUtf8 => SamplingError::Transport {
            message: error.to_string(),
        },
        SseParseError::EventTooLarge { bytes, limit } => {
            tracing::warn!(bytes, limit, "sse event too large");
            SamplingError::Protocol {
                kind: "sse_event",
                bytes,
                limit,
            }
        }
    }
}

fn apply_sse(
    session: &mut StreamSession,
    ev: &ParsedSseEvent,
    request_id: &str,
    event_tx: &crate::delivery::SamplingSink,
    trace: &mut RequestTrace,
) -> Result<(), SamplingError> {
    let _parsed = match event_tx.reserve_copy(ev.raw_data.len()) {
        Ok(held) => held,
        Err(bytes) => return Err(SamplingError::BudgetExceeded { bytes }),
    };
    let deltas = session.apply(ev)?;
    trace.saw_output = session.saw_output();
    for delta in deltas {
        trace.delta(&delta);
        match delta {
            Delta::Text(text) => {
                let _ = event_tx.send(SamplingEvent::TextDelta {
                    request_id: request_id.to_string(),
                    text,
                });
            }
            Delta::ThinkingStarted => {
                let _ = event_tx.send(SamplingEvent::ReasoningStarted {
                    request_id: request_id.to_string(),
                });
            }
            Delta::Thinking(text) => {
                let _ = event_tx.send(SamplingEvent::ReasoningDelta {
                    request_id: request_id.to_string(),
                    text,
                });
            }
            Delta::ThinkingFinished { duration_ms } => {
                let _ = event_tx.send(SamplingEvent::ReasoningFinished {
                    request_id: request_id.to_string(),
                    duration_ms,
                });
            }
            Delta::Tool {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let _ = event_tx.send(SamplingEvent::ToolCallDelta {
                    request_id: request_id.to_string(),
                    tool_index: index,
                    id,
                    name,
                    arguments_delta,
                });
            }
            Delta::ToolDone { index, call } => {
                let _ = event_tx.send(SamplingEvent::ToolCallReady {
                    request_id: request_id.to_string(),
                    tool_index: index,
                    call,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio_util::sync::CancellationToken;

    use protocol::{ApiBackend, AuthScheme};

    use super::{
        finish_session, merge_discovered_windows, select_blocking, AttemptOutcome, StreamSession,
    };

    fn merge(current: &mut SamplerConfig, discovered: &SamplerConfig) -> bool {
        merge_discovered_windows(
            current,
            discovered.generation,
            discovered.api_backend,
            &discovered.provider_scope.provider_id,
            &discovered.model,
            discovered.context_window,
            discovered.max_completion_tokens,
            discovered.parallel_tool_calls,
        )
    }
    use crate::config::{
        derive_provider_scope, SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        DEFAULT_MAX_COMPLETION_TOKENS,
    };
    use crate::retry::{classify_stream_payload, RetryClass};
    use crate::stream::{ParsedSseEvent, StreamKind};
    use crate::SamplingError;

    #[test]
    fn messages_pause_is_distinct_only_when_the_request_requires_it() {
        use protocol::{ConversationRequest, ProviderScope, RequestBuilder, StopReason};
        for preserve in [false, true] {
            for (reason, expected) in [
                (
                    "pause_turn",
                    if preserve {
                        StopReason::PauseTurn
                    } else {
                        StopReason::Stop
                    },
                ),
                ("end_turn", StopReason::Stop),
                ("stop_sequence", StopReason::Stop),
                ("max_tokens", StopReason::MaxTokens),
            ] {
                let scope = ProviderScope::new(ApiBackend::Messages, "test", "model");
                let mut request = RequestBuilder::adopt(
                    ConversationRequest::new(scope.clone(), vec![], vec![]),
                    None,
                )
                .unwrap();
                if preserve {
                    request.preserve_pause_turn();
                }
                let mut s =
                    StreamSession::for_request(StreamKind::Messages, scope, &request.freeze());
                for (event, value) in [
                    (
                        "content_block_start",
                        serde_json::json!({"index":0,"content_block":{"type":"text","text":""}}),
                    ),
                    (
                        "content_block_delta",
                        serde_json::json!({"index":0,"delta":{"type":"text_delta","text":"long draft ".repeat(100)}}),
                    ),
                    ("content_block_stop", serde_json::json!({"index":0})),
                    (
                        "message_delta",
                        serde_json::json!({"delta":{"stop_reason":reason}}),
                    ),
                    ("message_stop", serde_json::json!({"type":"message_stop"})),
                ] {
                    s.apply(&ParsedSseEvent {
                        event: event.into(),
                        raw_data: value.to_string(),
                    })
                    .unwrap();
                }
                let response = s.into_response().unwrap();
                assert_eq!(response.stop_reason, Some(expected));
                assert_eq!(response.answer_text(), "long draft ".repeat(100));
            }
        }
    }

    #[test]
    fn clean_stream_terminators_do_not_fabricate_a_provider_stop_reason() {
        for (api, events, terminal) in [
            (
                ApiBackend::ChatCompletions,
                vec![(
                    "",
                    r#"{"choices":[{"delta":{"content":"answer"},"finish_reason":null}]}"#,
                )],
                ("", "[DONE]"),
            ),
            (
                ApiBackend::Messages,
                vec![
                    (
                        "content_block_start",
                        r#"{"index":0,"content_block":{"type":"text","text":""}}"#,
                    ),
                    (
                        "content_block_delta",
                        r#"{"index":0,"delta":{"type":"text_delta","text":"answer"}}"#,
                    ),
                    ("content_block_stop", r#"{"index":0}"#),
                ],
                ("message_stop", r#"{"type":"message_stop"}"#),
            ),
        ] {
            let apply = |s: &mut StreamSession, (event, raw_data): (&str, &str)| {
                s.apply(&ParsedSseEvent {
                    event: event.into(),
                    raw_data: raw_data.into(),
                })
                .unwrap();
            };
            for ended in [false, true] {
                let scope = protocol::ProviderScope::new(api, "test", "model");
                let mut s = StreamSession::new(StreamKind::from_backend(api), scope);
                for pair in &events {
                    apply(&mut s, *pair);
                }
                if ended {
                    apply(&mut s, terminal);
                }
                assert_eq!(s.is_finished(), ended, "{api:?}");
                let r = s.into_response().unwrap();
                assert_eq!(r.answer_text(), "answer");
                assert_eq!(r.stop_reason, None, "{api:?}");
            }
        }
    }

    fn stream_error_outcome(backend: ApiBackend, raw_data: &str) -> AttemptOutcome {
        stream_error_outcome_with_event(backend, "error", raw_data)
    }

    fn stream_error_outcome_with_event(
        backend: ApiBackend,
        event_name: &str,
        raw_data: &str,
    ) -> AttemptOutcome {
        let scope = derive_provider_scope(backend, None, "model", "https://example.invalid/v1")
            .expect("test provider scope");
        let mut session = StreamSession::new(StreamKind::from_backend(backend), scope);
        let event = ParsedSseEvent {
            event: event_name.into(),
            raw_data: raw_data.into(),
        };
        assert!(session.apply(&event).expect("valid event").is_empty());
        assert!(session.is_finished());
        assert!(!session.saw_output());
        assert!(!session.fault().expect("provider fault").fatal);
        finish_session(session)
    }

    fn assert_fatal_auth_stream(case: &'static str, outcome: AttemptOutcome) {
        match outcome {
            AttemptOutcome::Fatal(SamplingError::Stream {
                message,
                error_code,
                should_retry,
            }) => {
                assert_eq!(
                    error_code.as_deref(),
                    Some("authentication_error"),
                    "{case}"
                );
                assert_eq!(should_retry, Some(false), "{case}");
                assert_eq!(
                    classify_stream_payload(&message, error_code.as_deref()),
                    RetryClass::FatalAuth,
                    "{case}"
                );
            }
            _ => panic!("{case}: expected fatal authentication stream error"),
        }
    }

    #[test]
    fn null_provider_code_stream_matches_missing_code_auth_outcome() {
        for (backend, missing_case, null_case) in [
            (
                ApiBackend::ChatCompletions,
                "chat missing code",
                "chat null code",
            ),
            (
                ApiBackend::Responses,
                "responses missing code",
                "responses null code",
            ),
            (
                ApiBackend::Messages,
                "messages missing code",
                "messages null code",
            ),
        ] {
            let missing =
                r#"{"type":"error","error":{"type":"authentication_error","message":"rejected"}}"#;
            let null = r#"{"type":"error","error":{"code":null,"type":"authentication_error","message":"rejected"}}"#;
            assert_fatal_auth_stream(missing_case, stream_error_outcome(backend, missing));
            assert_fatal_auth_stream(null_case, stream_error_outcome(backend, null));
        }
    }

    #[test]
    fn null_provider_code_response_failed_is_fatal_auth() {
        let body = r#"{"type":"response.failed","response":{"error":{"code":null,"type":"authentication_error","message":"rejected"}}}"#;
        assert_fatal_auth_stream(
            "response.failed null code",
            stream_error_outcome_with_event(ApiBackend::Responses, "response.failed", body),
        );
    }

    #[test]
    fn provider_stream_valid_code_takes_priority_over_type() {
        let body = r#"{"type":"error","error":{"code":"server_error","type":"authentication_error","message":"rejected"}}"#;
        match stream_error_outcome(ApiBackend::Messages, body) {
            AttemptOutcome::Retry {
                retry_after_ms,
                final_error:
                    SamplingError::Stream {
                        message,
                        error_code,
                        should_retry,
                    },
                ..
            } => {
                assert_eq!(retry_after_ms, None);
                assert_eq!(error_code.as_deref(), Some("server_error"));
                assert_eq!(should_retry, None);
                assert_eq!(
                    classify_stream_payload(&message, error_code.as_deref()),
                    RetryClass::RetryTransient
                );
            }
            _ => panic!("expected transient stream retry"),
        }
    }

    #[test]
    fn provider_stream_generic_error_type_is_not_a_code() {
        let body = r#"{"type":"error","error":{"type":"error","message":"rejected"}}"#;
        match stream_error_outcome(ApiBackend::Messages, body) {
            AttemptOutcome::Retry {
                retry_after_ms,
                final_error:
                    SamplingError::Stream {
                        message,
                        error_code,
                        should_retry,
                    },
                ..
            } => {
                assert_eq!(retry_after_ms, None);
                assert_eq!(error_code, None);
                assert_eq!(should_retry, None);
                assert_eq!(
                    classify_stream_payload(&message, None),
                    RetryClass::RetryTransient
                );
            }
            _ => panic!("expected transient stream retry without a code"),
        }
    }

    pub(super) fn scoped(url: &str, generation: u64, context_window: u64) -> SamplerConfig {
        let model = "shared-model";
        SamplerConfig {
            base_url: url.into(),
            api_key: None,
            model: model.into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window,
            context_window_overridden: false,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: true,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            generation,
            provider_scope: derive_provider_scope(ApiBackend::ChatCompletions, None, model, url)
                .unwrap(),
        }
    }

    struct GuardedDirectory {
        authority: crate::SamplingAuthority,
        state: std::sync::Mutex<(SamplerConfig, crate::DirectorySeed)>,
        begins: std::sync::atomic::AtomicUsize,
        refreshes: std::sync::atomic::AtomicUsize,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl crate::SamplingAccess for GuardedDirectory {
        fn owner(&self) -> crate::SamplingOwner {
            self.authority.owner()
        }

        fn begin_turn(
            &self,
            scope: &protocol::ProviderScope,
        ) -> Result<crate::SamplingPermit, crate::SamplingAccessError> {
            self.begins.fetch_add(1, Ordering::SeqCst);
            let (config, seed) = &*self.state.lock().unwrap();
            let mut config = config.clone();
            config.model = scope.model.clone();
            config.provider_scope = scope.clone();
            self.authority
                .issue_for_endpoint(seed.auth_generation, config)
        }

        fn is_current(&self, permit: &crate::SamplingPermit) -> bool {
            let (config, seed) = &*self.state.lock().unwrap();
            permit.auth_generation() == seed.auth_generation
                && permit.snapshot.config.headers == config.headers
        }

        fn directory_seed(&self, _: &protocol::ProviderScope) -> Option<crate::DirectorySeed> {
            Some(self.state.lock().unwrap().1.clone())
        }

        fn refresh_directory<'a>(
            &'a self,
            permit: &'a crate::SamplingPermit,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<crate::DiscoveredModel>, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                if self.refreshes.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.entered.notify_one();
                    self.release.notified().await;
                    return Ok(Vec::new());
                }
                Ok(vec![crate::DiscoveredModel {
                    id: permit.scope().model.clone(),
                    context_window: Some(16_000),
                    max_completion_tokens: None,
                    card: crate::WindowCard {
                        runtime: Some(16_000),
                        ..Default::default()
                    },
                }])
            })
        }
    }

    fn guarded_directory() -> (crate::SamplerHandle, Arc<GuardedDirectory>) {
        let mut public = scoped(
            "https://example.invalid/v1",
            0,
            crate::DEFAULT_CONTEXT_WINDOW,
        );
        public.provider_scope.provider_id = "configured-provider".into();
        public.auth_scheme = AuthScheme::None;
        public.header_values = crate::HeaderValues::Literal;
        public.model_discovery = false;
        let seed = crate::DirectorySeed {
            auth_generation: 1,
            observed_at: tokio::time::Instant::now(),
            cards: [(
                public.model.clone(),
                crate::WindowCard {
                    catalog: Some(32_000),
                    ..Default::default()
                },
            )]
            .into(),
            refresh_allowed: true,
        };
        let source = Arc::new(GuardedDirectory {
            authority: crate::SamplingAuthority::new(),
            state: std::sync::Mutex::new((public.clone(), seed)),
            begins: Default::default(),
            refreshes: Default::default(),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        (
            crate::SamplerHandle::spawn_with_access(public, source.clone()),
            source,
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_explicit_preview_tracks_target_auth_and_rejects_rotation() {
        let (handle, source) = guarded_directory();
        let route = "configured-provider";
        let mut target = handle.current_endpoint();
        target.model = "other".into();
        target.context_window_overridden = true;
        target.context_window = 64_000;
        let preview = handle.preview_windows(route, &target);
        assert_eq!(preview.auth_generation, Some(1));
        assert_eq!(preview.windows.known(), Some(64_000));
        source.state.lock().unwrap().1.auth_generation = 2;
        assert!(matches!(
            handle.try_update_prepared_route(target.clone(), route, preview),
            Err(crate::EndpointUpdateFailure::StalePreview)
        ));
        assert_ne!(handle.current_endpoint().model, target.model);
        let fresh = handle.preview_windows(route, &target);
        handle
            .try_update_prepared_route(target, route, fresh)
            .unwrap();
        assert_eq!(handle.current_endpoint().model, "other");
        assert_eq!(handle.active_windows().known(), Some(64_000));
        assert_eq!(handle.active_auth_generation(), Some(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_empty_route_commits_explicit_preview_with_existing_provider_source() {
        let (handle, _) = guarded_directory();
        let original = handle.current_endpoint();
        let source = super::lock_runtime(&handle.runtime).active_source.unwrap();
        let mut target = original.clone();
        target.model = "other".into();
        target.context_window_overridden = true;
        target.context_window = 64_000;

        for (endpoint, expected) in [(target, 64_000), (original, 32_000)] {
            let preview = handle.preview_windows("", &endpoint);
            assert_eq!(preview.source, Some(source));
            assert_eq!(preview.windows.known(), Some(expected));
            handle
                .try_update_prepared_route(endpoint, "", preview)
                .unwrap();
            assert_eq!(
                super::lock_runtime(&handle.runtime).active_source,
                Some(source)
            );
            assert_eq!(handle.active_windows().known(), Some(expected));
            assert_eq!(
                handle.begin_turn().unwrap().scope().provider_id,
                "configured-provider"
            );
        }
    }

    #[tokio::test]
    async fn guarded_recheck_preserves_quota_when_private_headers_change_before_success() {
        let (handle, source) = guarded_directory();
        handle.enable_primary_recheck();
        let permit = handle.begin_turn().unwrap();
        let attempt = handle.bind_guarded_attempt(&permit).await.unwrap();
        super::lock_runtime(&handle.runtime).book.merge(
            attempt.source,
            &attempt.scope.model,
            crate::WindowCard {
                lazy: true,
                ..Default::default()
            },
            tokio::time::Instant::now(),
        );

        source
            .state
            .lock()
            .unwrap()
            .0
            .headers
            .push(("x-example".into(), "rotated".into()));
        handle.note_primary_success(&attempt);
        // Drain the success command without switching the actor to the new permit.
        handle.bind_guarded_attempt(&permit).await.unwrap();
        assert_eq!(
            super::lock_runtime(&handle.runtime)
                .book
                .recheck_state(attempt.source, &attempt.scope.model),
            (false, false)
        );
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 0);

        source.state.lock().unwrap().0.headers.clear();
        handle.note_primary_success(&attempt);
        tokio::time::timeout(Duration::from_secs(2), source.entered.notified())
            .await
            .unwrap();
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 1);
        source.release.notify_one();
    }

    #[tokio::test]
    async fn guarded_private_headers_bind_directory_seed_without_sharing_runtime_windows() {
        let (handle, source) = guarded_directory();
        let public_source = super::lock_runtime(&handle.runtime).active_source.unwrap();
        source
            .state
            .lock()
            .unwrap()
            .0
            .headers
            .push(("x-example".into(), "one".into()));
        let permit = handle.begin_turn().unwrap();
        let attempt = handle.bind_guarded_attempt(&permit).await.unwrap();
        assert_eq!(handle.active_windows().known(), Some(32_000));
        assert_eq!(attempt.known(), Some(32_000));
        assert_ne!(attempt.source, public_source);
        assert!(handle.current_endpoint().headers.is_empty());
        {
            let mut rt = super::lock_runtime(&handle.runtime);
            assert_eq!(rt.active_source, Some(attempt.source));
            rt.book.merge(
                attempt.source,
                &attempt.scope.model,
                crate::WindowCard {
                    runtime: Some(16_000),
                    ..Default::default()
                },
                tokio::time::Instant::now(),
            );
        }
        assert_eq!(
            handle.bind_guarded_attempt(&permit).await.unwrap().known(),
            Some(16_000)
        );
        source.state.lock().unwrap().0.headers[0].1 = "two".into();
        let next = handle.begin_turn().unwrap();
        let rebound = handle.bind_guarded_attempt(&next).await.unwrap();
        assert_ne!(rebound.source, attempt.source);
        assert_eq!(rebound.known(), Some(32_000));
        // Old turns retain their own snapshot but cannot republish it.
        let old = handle.bind_guarded_attempt(&permit).await.unwrap();
        assert_eq!(old.known(), Some(16_000));
        assert_eq!(handle.active_windows().known(), Some(32_000));
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn guarded_resolution_does_not_reuse_a_batch_after_private_headers_change() {
        let (handle, source) = guarded_directory();
        let access = handle.access.as_ref().unwrap();
        let client = crate::client::sampling_client();
        let first = handle.begin_turn().unwrap();
        let (_, _, first_windows) = access.resolve_config(first.snapshot.clone(), &client).await;
        assert_eq!(first_windows.0, Some(32_000));

        {
            let mut state = source.state.lock().unwrap();
            state.0.headers.push(("x-example".into(), "new".into()));
            state.1.cards.get_mut(&first.scope().model).unwrap().catalog = Some(48_000);
        }
        let second = handle.begin_turn().unwrap();
        assert_eq!(first.auth_generation(), second.auth_generation());
        let (_, _, second_windows) = access
            .resolve_config(second.snapshot.clone(), &client)
            .await;
        assert_eq!(second_windows.0, Some(48_000));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_dynamic_headers_resolve_once_per_actor_endpoint_generation() {
        let (handle, source) = guarded_directory();
        let mut public = source.state.lock().unwrap().0.clone();
        {
            let mut state = source.state.lock().unwrap();
            state.0.header_values = crate::HeaderValues::Config;
            state
                .0
                .headers
                .push(("X-Dyn".into(), "$TEST_HEADER".into()));
        }
        let set_catalog = |model: &str, tokens| {
            let mut state = source.state.lock().unwrap();
            state.1.cards.get_mut(model).unwrap().catalog = Some(tokens);
        };
        let first = handle.begin_turn().unwrap();
        let access = handle.access.as_ref().unwrap();
        let client = crate::client::sampling_client();
        let (_, _, windows) = access.resolve_config(first.snapshot.clone(), &client).await;
        assert_eq!(windows.0, Some(32_000));

        // The authority always issues generation zero. Exercise both the regular
        // acquisition and a discovery using the original turn's bound snapshot.
        for (generation, bound, expected) in
            [(1, None, 48_000), (2, Some(first.snapshot.clone()), 64_000)]
        {
            set_catalog(&public.model, expected);
            handle
                .update_endpoint_for_route(
                    handle.current_endpoint(),
                    &public.provider_scope.provider_id,
                )
                .unwrap();
            let attempt = handle.bind_guarded_attempt(&first).await.unwrap();
            assert_eq!(attempt.generation, generation);
            public.generation = generation;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            super::spawn_model_discovery(
                super::ProbeKey {
                    source: attempt.source,
                    generation,
                    model: public.model.clone(),
                    auth: attempt.auth,
                },
                public.clone(),
                client.clone(),
                tx,
                Some(access.clone()),
                bound,
            );
            let Some(super::SamplerCommand::DiscoveryFinished {
                discovered_windows, ..
            }) = rx.recv().await
            else {
                panic!("expected a regular discovery result");
            };
            assert_eq!(discovered_windows.0, Some(expected));

            // A new turn in this actor generation must share that exact batch.
            set_catalog(&public.model, 96_000);
            let next = handle.begin_turn().unwrap();
            assert_eq!(next.snapshot.config.generation, 0);
            assert_eq!(next.auth_generation(), first.auth_generation());
            let (_, _, cached) = access.resolve_config(next.snapshot.clone(), &client).await;
            assert_eq!(cached.0, Some(expected));
        }
    }

    #[tokio::test]
    async fn guarded_rotation_keeps_first_success_while_regular_discovery_is_pending() {
        let (handle, source) = guarded_directory();
        handle.enable_primary_recheck();
        let old = handle.begin_turn().unwrap();
        let first = handle.bind_guarded_attempt(&old).await.unwrap();
        handle.note_primary_success(&first);
        // A second bind is an actor barrier. Generation one already used its opportunity.
        handle.bind_guarded_attempt(&old).await.unwrap();
        assert_eq!(
            super::lock_runtime(&handle.runtime)
                .book
                .recheck_state(first.source, &first.scope.model),
            (true, false)
        );

        {
            let mut state = source.state.lock().unwrap();
            state.1.auth_generation = 2;
            state.1.cards.clear();
        }
        let mut windows = handle.model_windows();
        let new = handle.begin_turn().unwrap();
        let second = handle.bind_guarded_attempt(&new).await.unwrap();
        assert_eq!(second.known(), None);
        assert_ne!(first.source, second.source);
        tokio::time::timeout(Duration::from_secs(2), source.entered.notified())
            .await
            .unwrap();
        handle.note_primary_success(&second);
        handle.note_primary_success(&first);
        handle.bind_guarded_attempt(&new).await.unwrap();
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 1);
        source.release.notify_one();
        tokio::time::timeout(
            Duration::from_secs(2),
            windows.wait_for(|w| w.known() == Some(16_000)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 2);
        assert_eq!(handle.active_auth_generation(), Some(2));
        assert_eq!(second.known(), None);
        assert_eq!(
            handle.bind_guarded_attempt(&new).await.unwrap().known(),
            Some(16_000)
        );
    }

    #[tokio::test]
    async fn guarded_ttl_refresh_binds_permit_and_keeps_success_on_original_source() {
        let (handle, source) = guarded_directory();
        handle.enable_primary_recheck();
        let old = handle.begin_turn().unwrap();
        let first = handle.bind_guarded_attempt(&old).await.unwrap();
        assert_eq!(first.known(), Some(32_000));

        // Expire the card between binds, leaving the actor's last selection intact.
        let expired = tokio::time::Instant::now() - crate::windows::TTL;
        {
            let mut state = source.state.lock().unwrap();
            state.1.observed_at = expired;
            let mut rt = super::lock_runtime(&handle.runtime);
            rt.book = Default::default();
            rt.book.merge_seed(first.source, &state.1.cards, expired);
        }
        let attempt = handle.bind_guarded_attempt(&old).await.unwrap();
        assert_eq!(attempt.known(), None);
        tokio::time::timeout(Duration::from_secs(2), source.entered.notified())
            .await
            .unwrap();
        assert_eq!(source.begins.load(Ordering::SeqCst), 1);
        handle.note_primary_success(&attempt);
        handle.bind_guarded_attempt(&old).await.unwrap();

        // Model a regular completion that found a different private source
        // while the success was pending, without changing the auth generation.
        source
            .state
            .lock()
            .unwrap()
            .0
            .headers
            .push(("x-example".into(), "new".into()));
        let new = handle.begin_turn().unwrap();
        assert_eq!(old.auth_generation(), new.auth_generation());
        handle
            .cmd_tx
            .send(super::SamplerCommand::DiscoveryFinished {
                key: super::ProbeKey {
                    source: attempt.source,
                    generation: attempt.generation,
                    model: attempt.scope.model.clone(),
                    auth: attempt.auth,
                },
                backend: new.scope().backend,
                provider_id: new.scope().provider_id.clone(),
                discovered: new.snapshot.config.clone(),
                batch: None,
                discovered_windows: (None, None),
                permit: Some(new.clone_for_revalidation()),
            })
            .unwrap();
        let next = handle.bind_guarded_attempt(&new).await.unwrap();
        assert_ne!(next.source, attempt.source);
        assert_eq!(
            super::lock_runtime(&handle.runtime)
                .book
                .recheck_state(next.source, &next.scope.model),
            (false, false)
        );
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 1);
        source.release.notify_one();

        let mut windows = handle.model_windows();
        handle.note_primary_success(&next);
        tokio::time::timeout(
            Duration::from_secs(2),
            windows.wait_for(|w| w.known() == Some(16_000)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn deferred_guarded_refresh_does_not_reacquire_rotated_headers() {
        let (handle, source) = guarded_directory();
        let permit = handle.begin_turn().unwrap();
        let attempt = handle.bind_guarded_attempt(&permit).await.unwrap();
        let running = super::ProbeKey {
            source: attempt.source,
            generation: attempt.generation,
            model: attempt.scope.model.clone(),
            auth: attempt.auth,
        };
        let mut config = permit.snapshot.config.clone();
        config.generation += 1;
        let next = super::ProbeKey {
            generation: config.generation,
            ..running.clone()
        };
        let mut queue = super::RegularQueue::default();
        queue.enqueue(running.clone(), None).unwrap();
        assert!(queue
            .enqueue(next.clone(), Some(&permit.snapshot))
            .is_none());
        assert!(queue.enqueue(next, None).is_none());

        {
            let mut state = source.state.lock().unwrap();
            state.0.headers.push(("x-example".into(), "new".into()));
            state.1.cards.clear();
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        super::schedule_pending(
            &mut Default::default(),
            queue.finish(&running),
            running.source,
            &config,
            running.auth,
            &crate::client::sampling_client(),
            &tx,
            handle.access.clone(),
        );
        let result = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap();
        assert!(matches!(
            result,
            Some(super::SamplerCommand::DiscoveryFinished { permit: None, .. })
        ));
        assert_eq!(source.begins.load(Ordering::SeqCst), 1);
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn latest_regular_target_wins() {
        let k = |generation| super::ProbeKey {
            source: super::SourceId(1),
            generation,
            model: "B".into(),
            auth: None,
        };
        let mut q = super::RegularQueue::default();
        assert!(q.enqueue(k(1), None).is_some());
        for g in [1, 2, 3, 3] {
            assert!(q.enqueue(k(g), None).is_none());
        }
        assert_eq!(q.finish(&k(1)).unwrap().key, k(3));
    }

    #[tokio::test]
    async fn discovery_generation_mismatch_drops_windows() {
        let mut current = scoped("https://b.example/v1", 2, 50_000);
        current.accepts_images = true;
        let stale = scoped("https://b.example/v1", 1, 111_000);
        let merged = merge(&mut current, &stale);
        assert_eq!(
            current.context_window, 50_000,
            "stale generation must leave context_window unchanged"
        );
        assert!(!merged);
        assert!(current.accepts_images);

        let mut current = scoped("https://b.example/v1", 2, 50_000);
        let other = scoped("https://a.example/v1", 2, 111_000);
        assert_ne!(
            current.provider_scope.provider_id,
            other.provider_scope.provider_id
        );
        assert!(current.provider_scope.provider_id.starts_with("endpoint-"));
        assert!(other.provider_scope.provider_id.starts_with("endpoint-"));
        let merged = merge(&mut current, &other);
        assert_eq!(
            current.context_window, 50_000,
            "other endpoint fingerprint must leave context_window unchanged"
        );
        assert!(!merged);

        let mut current = scoped("https://b.example/v1", 2, 50_000);
        current.context_window = 64_000;
        current.context_window_overridden = true;
        current.accepts_images = false;
        let mut matched = scoped("https://b.example/v1", 2, 222_000);
        matched.max_completion_tokens = 333;
        matched.accepts_images = true;
        assert!(merge(&mut current, &matched));
        assert_eq!(current.context_window, 64_000);
        assert_eq!(current.max_completion_tokens, 333);
        assert!(!current.accepts_images);

        let mut current = scoped("https://b.example/v1", 2, 50_000);
        let mut other_backend = scoped("https://b.example/v1", 2, 111_000);
        other_backend.api_backend = ApiBackend::Messages;
        other_backend.provider_scope.provider_id = current.provider_scope.provider_id.clone();
        let merged = merge(&mut current, &other_backend);
        assert_eq!(current.context_window, 50_000);
        assert!(!merged);

        // Stale DiscoveryFinished batch carrying sibling B=32000 must drop the entire batch.
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        let mut initial = scoped("https://b.example/v1", 2, crate::DEFAULT_CONTEXT_WINDOW);
        initial.model_discovery = false;
        let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&initial))));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows, _) = watch::channel(super::ModelWindows::new(
            None,
            initial.max_completion_tokens,
        ));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            initial.clone(),
            None,
            None,
        ));
        let (ack, rx_ack) = crate::handle::async_update_ack();
        commands
            .send(SamplerCommand::UpdateModel {
                model: "A".into(),
                context_window: None,
                max_completion_tokens: None,
                endpoint: endpoint.clone(),
                ack,
            })
            .unwrap();
        rx_ack.await.unwrap().unwrap();
        let source = super::lock_runtime(&runtime)
            .active_source
            .expect("active source");
        let mut cards = std::collections::BTreeMap::new();
        cards.insert(
            "A".into(),
            crate::WindowCard {
                catalog: Some(64_000),
                ..Default::default()
            },
        );
        cards.insert(
            "B".into(),
            crate::WindowCard {
                catalog: Some(32_000),
                ..Default::default()
            },
        );
        let mut stale_cfg = initial.clone();
        stale_cfg.generation = 2; // current generation is 3 after UpdateModel("A")
        stale_cfg.model = "A".into();
        commands
            .send(SamplerCommand::DiscoveryFinished {
                key: super::ProbeKey {
                    source,
                    generation: 2,
                    model: "A".into(),
                    auth: None,
                },
                backend: stale_cfg.api_backend,
                provider_id: stale_cfg.provider_scope.provider_id.clone(),
                discovered: stale_cfg,
                batch: Some((
                    Arc::new(crate::models::DiscoveryBatch {
                        cards,
                        active: crate::models::ModelCapabilities {
                            context_window: Some(64_000),
                            ..Default::default()
                        },
                    }),
                    tokio::time::Instant::now(),
                )),
                discovered_windows: (Some(64_000), None),
                permit: None,
            })
            .unwrap();
        let (ack, rx_ack) = crate::handle::async_update_ack();
        commands
            .send(SamplerCommand::UpdateModel {
                model: "B".into(),
                context_window: None,
                max_completion_tokens: None,
                endpoint: endpoint.clone(),
                ack,
            })
            .unwrap();
        rx_ack.await.unwrap().unwrap();
        assert_eq!(
            super::lock_runtime(&runtime)
                .active_windows(tokio::time::Instant::now())
                .known(),
            None
        );
        let _ = commands.send(SamplerCommand::Stop);
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
    }

    #[tokio::test]
    async fn exhausted_generation_cannot_accept_update_that_reuses_discovery_identity() {
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        let mut old = scoped("https://example.invalid/v1", u64::MAX, 50_000);
        old.model_discovery = false;
        let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&old))));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: old.context_window,
            max_completion_tokens: old.max_completion_tokens,
            auto_compact_threshold_percent: old.auto_compact_threshold_percent,
            parallel_tool_calls: old.parallel_tool_calls,
            ..SamplerRuntimeConfig::default()
        }));
        let (windows, _) =
            watch::channel(super::ModelWindows::new(None, old.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            old.clone(),
            None,
            None,
        ));
        let observation = tokio::time::timeout(Duration::from_secs(3), async {
            let mut replacement = EndpointUpdate::from_config(&old);
            replacement.context_window = 60_000;
            let (ack, rx) = crate::handle::async_update_ack();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: replacement,
                    scope: None,
                    route_name: None,
                    endpoint: endpoint.clone(),
                    ack,
                })
                .ok()?;
            let result = rx.await.ok()?;
            let after_update = runtime.lock().unwrap().context_window;
            let endpoint_unchanged =
                *endpoint.lock().unwrap().as_ref() == EndpointUpdate::from_config(&old);
            Some((
                result,
                after_update,
                runtime.lock().unwrap().context_window,
                endpoint_unchanged,
            ))
        })
        .await;
        let _ = commands.send(SamplerCommand::Stop);
        let joined = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        if joined.is_err() {
            task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        }
        assert!(
            matches!(joined, Ok(Ok(()))),
            "sampler actor did not stop cleanly"
        );
        let Some((result, after_update, after_stale, endpoint_unchanged)) =
            observation.ok().flatten()
        else {
            panic!("sampler boundary test did not complete");
        };
        assert!(
            result.is_err() || (after_update == 60_000 && after_stale == 60_000),
            "an accepted update reused an old discovery identity"
        );
        assert!(
            matches!(result, Err(ref error) if error == "sampler endpoint generation exhausted"),
            "generation exhaustion was not rejected"
        );
        assert_eq!(
            after_update,
            crate::DEFAULT_CONTEXT_WINDOW,
            "rejected update changed the runtime"
        );
        assert!(endpoint_unchanged, "rejected update changed the endpoint");
    }

    #[tokio::test]
    async fn final_generation_accepts_once_and_ignores_previous_discovery() {
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        let mut old = scoped("https://example.invalid/v1", u64::MAX - 1, 50_000);
        old.model_discovery = false;
        let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&old))));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: old.context_window,
            max_completion_tokens: old.max_completion_tokens,
            auto_compact_threshold_percent: old.auto_compact_threshold_percent,
            parallel_tool_calls: old.parallel_tool_calls,
            ..SamplerRuntimeConfig::default()
        }));
        let (windows, _) =
            watch::channel(super::ModelWindows::new(None, old.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            old.clone(),
            None,
            None,
        ));
        let source = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(src) = super::lock_runtime(&runtime).active_source {
                    break src;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::task::yield_now().await;
            }
        };
        let completion = |config: SamplerConfig, window: u64| {
            let mut cards = std::collections::BTreeMap::new();
            cards.insert(
                config.model.clone(),
                crate::WindowCard {
                    catalog: Some(window),
                    ..Default::default()
                },
            );
            SamplerCommand::DiscoveryFinished {
                key: super::ProbeKey {
                    source,
                    generation: config.generation,
                    model: config.model.clone(),
                    auth: None,
                },
                backend: config.api_backend,
                provider_id: config.provider_scope.provider_id.clone(),
                discovered: config,
                batch: Some((
                    Arc::new(crate::models::DiscoveryBatch {
                        cards,
                        active: crate::models::ModelCapabilities {
                            context_window: Some(window),
                            ..Default::default()
                        },
                    }),
                    tokio::time::Instant::now(),
                )),
                discovered_windows: (Some(window), None),
                permit: None,
            }
        };
        let observation = tokio::time::timeout(Duration::from_secs(3), async {
            let mut replacement = EndpointUpdate::from_config(&old);
            replacement.context_window = 60_000;
            replacement.context_window_overridden = true;
            let (ack, rx) = crate::handle::async_update_ack();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: replacement.clone(),
                    scope: None,
                    route_name: None,
                    endpoint: endpoint.clone(),
                    ack,
                })
                .ok()?;
            let first = rx.await.ok()?;
            let stale = old.clone();
            commands.send(completion(stale, 42_000)).ok()?;
            let mut another = replacement.clone();
            another.context_window = 70_000;
            let (ack, rx) = crate::handle::async_update_ack();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: another,
                    scope: None,
                    route_name: None,
                    endpoint: endpoint.clone(),
                    ack,
                })
                .ok()?;
            let second = rx.await.ok()?;
            let window = runtime.lock().unwrap().context_window;
            let endpoint_matches = *endpoint.lock().unwrap().as_ref() == replacement;
            Some((first, second, window, endpoint_matches))
        })
        .await;
        let _ = commands.send(SamplerCommand::Stop);
        let joined = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        if joined.is_err() {
            task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        }
        assert!(
            matches!(joined, Ok(Ok(()))),
            "sampler actor did not stop cleanly"
        );
        let Some((first, second, window, endpoint_matches)) = observation.ok().flatten() else {
            panic!("sampler final-generation test did not complete");
        };
        assert!(first.is_ok(), "last available generation must be accepted");
        assert!(
            matches!(second, Err(ref error) if error == "sampler endpoint generation exhausted"),
            "the next generation must be rejected"
        );
        assert_eq!(
            window, 60_000,
            "stale discovery or rejected update changed the window"
        );
        assert!(endpoint_matches, "rejected update changed the endpoint");
    }

    #[tokio::test]
    async fn exhausted_guarded_generation_rejects_before_changing_scope() {
        use crate::access::{
            GuardedAccess, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
            SamplingPermit,
        };
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use protocol::ProviderScope;
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        struct NoPermit(SamplingAuthority);
        impl SamplingAccess for NoPermit {
            fn owner(&self) -> SamplingOwner {
                self.0.owner()
            }
            fn begin_turn(&self, _: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
                Err(SamplingAccessError::AuthRequired)
            }
            fn is_current(&self, _: &SamplingPermit) -> bool {
                false
            }
        }
        let mut old = scoped("https://example.invalid/v1", u64::MAX, 50_000);
        old.model_discovery = false;
        let access = Arc::new(GuardedAccess::new(
            Arc::new(NoPermit(SamplingAuthority::new())),
            old.provider_scope.clone(),
        ));
        let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&old))));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: old.context_window,
            max_completion_tokens: old.max_completion_tokens,
            auto_compact_threshold_percent: old.auto_compact_threshold_percent,
            parallel_tool_calls: old.parallel_tool_calls,
            ..SamplerRuntimeConfig::default()
        }));
        let (windows, _) =
            watch::channel(super::ModelWindows::new(None, old.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            old.clone(),
            Some(old.provider_scope.provider_id.clone()),
            Some(access.clone()),
        ));
        let mut replacement = EndpointUpdate::from_config(&old);
        replacement.model = "another-model".into();
        replacement.context_window = 60_000;
        let replacement_scope = crate::derive_provider_scope(
            replacement.api_backend,
            Some("different-provider"),
            replacement.model.clone(),
            &replacement.base_url,
        )
        .unwrap();
        let (ack, rx) = crate::handle::async_update_ack();
        let sent = commands
            .send(SamplerCommand::UpdateEndpoint {
                update: replacement,
                scope: Some(replacement_scope),
                route_name: None,
                endpoint: endpoint.clone(),
                ack,
            })
            .is_ok();
        let result = tokio::time::timeout(Duration::from_secs(3), rx).await;
        let scope_unchanged = *access.scope.lock().unwrap() == old.provider_scope;
        let endpoint_unchanged =
            *endpoint.lock().unwrap().as_ref() == EndpointUpdate::from_config(&old);
        let window = runtime.lock().unwrap().context_window;
        let _ = commands.send(SamplerCommand::Stop);
        let joined = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        if joined.is_err() {
            task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        }
        assert!(
            matches!(joined, Ok(Ok(()))),
            "sampler actor did not stop cleanly"
        );
        assert!(sent, "guarded update could not be sent");
        assert!(
            matches!(result, Ok(Ok(Err(ref error))) if error == "sampler endpoint generation exhausted"),
            "guarded generation exhaustion was not rejected"
        );
        assert!(scope_unchanged, "rejected update changed the guarded scope");
        assert!(endpoint_unchanged, "rejected update changed the endpoint");
        assert_eq!(
            window,
            crate::DEFAULT_CONTEXT_WINDOW,
            "rejected update changed the runtime"
        );
    }

    #[tokio::test]
    async fn guarded_ready_uses_endpoint_generation_for_dynamic_header_source_fingerprint() {
        use crate::access::{
            GuardedAccess, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
            SamplingPermit,
        };
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use protocol::{ConversationItem, ConversationRequest, ProviderScope, RequestBuilder};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        struct DynamicSource {
            authority: SamplingAuthority,
            cfg: SamplerConfig,
        }
        impl SamplingAccess for DynamicSource {
            fn owner(&self) -> SamplingOwner {
                self.authority.owner()
            }
            fn begin_turn(&self, _: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
                self.authority.issue(1, self.cfg.clone())
            }
            fn is_current(&self, _: &SamplingPermit) -> bool {
                true
            }
        }

        let mut initial = scoped("http://127.0.0.1:9", 1, crate::DEFAULT_CONTEXT_WINDOW);
        initial.model_discovery = false;
        initial.header_values = crate::headers::HeaderValues::Config;
        initial.headers = vec![("X-Dyn".into(), "$MISSING_TEST_ENV".into())];
        initial.provider_scope.provider_id = "dyn-provider".into();

        // Simulate a permit whose issued config.generation (0) differs from endpoint_generation (1).
        let mut permit_cfg = initial.clone();
        permit_cfg.generation = 0;

        let source = Arc::new(DynamicSource {
            authority: SamplingAuthority::new(),
            cfg: permit_cfg.clone(),
        });
        let access = Arc::new(GuardedAccess::new(source, initial.provider_scope.clone()));
        let permit = access.begin(&initial.provider_scope).unwrap();
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows, _) = watch::channel(super::ModelWindows::new(
            None,
            initial.max_completion_tokens,
        ));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            initial.clone(),
            Some("dyn-provider".into()),
            Some(access.clone()),
        ));

        let mut discovered_cfg = initial.clone();
        discovered_cfg.generation = 1; // endpoint_generation
        let mut expected_input = super::SourceKeyInput::from_config(
            "dyn-provider",
            &discovered_cfg,
            super::AuthOrigin::Guarded {
                owner_id: access.owner_id(),
                generation: 1,
                api_key: discovered_cfg.api_key.as_deref(),
            },
        );
        expected_input.endpoint_generation = 1;
        let expected_fp = super::source_fingerprint(&expected_input);

        let mut wrong_input = expected_input;
        wrong_input.endpoint_generation = 0;
        let wrong_fp = super::source_fingerprint(&wrong_input);
        assert_ne!(expected_fp, wrong_fp);

        // Pre-submit a cancelled request token so GuardedReady processes runtime update without HTTP.
        let (cancel_ack_tx, cancel_ack_rx) = crate::handle::async_update_ack();
        let mut cards = std::collections::BTreeMap::new();
        cards.insert(
            initial.model.clone(),
            crate::WindowCard {
                catalog: Some(64_000),
                ..Default::default()
            },
        );
        let batch = Arc::new(crate::models::DiscoveryBatch {
            cards,
            active: crate::models::ModelCapabilities {
                context_window: Some(64_000),
                ..Default::default()
            },
        });
        let req = RequestBuilder::adopt(
            ConversationRequest::new(
                initial.provider_scope.clone(),
                vec![ConversationItem::user("hi")],
                vec![],
            ),
            None,
        )
        .unwrap()
        .freeze();
        let est = crate::estimate_request_token_budget(&req);
        // Startup background discovery uses endpoint_generation=1 for dynamic header fingerprint.
        commands
            .send(SamplerCommand::Submit {
                request_id: "r1".into(),
                request: req.clone(),
                token_estimate: est,
                permit: Some(permit.snapshot.clone()),
                attempt: None,
            })
            .unwrap();
        let mut invalid = EndpointUpdate::from_config(&initial);
        invalid.base_url = "invalid URL".into();
        commands
            .send(SamplerCommand::UpdateEndpoint {
                update: invalid,
                scope: None,
                route_name: None,
                endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&initial)))),
                ack: cancel_ack_tx,
            })
            .unwrap();
        let _ = cancel_ack_rx.await;
        // Wait for r1's GuardedReady to run and set active_source via endpoint_generation=1.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let source_after_guarded = loop {
            let expected_id = super::lock_runtime(&runtime)
                .sources
                .intern("dyn-provider", expected_fp);
            let active = super::lock_runtime(&runtime).active_source;
            if let Some(active) = active {
                if Some(active) == expected_id {
                    break active;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "GuardedReady did not use endpoint_generation=1 for dynamic header fingerprint"
            );
            tokio::task::yield_now().await;
        };
        // Confirm DiscoveryFinished with endpoint_generation=1 hits the exact same SourceId.
        commands
            .send(SamplerCommand::DiscoveryFinished {
                key: super::ProbeKey {
                    source: source_after_guarded,
                    generation: 1,
                    model: initial.model.clone(),
                    auth: Some(1),
                },
                backend: initial.api_backend,
                provider_id: initial.provider_scope.provider_id.clone(),
                discovered: discovered_cfg,
                batch: Some((batch, tokio::time::Instant::now())),
                discovered_windows: (Some(64_000), None),
                permit: Some(permit),
            })
            .unwrap();
        let (ack, rx_ack) = crate::handle::async_update_ack();
        let mut invalid = EndpointUpdate::from_config(&initial);
        invalid.base_url = "invalid URL".into();
        commands
            .send(SamplerCommand::UpdateEndpoint {
                update: invalid,
                scope: None,
                route_name: None,
                endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&initial)))),
                ack,
            })
            .unwrap();
        let _ = rx_ack.await;
        assert_eq!(
            super::lock_runtime(&runtime).active_source,
            Some(source_after_guarded)
        );
        assert_eq!(
            super::lock_runtime(&runtime)
                .active_windows(tokio::time::Instant::now())
                .known(),
            Some(64_000)
        );
        let _ = commands.send(SamplerCommand::Stop);
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
    }

    #[tokio::test]
    async fn guarded_ready_uses_fetch_timestamp_without_extending_ttl() {
        use crate::access::{
            GuardedAccess, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
            SamplingPermit,
        };
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use protocol::{ConversationItem, ConversationRequest, ProviderScope, RequestBuilder};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        struct StaticSource {
            authority: SamplingAuthority,
            cfg: SamplerConfig,
            allow: std::sync::atomic::AtomicBool,
        }
        impl SamplingAccess for StaticSource {
            fn owner(&self) -> SamplingOwner {
                self.authority.owner()
            }
            fn begin_turn(&self, _: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
                if !self.allow.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(SamplingAccessError::AuthRequired);
                }
                self.authority.issue(1, self.cfg.clone())
            }
            fn is_current(&self, _: &SamplingPermit) -> bool {
                self.allow.load(std::sync::atomic::Ordering::SeqCst)
            }
        }

        let mut initial = scoped("http://127.0.0.1:9", 0, crate::DEFAULT_CONTEXT_WINDOW);
        initial.model_discovery = false;
        initial.provider_scope.provider_id = "ttl-provider".into();
        let source = Arc::new(StaticSource {
            authority: SamplingAuthority::new(),
            cfg: initial.clone(),
            allow: std::sync::atomic::AtomicBool::new(false),
        });
        let access = Arc::new(GuardedAccess::new(
            source.clone(),
            initial.provider_scope.clone(),
        ));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows, rx_windows) = watch::channel(super::ModelWindows::new(
            None,
            initial.max_completion_tokens,
        ));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            initial.clone(),
            Some("ttl-provider".into()),
            Some(access.clone()),
        ));
        let barrier = |commands: &mpsc::UnboundedSender<SamplerCommand>| {
            let (ack, rx_ack) = crate::handle::async_update_ack();
            let mut invalid = EndpointUpdate::from_config(&initial);
            invalid.base_url = "invalid URL".into();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: invalid,
                    scope: None,
                    route_name: None,
                    endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&initial)))),
                    ack,
                })
                .unwrap();
            rx_ack
        };
        let _ = barrier(&commands).await;
        let active_src = super::lock_runtime(&runtime).active_source.unwrap();
        source
            .allow
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let permit = access.begin(&initial.provider_scope).unwrap();
        let fetched_at = tokio::time::Instant::now();
        let mut cards = std::collections::BTreeMap::new();
        cards.insert(
            initial.model.clone(),
            crate::WindowCard {
                catalog: Some(64_000),
                ..Default::default()
            },
        );
        let batch = Arc::new(crate::models::DiscoveryBatch {
            cards,
            active: crate::models::ModelCapabilities {
                context_window: Some(64_000),
                ..Default::default()
            },
        });
        // First delivery at fetched_at establishes expiry at fetched_at + TTL.
        commands
            .send(SamplerCommand::DiscoveryFinished {
                key: super::ProbeKey {
                    source: active_src,
                    generation: 0,
                    model: initial.model.clone(),
                    auth: None,
                },
                backend: initial.api_backend,
                provider_id: initial.provider_scope.provider_id.clone(),
                discovered: initial.clone(),
                batch: Some((batch.clone(), fetched_at)),
                discovered_windows: (Some(64_000), None),
                permit: Some(permit.clone_for_revalidation()),
            })
            .unwrap();
        let _ = barrier(&commands).await;
        assert_eq!(rx_windows.borrow().known(), Some(64_000));
        let expected_expiry = fetched_at + crate::windows::TTL;
        assert_eq!(
            super::lock_runtime(&runtime).active_catalog_expires_at,
            Some(expected_expiry)
        );

        // Ensure current clock strictly exceeds fetched_at before delivering again via GuardedReady.
        while tokio::time::Instant::now() <= fetched_at {
            tokio::task::yield_now().await;
        }
        let current_src = super::lock_runtime(&runtime).active_source.unwrap();
        let req = RequestBuilder::adopt(
            ConversationRequest::new(
                initial.provider_scope.clone(),
                vec![ConversationItem::user("hi")],
                vec![],
            ),
            None,
        )
        .unwrap()
        .freeze();
        let est = crate::estimate_request_token_budget(&req);
        commands
            .send(SamplerCommand::GuardedReady {
                cache_limit: Default::default(),
                attempt: super::AttemptWindow {
                    generation: 0,
                    scope: initial.provider_scope.clone(),
                    value: None,
                    max_output: initial.max_completion_tokens,
                    auth: Some(permit.auth_generation()),
                    source: current_src,
                },
                request_id: "g2".into(),
                request: req,
                token_estimate: est,
                config: initial.clone(),
                batch: Some((batch, fetched_at)),
                discovered_windows: (Some(64_000), None),
                permit: permit.snapshot.clone(),
                endpoint_generation: 0,
            })
            .unwrap();
        let _ = barrier(&commands).await;
        {
            let rt = super::lock_runtime(&runtime);
            assert_eq!(rt.active_source, Some(current_src));
            assert_eq!(rt.active_catalog_expires_at, Some(expected_expiry));
            assert_eq!(
                rt.active_windows(expected_expiry - Duration::from_nanos(1))
                    .known(),
                Some(64_000)
            );
            assert_eq!(rt.active_windows(expected_expiry).known(), None);
        }

        let _ = commands.send(SamplerCommand::Stop);
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
    }

    #[tokio::test]
    async fn guarded_discovery_reschedules_ttl_when_source_or_override_changes_without_active_card()
    {
        use crate::access::{
            GuardedAccess, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
            SamplingPermit,
        };
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use protocol::ProviderScope;
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, watch};

        struct GatedSource {
            authority: SamplingAuthority,
            cfg: SamplerConfig,
            allow: std::sync::atomic::AtomicBool,
        }
        impl SamplingAccess for GatedSource {
            fn owner(&self) -> SamplingOwner {
                self.authority.owner()
            }
            fn begin_turn(&self, _: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
                if !self.allow.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(SamplingAccessError::AuthRequired);
                }
                self.authority.issue(1, self.cfg.clone())
            }
            fn is_current(&self, _: &SamplingPermit) -> bool {
                self.allow.load(std::sync::atomic::Ordering::SeqCst)
            }
        }

        // Initial cached config has context_window_overridden=true (no TTL timer scheduled).
        let mut cached = scoped("http://127.0.0.1:9", 0, 128_000);
        cached.model_discovery = false;
        cached.context_window_overridden = true;
        cached.provider_scope.provider_id = "resched-provider".into();

        // Real permit config flips context_window_overridden=false.
        let mut actual = cached.clone();
        actual.context_window = crate::DEFAULT_CONTEXT_WINDOW;
        actual.context_window_overridden = false;

        let source = Arc::new(GatedSource {
            authority: SamplingAuthority::new(),
            cfg: actual.clone(),
            allow: std::sync::atomic::AtomicBool::new(false),
        });
        let access = Arc::new(GuardedAccess::new(
            source.clone(),
            cached.provider_scope.clone(),
        ));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let now = tokio::time::Instant::now();
        let t0 = now
            .checked_sub(crate::windows::TTL - Duration::from_millis(80))
            .expect("monotonic clock supports TTL-80ms backdate");
        // Pre-populate target_source (auth_generation=1) in WindowBook with a cached card expiring in ~80ms.
        let target_fp = super::source_fingerprint(&super::SourceKeyInput::from_config(
            "resched-provider",
            &actual,
            super::AuthOrigin::Guarded {
                owner_id: access.owner_id(),
                generation: 1,
                api_key: actual.api_key.as_deref(),
            },
        ));
        let target_src = {
            let mut rt = super::lock_runtime(&runtime);
            let id = rt.sources.intern("resched-provider", target_fp).unwrap();
            rt.book.merge_at(
                id,
                &actual.model,
                crate::WindowCard {
                    catalog: Some(64_000),
                    ..Default::default()
                },
                t0,
            );
            id
        };
        let (windows, mut rx_windows) =
            watch::channel(super::ModelWindows::new(None, cached.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            cached.clone(),
            Some("resched-provider".into()),
            Some(access.clone()),
        ));
        let barrier = |commands: &mpsc::UnboundedSender<SamplerCommand>| {
            let (ack, rx_ack) = crate::handle::async_update_ack();
            let mut invalid = EndpointUpdate::from_config(&cached);
            invalid.base_url = "invalid URL".into();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: invalid,
                    scope: None,
                    route_name: None,
                    endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&cached)))),
                    ack,
                })
                .unwrap();
            rx_ack
        };
        let _ = barrier(&commands).await;
        let initial_src = super::lock_runtime(&runtime).active_source.unwrap();
        assert_ne!(initial_src, target_src);
        assert_eq!(rx_windows.borrow().known(), Some(128_000));
        source
            .allow
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let permit = access.begin(&cached.provider_scope).unwrap();

        // DiscoveryFinished carries batch=None, but switches source and clears context_window_overridden.
        commands
            .send(SamplerCommand::DiscoveryFinished {
                key: super::ProbeKey {
                    source: initial_src,
                    generation: 0,
                    model: cached.model.clone(),
                    auth: None,
                },
                backend: actual.api_backend,
                provider_id: actual.provider_scope.provider_id.clone(),
                discovered: actual,
                batch: None,
                discovered_windows: (None, None),
                permit: Some(permit),
            })
            .unwrap();
        let _ = barrier(&commands).await;
        assert_eq!(rx_windows.borrow().known(), Some(64_000));
        assert_eq!(
            super::lock_runtime(&runtime).active_catalog_expires_at,
            Some(t0 + crate::windows::TTL)
        );

        // Rescheduled TTL timer must fire on its own and clear windows watch without any GET.
        tokio::time::timeout(
            Duration::from_secs(2),
            rx_windows.wait_for(|w| w.known().is_none()),
        )
        .await
        .expect("rescheduled TTL timer did not expire windows watch")
        .unwrap();

        let _ = commands.send(SamplerCommand::Stop);
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
    }

    #[test]
    fn apply_runtime_after_discovery_does_not_leak_unloaded_runtime_fallback() {
        use crate::handle::SamplerRuntimeConfig;
        use std::sync::Mutex;
        use tokio::sync::watch;

        let mut cfg = scoped(
            "https://example.invalid/v1",
            0,
            crate::DEFAULT_CONTEXT_WINDOW,
        );
        let source = super::SourceId(1);
        let now = tokio::time::Instant::now();
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows_tx, windows_rx) =
            watch::channel(super::ModelWindows::new(None, cfg.max_completion_tokens));

        super::lock_runtime(&runtime).book.merge_at(
            source,
            &cfg.model,
            crate::WindowCard {
                catalog: None,
                runtime: Some(16_384),
                lazy: true,
                unloaded: true,
            },
            now,
        );

        let deadline = super::apply_runtime_after_discovery(
            &runtime,
            &windows_tx,
            source,
            &mut cfg,
            (Some(16_384), None),
            now,
        );
        assert_eq!(deadline, None);
        assert_eq!(windows_rx.borrow().known(), None);
        assert_eq!(
            super::lock_runtime(&runtime).discovered_context_window,
            None
        );
    }

    #[tokio::test]
    async fn cancelling_during_image_prepare_does_not_wait_for_it() {
        let cancel = CancellationToken::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&started);
        let cancel_for_task = cancel.clone();
        let task = tokio::spawn(async move {
            select_blocking(&cancel_for_task, move || {
                started_flag.store(true, Ordering::SeqCst);
                let _ = release_rx.recv();
                let _ = done_tx.send(());
                Ok::<(), SamplingError>(())
            })
            .await
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                let _ = release_tx.send(());
                panic!("blocking prepare did not start");
            }
            tokio::task::yield_now().await;
        }

        struct Release(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let release = Release(Some(release_tx));

        cancel.cancel();
        let started_at = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("cancel must not wait for image prepare")
            .expect("task");
        assert!(started_at.elapsed() < Duration::from_millis(500));
        assert!(matches!(
            outcome,
            Err(outcome) if matches!(*outcome, AttemptOutcome::Cancelled)
        ));
        drop(release);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocking prepare must finish after release");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_request_clamps_output_budget_to_request_max_output_tokens() {
        use crate::handle::SamplerHandle;
        use crate::SamplingEvent;
        use protocol::{ConversationItem, ConversationRequest, RequestBuilder};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let sse = "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(2)
            .mount(&server)
            .await;

        let mut cfg = scoped(&format!("{}/v1", server.uri()), 0, 32_000);
        cfg.auth_scheme = AuthScheme::None;
        cfg.model_discovery = false;
        cfg.context_window_overridden = true;
        cfg.max_completion_tokens = 4_096;
        cfg.max_completion_tokens_overridden = true;
        let scope = cfg.provider_scope.clone();
        let handle = SamplerHandle::spawn(cfg);
        let mut events = handle.subscribe();

        for (id, cap) in [("req-small", 768u32), ("req-large", 16_384u32)] {
            let mut builder = RequestBuilder::adopt(
                ConversationRequest::new(
                    scope.clone(),
                    vec![ConversationItem::user("hello")],
                    vec![],
                ),
                None,
            )
            .unwrap();
            builder.set_max_output_tokens(Some(cap));
            handle
                .submit_for_turn(id.into(), builder.freeze(), None, None)
                .unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match events.recv().await.unwrap() {
                        SamplingEvent::Completed { request_id, .. } if request_id == id => break,
                        SamplingEvent::Error {
                            request_id, error, ..
                        } if request_id == id => panic!("unexpected error for {id}: {error}"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("request must complete");
        }

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first_body: serde_json::Value = requests[0].body_json().unwrap();
        let second_body: serde_json::Value = requests[1].body_json().unwrap();
        assert_eq!(first_body["max_completion_tokens"], 768);
        assert_eq!(second_body["max_completion_tokens"], 4_096);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sampler_handle_tracks_discovered_window_provenance_separately_from_defaults() {
        use crate::config::DEFAULT_CONTEXT_WINDOW;
        use crate::handle::SamplerHandle;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mut no_discovery = scoped("https://no-discovery.invalid/v1", 0, DEFAULT_CONTEXT_WINDOW);
        no_discovery.model = "m".into();
        no_discovery.provider_scope.model = "m".into();
        no_discovery.model_discovery = false;
        no_discovery.context_window_overridden = false;
        no_discovery.max_completion_tokens = DEFAULT_MAX_COMPLETION_TOKENS;
        no_discovery.max_completion_tokens_overridden = false;
        let default_handle = SamplerHandle::spawn(no_discovery);
        assert_eq!(default_handle.discovered_windows(), (None, None));

        let server = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{
                    "id": "m",
                    "context_window": 256_000,
                    "max_output_tokens": 4_096
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut discovered_cfg = scoped(&format!("{}/v1", server.uri()), 0, DEFAULT_CONTEXT_WINDOW);
        discovered_cfg.auth_scheme = AuthScheme::None;
        discovered_cfg.model = "m".into();
        discovered_cfg.provider_scope.model = "m".into();
        discovered_cfg.model_discovery = true;
        discovered_cfg.context_window_overridden = false;
        discovered_cfg.max_completion_tokens = DEFAULT_MAX_COMPLETION_TOKENS;
        discovered_cfg.max_completion_tokens_overridden = false;
        let handle = SamplerHandle::spawn(discovered_cfg);

        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.discovered_windows() != (Some(256_000), Some(4_096)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("discovery must populate discovered_windows even when context_window == 256_000");

        let mut switched = handle.current_endpoint();
        switched.base_url = "https://other.invalid/v1".into();
        switched.model = "other-model".into();
        switched.model_discovery = false;
        switched.context_window = DEFAULT_CONTEXT_WINDOW;
        switched.context_window_overridden = false;
        switched.max_completion_tokens = DEFAULT_MAX_COMPLETION_TOKENS;
        switched.max_completion_tokens_overridden = false;
        let reset_handle = handle.clone();
        tokio::task::spawn_blocking(move || reset_handle.update_endpoint(switched))
            .await
            .unwrap()
            .expect("endpoint switch");
        assert_eq!(handle.discovered_windows(), (None, None));
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                }
            }
            if let Some(end) = header_end {
                let headers = String::from_utf8_lossy(&buf[..end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }
    }

    fn make_test_request(scope: &protocol::ProviderScope) -> protocol::ConversationRequest {
        protocol::ConversationRequest::new(
            scope.clone(),
            vec![protocol::ConversationItem::user("hello")],
            vec![],
        )
    }

    #[tokio::test]
    async fn retry_records_delay_once_classifies_503_vs_429_and_emits_attempt_started_before_response(
    ) {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        use tokio::sync::{broadcast, Notify};

        use crate::events::SamplingEvent;
        use crate::handle::SamplerHandle;
        use crate::retry::{RetryReasonKind, MAX_RETRIES};

        async fn write_http_response(
            stream: &mut tokio::net::TcpStream,
            status_line: &str,
            headers: &[(&str, &str)],
            body: &str,
        ) {
            let mut raw = format!("HTTP/1.1 {status_line}\r\n");
            for (k, v) in headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            stream.write_all(raw.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        }

        fn make_config(url: &str) -> SamplerConfig {
            let mut cfg = scoped(url, 0, 8_192);
            cfg.auth_scheme = AuthScheme::None;
            cfg.model_discovery = false;
            cfg
        }

        // 1. 429 with Retry-After: 4 and raw-body sentinel, followed by a held attempt-1 response.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let attempt_1_reached = Arc::new(Notify::new());
            let attempt_1_release = Arc::new(Notify::new());
            let reached_srv = Arc::clone(&attempt_1_reached);
            let release_srv = Arc::clone(&attempt_1_release);
            let sentinel = "SECRET_PROVIDER_SENTINEL_BODY_429";

            let server_task = tokio::spawn(async move {
                // Attempt 0 -> 429 with Retry-After: 4
                let (mut s0, _) = listener.accept().await.unwrap();
                read_http_request(&mut s0).await;
                write_http_response(
                    &mut s0,
                    "429 Too Many Requests",
                    &[("Retry-After", "4"), ("Content-Type", "application/json")],
                    &format!(r#"{{"error":{{"message":"{sentinel}"}}}}"#),
                )
                .await;

                // Attempt 1 -> notify reached, hold behind barrier, then return 200 SSE
                let (mut s1, _) = listener.accept().await.unwrap();
                read_http_request(&mut s1).await;
                let released = release_srv.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                reached_srv.notify_one();
                released.await;
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok-429\"}}]}\n\ndata: [DONE]\n\n";
                write_http_response(
                    &mut s1,
                    "200 OK",
                    &[("Content-Type", "text/event-stream")],
                    sse,
                )
                .await;
            });

            let config = make_config(&format!("http://{addr}/v1"));
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-429".into(), make_test_request(&scope));

            let retrying = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("Retrying event should arrive promptly")
                .expect("broadcast open");
            let wait_observed_at = Instant::now();
            assert_eq!(
                retrying,
                SamplingEvent::Retrying {
                    request_id: "req-429".into(),
                    attempt: 1,
                    max_retries: MAX_RETRIES,
                    delay: Duration::from_secs(4),
                    reason: RetryReasonKind::RateLimited,
                }
            );
            assert!(!format!("{retrying:?}").contains(sentinel));

            // During the 4s wait window, RetryAttemptStarted must not arrive early.
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
                "RetryAttemptStarted must not fire early during backoff"
            );

            // After ~4s, RetryAttemptStarted must arrive BEFORE the held HTTP response is released.
            let attempt_started = tokio::time::timeout(Duration::from_secs(6), rx.recv())
                .await
                .expect("RetryAttemptStarted must arrive after 4s backoff")
                .expect("broadcast open");
            assert!(
                wait_observed_at.elapsed() >= Duration::from_millis(3_500),
                "backoff sleep elapsed too quickly: {:?}",
                wait_observed_at.elapsed()
            );
            assert_eq!(
                attempt_started,
                SamplingEvent::RetryAttemptStarted {
                    request_id: "req-429".into(),
                    attempt: 1,
                }
            );
            tokio::time::timeout(Duration::from_secs(2), attempt_1_reached.notified())
                .await
                .expect("attempt 1 HTTP request should hit server");
            assert!(
                matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
                "StreamStarted must wait until held HTTP response is released"
            );

            attempt_1_release.notify_one();
            let mut rest = Vec::new();
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .expect("stream event")
                    .expect("broadcast open");
                let done = matches!(
                    ev,
                    SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
                );
                rest.push(ev);
                if done {
                    break;
                }
            }
            assert!(matches!(
                rest.last(),
                Some(SamplingEvent::Completed { response, .. }) if response.text() == "ok-429"
            ));
            server_task.await.unwrap();
        }

        // 2. 503 with Retry-After: 3 classifies as ServerError (NOT RateLimited) with 3s delay.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::spawn(async move {
                let (mut s0, _) = listener.accept().await.unwrap();
                read_http_request(&mut s0).await;
                write_http_response(
                    &mut s0,
                    "503 Service Unavailable",
                    &[("Retry-After", "3"), ("Content-Type", "text/plain")],
                    "upstream maintenance",
                )
                .await;

                let (mut s1, _) = listener.accept().await.unwrap();
                read_http_request(&mut s1).await;
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok-503\"}}]}\n\ndata: [DONE]\n\n";
                write_http_response(
                    &mut s1,
                    "200 OK",
                    &[("Content-Type", "text/event-stream")],
                    sse,
                )
                .await;
            });

            let config = make_config(&format!("http://{addr}/v1"));
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-503".into(), make_test_request(&scope));

            let retrying = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("503 Retrying event")
                .expect("broadcast open");
            assert_eq!(
                retrying,
                SamplingEvent::Retrying {
                    request_id: "req-503".into(),
                    attempt: 1,
                    max_retries: MAX_RETRIES,
                    delay: Duration::from_secs(3),
                    reason: RetryReasonKind::ServerError,
                }
            );

            let mut events = Vec::new();
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("503 completion")
                    .expect("broadcast open");
                let done = matches!(
                    ev,
                    SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
                );
                events.push(ev);
                if done {
                    break;
                }
            }
            assert_eq!(
                events.first(),
                Some(&SamplingEvent::RetryAttemptStarted {
                    request_id: "req-503".into(),
                    attempt: 1,
                })
            );
            assert!(matches!(
                events.last(),
                Some(SamplingEvent::Completed { response, .. }) if response.text() == "ok-503"
            ));
            server_task.await.unwrap();
        }

        // 3a. Exhausting MAX_RETRIES emits Retrying(1), RetryAttemptStarted(1), Retrying(2),
        //     RetryAttemptStarted(2), and final Error without a 3rd Retrying.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::spawn(async move {
                for _ in 0..=MAX_RETRIES {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    read_http_request(&mut sock).await;
                    write_http_response(
                        &mut sock,
                        "503 Service Unavailable",
                        &[("retry-after-ms", "40")],
                        "still unavailable",
                    )
                    .await;
                }
            });

            let config = make_config(&format!("http://{addr}/v1"));
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-exhaust".into(), make_test_request(&scope));

            for expected_attempt in 1..=MAX_RETRIES {
                let retrying = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .expect("retrying event")
                    .expect("broadcast open");
                assert_eq!(
                    retrying,
                    SamplingEvent::Retrying {
                        request_id: "req-exhaust".into(),
                        attempt: expected_attempt,
                        max_retries: MAX_RETRIES,
                        delay: Duration::from_millis(40),
                        reason: RetryReasonKind::ServerError,
                    }
                );
                let started = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .expect("attempt started event")
                    .expect("broadcast open");
                assert_eq!(
                    started,
                    SamplingEvent::RetryAttemptStarted {
                        request_id: "req-exhaust".into(),
                        attempt: expected_attempt,
                    }
                );
            }

            let terminal = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("terminal error event")
                .expect("broadcast open");
            assert!(
                matches!(
                    terminal,
                    SamplingEvent::Error {
                        ref request_id,
                        error: SamplingError::Api { status: 503, .. }
                    } if request_id == "req-exhaust"
                ),
                "expected final 503 error after exhausting retries, got {terminal:?}"
            );
            server_task.await.unwrap();
        }

        // 3b. Cancellation during backoff sleep emits SamplingError::Cancelled without RetryAttemptStarted.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::spawn(async move {
                let (mut s0, _) = listener.accept().await.unwrap();
                read_http_request(&mut s0).await;
                write_http_response(
                    &mut s0,
                    "429 Too Many Requests",
                    &[("Retry-After", "10")],
                    "rate limited",
                )
                .await;
            });

            let config = make_config(&format!("http://{addr}/v1"));
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-cancel-sleep".into(), make_test_request(&scope));

            let retrying = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("retrying event")
                .expect("broadcast open");
            assert!(matches!(retrying, SamplingEvent::Retrying { .. }));

            tokio::time::sleep(Duration::from_millis(20)).await;
            let cancel_started = Instant::now();
            handle.cancel("req-cancel-sleep");
            let terminal = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("cancelled event")
                .expect("broadcast open");
            assert!(
                cancel_started.elapsed() < Duration::from_secs(1),
                "cancel during backoff took too long: {:?}",
                cancel_started.elapsed()
            );
            assert_eq!(
                terminal,
                SamplingEvent::Error {
                    request_id: "req-cancel-sleep".into(),
                    error: SamplingError::Cancelled,
                }
            );
            server_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn retry_classifies_network_stream_and_transient_reasons() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        use crate::events::SamplingEvent;
        use crate::handle::SamplerHandle;
        use crate::retry::RetryReasonKind;

        // 1. Transport/connect error -> NetworkError
        {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_addr = listener.local_addr().unwrap();
            drop(listener);

            let mut config = scoped(&format!("http://{closed_addr}/v1"), 0, 8_192);
            config.auth_scheme = AuthScheme::None;
            config.model_discovery = false;
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-net".into(), make_test_request(&scope));

            let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    ev,
                    SamplingEvent::Retrying {
                        ref request_id,
                        attempt: 1,
                        reason: RetryReasonKind::NetworkError,
                        ..
                    } if request_id == "req-net"
                ),
                "expected NetworkError retry, got {ev:?}"
            );
            handle.cancel("req-net");
        }

        // 2. Non-rate-limit mid-stream fault -> StreamInterrupted
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::spawn(async move {
                let (mut s0, _) = listener.accept().await.unwrap();
                read_http_request(&mut s0).await;
                let fault = "data: {\"error\":{\"code\":\"server_error\",\"message\":\"upstream reset\"}}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{fault}",
                    fault.len()
                );
                s0.write_all(resp.as_bytes()).await.unwrap();

                let (mut s1, _) = listener.accept().await.unwrap();
                read_http_request(&mut s1).await;
                let ok = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok}",
                    ok.len()
                );
                s1.write_all(resp.as_bytes()).await.unwrap();
            });

            let mut config = scoped(&format!("http://{addr}/v1"), 0, 8_192);
            config.auth_scheme = AuthScheme::None;
            config.model_discovery = false;
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-stream".into(), make_test_request(&scope));

            let mut saw_stream_interrupted = false;
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                if matches!(
                    ev,
                    SamplingEvent::Retrying {
                        attempt: 1,
                        reason: RetryReasonKind::StreamInterrupted,
                        ..
                    }
                ) {
                    saw_stream_interrupted = true;
                }
                if matches!(ev, SamplingEvent::Completed { .. }) {
                    break;
                }
            }
            assert!(saw_stream_interrupted);
            server_task.await.unwrap();
        }

        // 3. Retryable 4xx with x-should-retry: true (no rate limit hint) -> TransientError
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::spawn(async move {
                let (mut s0, _) = listener.accept().await.unwrap();
                read_http_request(&mut s0).await;
                let resp = "HTTP/1.1 400 Bad Request\r\nx-should-retry: true\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad";
                s0.write_all(resp.as_bytes()).await.unwrap();

                let (mut s1, _) = listener.accept().await.unwrap();
                read_http_request(&mut s1).await;
                let ok = "data: {\"choices\":[{\"delta\":{\"content\":\"ok-400\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok}",
                    ok.len()
                );
                s1.write_all(resp.as_bytes()).await.unwrap();
            });

            let mut config = scoped(&format!("http://{addr}/v1"), 0, 8_192);
            config.auth_scheme = AuthScheme::None;
            config.model_discovery = false;
            let scope = config.provider_scope.clone();
            let handle = SamplerHandle::spawn(config);
            let mut rx = handle.subscribe();
            handle.submit("req-transient".into(), make_test_request(&scope));

            let mut saw_transient = false;
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                if matches!(
                    ev,
                    SamplingEvent::Retrying {
                        attempt: 1,
                        reason: RetryReasonKind::TransientError,
                        ..
                    }
                ) {
                    saw_transient = true;
                }
                if matches!(ev, SamplingEvent::Completed { .. }) {
                    break;
                }
            }
            assert!(saw_transient);
            server_task.await.unwrap();
        }
    }

    #[test]
    fn pending_cancels_evicts_oldest_when_bounded() {
        let mut cancels = super::PendingCancels::new(2);
        cancels.insert("r1".into());
        cancels.insert("r2".into());
        cancels.insert("r2".into());
        cancels.insert("r3".into());
        assert!(!cancels.remove("r1"));
        assert!(cancels.remove("r2"));
        assert!(cancels.remove("r3"));

        // Re-inserting a removed id must preserve true FIFO order and bound queue length.
        let mut fifo = super::PendingCancels::new(2);
        fifo.insert("a".into());
        assert!(fifo.remove("a"));
        fifo.insert("b".into());
        fifo.insert("a".into());
        fifo.insert("c".into());
        assert!(
            !fifo.remove("b"),
            "oldest 'b' must be evicted, not newer 'a'"
        );
        assert!(fifo.remove("a"));
        assert!(fifo.remove("c"));

        for i in 0..20 {
            let key = "reused".to_string();
            fifo.insert(key.clone());
            assert!(fifo.remove(&key));
            fifo.insert(format!("other-{i}"));
        }
        assert!(fifo.order.len() <= 4);
    }

    #[test]
    fn recheck_eligibility_distinguishes_skip_from_ineligible_and_preserves_quota() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        use protocol::ProviderScope;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        use super::{
            can_recheck_discovery, lock_runtime, maybe_try_recheck, GuardedAccess,
            RecheckEligibility, SamplerConfig, SamplerRuntimeConfig,
        };
        use crate::access::{
            DirectorySeed, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
            SamplingPermit,
        };

        struct StubAccess {
            authority: SamplingAuthority,
            current: Mutex<bool>,
            seed: Mutex<Option<DirectorySeed>>,
            cfg: Mutex<SamplerConfig>,
        }
        impl SamplingAccess for StubAccess {
            fn owner(&self) -> SamplingOwner {
                self.authority.owner()
            }
            fn begin_turn(
                &self,
                _scope: &ProviderScope,
            ) -> Result<SamplingPermit, SamplingAccessError> {
                if !*self.current.lock().unwrap() {
                    return Err(SamplingAccessError::AuthRequired);
                }
                self.authority.issue(2, self.cfg.lock().unwrap().clone())
            }
            fn is_current(&self, _permit: &SamplingPermit) -> bool {
                *self.current.lock().unwrap()
            }
            fn directory_seed(&self, _scope: &ProviderScope) -> Option<DirectorySeed> {
                self.seed.lock().unwrap().clone()
            }
        }

        let mut cfg = scoped("http://127.0.0.1:9", 0, 8_192);
        cfg.model_discovery = true;
        cfg.context_window_overridden = false;

        // Native cases.
        assert_eq!(
            can_recheck_discovery(&cfg, None, None),
            RecheckEligibility::Eligible
        );
        let mut no_discovery = cfg.clone();
        no_discovery.model_discovery = false;
        assert_eq!(
            can_recheck_discovery(&no_discovery, None, None),
            RecheckEligibility::IneligibleConsumeFirst
        );
        let mut explicit = cfg.clone();
        explicit.context_window_overridden = true;
        assert_eq!(
            can_recheck_discovery(&explicit, None, None),
            RecheckEligibility::IneligibleConsumeFirst
        );

        // Guarded cases: stale seed, revoked auth, stopped handle, and missing permit skip without consuming.
        let stub = Arc::new(StubAccess {
            authority: SamplingAuthority::new(),
            current: Mutex::new(true),
            seed: Mutex::new(Some(DirectorySeed {
                auth_generation: 1,
                observed_at: tokio::time::Instant::now(),
                cards: Default::default(),
                refresh_allowed: false,
            })),
            cfg: Mutex::new(cfg.clone()),
        });
        let access = Arc::new(GuardedAccess::new(stub.clone(), cfg.provider_scope.clone()));
        let permit = access.begin(&cfg.provider_scope).unwrap();

        assert_eq!(
            can_recheck_discovery(&cfg, Some(&access), None),
            RecheckEligibility::SkipWithoutConsume
        );
        assert_eq!(
            can_recheck_discovery(&cfg, Some(&access), Some(&permit)),
            RecheckEligibility::SkipWithoutConsume
        );

        // Same seed generation with refresh_allowed == false consumes first; true is eligible.
        *stub.seed.lock().unwrap() = Some(DirectorySeed {
            auth_generation: 2,
            observed_at: tokio::time::Instant::now(),
            cards: Default::default(),
            refresh_allowed: false,
        });
        assert_eq!(
            can_recheck_discovery(&cfg, Some(&access), Some(&permit)),
            RecheckEligibility::IneligibleConsumeFirst
        );
        *stub.seed.lock().unwrap() = Some(DirectorySeed {
            auth_generation: 2,
            observed_at: tokio::time::Instant::now(),
            cards: Default::default(),
            refresh_allowed: true,
        });
        assert_eq!(
            can_recheck_discovery(&cfg, Some(&access), Some(&permit)),
            RecheckEligibility::Eligible
        );

        // Verify maybe_try_recheck preserves first_consumed on SkipWithoutConsume (stale seed gen),
        // and sets first_consumed on IneligibleConsumeFirst (refresh_allowed == false).
        let runtime = Mutex::new(SamplerRuntimeConfig::default());
        let mut queues = HashMap::new();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let client = crate::client::sampling_client();
        let stop = CancellationToken::new();
        let mut tasks = Vec::new();
        let route = &cfg.provider_scope.provider_id;
        let fp = permit.snapshot.source_fingerprint(route, cfg.generation);
        let src = lock_runtime(&runtime).sources.intern(route, fp).unwrap();

        // 1. Stale seed generation => SkipWithoutConsume, quota untouched.
        *stub.seed.lock().unwrap() = Some(DirectorySeed {
            auth_generation: 1,
            observed_at: tokio::time::Instant::now(),
            cards: Default::default(),
            refresh_allowed: false,
        });
        maybe_try_recheck(
            true,
            &mut queues,
            &runtime,
            src,
            None,
            &cfg,
            Some(2),
            Some(2),
            &client,
            &cmd_tx,
            Some(&access),
            &stop,
            &mut tasks,
        );
        assert_eq!(
            lock_runtime(&runtime).book.recheck_state(src, &cfg.model),
            (false, false)
        );

        // 2. Revoked auth => SkipWithoutConsume, quota untouched.
        *stub.current.lock().unwrap() = false;
        assert_eq!(
            can_recheck_discovery(&cfg, Some(&access), Some(&permit)),
            RecheckEligibility::SkipWithoutConsume
        );
        *stub.current.lock().unwrap() = true;

        // 3. Stopped handle => SkipWithoutConsume, quota untouched.
        access.stop.cancel();
        assert_eq!(
            can_recheck_discovery(&cfg, Some(&access), Some(&permit)),
            RecheckEligibility::SkipWithoutConsume
        );

        // 4. Fresh handle + valid auth + matching seed with refresh_allowed == false => consumes first_consumed only.
        let access2 = Arc::new(GuardedAccess::new(stub.clone(), cfg.provider_scope.clone()));
        *stub.seed.lock().unwrap() = Some(DirectorySeed {
            auth_generation: 2,
            observed_at: tokio::time::Instant::now(),
            cards: Default::default(),
            refresh_allowed: false,
        });
        maybe_try_recheck(
            true,
            &mut queues,
            &runtime,
            src,
            None,
            &cfg,
            Some(2),
            Some(2),
            &client,
            &cmd_tx,
            Some(&access2),
            &stop,
            &mut tasks,
        );
        assert_eq!(
            lock_runtime(&runtime).book.recheck_state(src, &cfg.model),
            (true, false)
        );
        assert!(tasks.is_empty());
    }
}

#[cfg(test)]
#[path = "native_request_tests.rs"]
mod native_request_tests;
