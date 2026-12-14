use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::messages_cache::{next_cache_format, CacheLimit, MessagesCacheFormat};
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
use crate::budget::{minimum_output_tokens, resolve_output_budget, RequestTokenEstimate};
use crate::client::{
    apply_auth, apply_headers, blocked_redirect_error, endpoint_url, execute_tracked,
    untracked_redirect_client_message, RedirectOutcome, RedirectScope, SamplingHttpClient,
};
use crate::config::{derive_provider_scope, SamplerConfig};
use crate::events::{is_context_overflow_hint, SamplingError, SamplingEvent};
use crate::handle::{
    lock_endpoint, lock_runtime, publish_model_windows, spawn_model_discovery, EndpointUpdate,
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

pub async fn run(
    mut cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    event_tx: crate::delivery::SamplingSink,
    runtime: Arc<Mutex<SamplerRuntimeConfig>>,
    windows_tx: tokio::sync::watch::Sender<(u64, u32)>,
    client: SamplingHttpClient,
    guarded: Option<(Arc<GuardedAccess>, SamplerConfig)>,
) {
    let (access, mut config) = match guarded {
        Some((access, config)) => (Some(access), Some(config)),
        None => (None, None),
    };
    let mut cache_limit = CacheLimit::default();
    let mut startup_cache_switch = None;
    let mut pending_requests = VecDeque::new();
    let mut pending_bindings = Vec::new();
    let mut tokens: HashMap<String, CancellationToken> = HashMap::new();
    let mut pending_cancels = PendingCancels::new(MAX_PENDING_CANCELS);

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd.resolve_model_update() {
            SamplerCommand::UpdateModel { .. } => {
                unreachable!("model update is resolved before dispatch")
            }
            SamplerCommand::PromptCacheSwitch {
                global,
                endpoint,
                ack,
            } => {
                let mut update = lock_endpoint(&endpoint).as_ref().clone();
                if update.apply_prompt_cache_switch(global) {
                    if let Some(current) = config.as_mut() {
                        let Some(generation) = current.generation.checked_add(1) else {
                            let _ = ack.send(Err("sampler endpoint generation exhausted".into()));
                            continue;
                        };
                        current.generation = generation;
                        cache_limit = CacheLimit::default();
                        current.prompt_cache.enabled = update.prompt_cache.enabled;
                        maybe_spawn_rediscovery(current, &client, &cmd_tx, access.clone());
                    } else {
                        // Native startup still owns its first discovery and its original scope.
                        // Apply the latest gate when that configuration arrives.
                        startup_cache_switch = Some(global);
                    }
                    *lock_endpoint(&endpoint) = Arc::new(update);
                }
                let _ = ack.send(Ok(()));
            }
            SamplerCommand::BindNative(reply) => {
                if access.is_none() {
                    if let Some(config) = &config {
                        reply.send(config, cache_limit.clone(), false);
                    } else {
                        pending_bindings.push(reply);
                    }
                }
            }
            SamplerCommand::SubmitBound {
                cache_limit,
                config,
                request_id,
                request,
                token_estimate,
            } => {
                spawn_request(
                    &config,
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
            } => {
                if access.is_some() {
                    let Some(permit) = permit else {
                        let _ = event_tx.send(SamplingEvent::Error {
                            request_id,
                            error: SamplingError::Config {
                                message: "authentication required".into(),
                            },
                        });
                        continue;
                    };
                    spawn_guarded_resolution(
                        access.as_ref().expect("guarded branch").clone(),
                        permit,
                        config.as_ref().expect("guarded initial config").generation,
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
                if let Some(config) = config.as_ref() {
                    spawn_request(
                        config,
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
                } else if pending_cancels.remove(&request_id) {
                    emit_cancelled(&event_tx, request_id);
                } else {
                    pending_requests.push_back((request_id, request, token_estimate));
                }
            }
            SamplerCommand::GuardedReady {
                cache_limit,
                request_id,
                request,
                token_estimate,
                config: resolved,
                discovered_windows,
                permit,
                endpoint_generation,
            } => {
                let Some(cancel) = tokens.remove(&request_id) else {
                    continue;
                };
                if cancel.is_cancelled() {
                    emit_cancelled(&event_tx, request_id);
                    continue;
                }
                if let Some(access) = &access {
                    if access.current_snapshot(&permit) {
                        if let Some(current) = config.as_mut() {
                            if current.generation == endpoint_generation
                                && current.provider_scope == resolved.provider_scope
                            {
                                install_guarded_windows(current, &resolved);
                                sync_runtime_discovery(
                                    &runtime,
                                    &windows_tx,
                                    current,
                                    discovered_windows,
                                );
                            }
                        }
                    }
                    // Authentication keeps the configured provider name, while
                    // streamed opaque state belongs to the endpoint actually used.
                    let mut execution_config = resolved;
                    execution_config.provider_scope = permit.replay_scope.clone();
                    spawn_request(
                        &execution_config,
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
                } else if let Some(index) = pending_requests
                    .iter()
                    .position(|(pending_id, ..)| pending_id == &request_id)
                {
                    pending_requests.remove(index);
                    emit_cancelled(&event_tx, request_id);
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
                endpoint,
                ack,
            } => {
                let auto_compact = match config.as_ref() {
                    Some(current) => current.auto_compact_threshold_percent,
                    None => lock_runtime(&runtime).auto_compact_threshold_percent,
                };
                let generation = match config.as_ref() {
                    Some(current) => current.generation,
                    None => 0,
                };
                let Some(next_generation) = generation.checked_add(1) else {
                    let _ = ack.send(Err("sampler endpoint generation exhausted".to_string()));
                    continue;
                };
                let mut built =
                    match config_from_endpoint_update(&update, auto_compact, next_generation) {
                        Ok(built) => built,
                        Err(error) => {
                            let _ = ack.send(Err(error));
                            continue;
                        }
                    };
                let explicit_scope = scope.is_some();
                if let Some(scope) = scope {
                    built.provider_scope = scope;
                }
                if let Some(access) = &access {
                    let mut scope = access.scope.lock().unwrap_or_else(|p| p.into_inner());
                    // Legacy endpoint replacement changes the same configured provider.
                    if !explicit_scope {
                        built.provider_scope.provider_id = scope.provider_id.clone();
                    }
                    scope.provider_id = built.provider_scope.provider_id.clone();
                    scope.backend = built.api_backend;
                    scope.model = built.model.clone();
                    built.provider_scope = scope.clone();
                }
                cache_limit = CacheLimit::default();
                let installing_first = config.is_none();
                sync_runtime_endpoint(&runtime, &windows_tx, &built);
                if installing_first {
                    for reply in pending_bindings.drain(..) {
                        reply.send(&built, cache_limit.clone(), false);
                    }
                    flush_pending(
                        &built,
                        &cache_limit,
                        &client,
                        &mut pending_requests,
                        &mut tokens,
                        &mut pending_cancels,
                        &cmd_tx,
                        &event_tx,
                    );
                }
                maybe_spawn_rediscovery(&built, &client, &cmd_tx, access.clone());
                config = Some(built);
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
            SamplerCommand::DiscoveryFinished {
                generation,
                backend,
                provider_id,
                model,
                discovered,
                discovered_windows,
                permit,
            } => {
                if let Some(access) = &access {
                    let Some(permit) = permit.as_ref() else {
                        continue;
                    };
                    if access.validate(permit, &discovered.provider_scope).is_err()
                        || !access.source.is_current(permit)
                    {
                        continue;
                    }
                }
                if let Some(current) = config.as_mut() {
                    if access.is_some()
                        && current.generation == generation
                        && current.provider_scope == discovered.provider_scope
                    {
                        install_guarded_windows(current, &discovered);
                    }
                    if merge_discovered_windows(
                        current,
                        generation,
                        backend,
                        &provider_id,
                        &model,
                        discovered.context_window,
                        discovered.max_completion_tokens,
                        discovered.parallel_tool_calls,
                    ) {
                        sync_runtime_discovery(&runtime, &windows_tx, current, discovered_windows);
                    }
                    continue;
                }
                let mut discovered = discovered;
                if let Some(global) = startup_cache_switch.take() {
                    discovered.prompt_cache.enabled = global
                        && discovered
                            .prompt_cache_overrides
                            .prompt_cache
                            .unwrap_or(true);
                }
                sync_runtime_discovery(&runtime, &windows_tx, &discovered, discovered_windows);
                flush_pending(
                    &discovered,
                    &cache_limit,
                    &client,
                    &mut pending_requests,
                    &mut tokens,
                    &mut pending_cancels,
                    &cmd_tx,
                    &event_tx,
                );
                for reply in pending_bindings.drain(..) {
                    reply.send(&discovered, cache_limit.clone(), false);
                }
                config = Some(discovered);
            }
            SamplerCommand::Stop => {
                for token in tokens.values() {
                    token.cancel();
                }
                pending_requests.clear();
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
fn spawn_guarded_resolution(
    access: Arc<GuardedAccess>,
    permit: Arc<PermitSnapshot>,
    endpoint_generation: u64,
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
    tokens.insert(request_id.clone(), cancel.clone());
    let client = client.clone();
    let cmd_tx = cmd_tx.clone();
    let event_tx = event_tx.clone();
    let cache_limit = permit.cache_limit(endpoint_generation);
    tokio::spawn(async move {
        let resolved = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            _ = access.stop.cancelled() => None,
            resolved = access.resolve_config(permit.clone(), &client) => Some(resolved),
        };
        if let Some((config, discovered_windows)) = resolved {
            let _ = cmd_tx.send(SamplerCommand::GuardedReady {
                cache_limit,
                request_id,
                request,
                token_estimate,
                config,
                discovered_windows,
                permit,
                endpoint_generation,
            });
        } else {
            emit_cancelled(&event_tx, request_id.clone());
            let _ = cmd_tx.send(SamplerCommand::RequestFinished { request_id });
        }
    });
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

fn sync_runtime_endpoint(
    runtime: &Mutex<SamplerRuntimeConfig>,
    windows_tx: &tokio::sync::watch::Sender<(u64, u32)>,
    config: &SamplerConfig,
) {
    let mut runtime = lock_runtime(runtime);
    sync_runtime_fields(&mut runtime, config);
    runtime.discovered_context_window = None;
    runtime.discovered_max_completion_tokens = None;
    publish_model_windows(
        windows_tx,
        config.context_window,
        config.max_completion_tokens,
    );
}

fn sync_runtime_discovery(
    runtime: &Mutex<SamplerRuntimeConfig>,
    windows_tx: &tokio::sync::watch::Sender<(u64, u32)>,
    config: &SamplerConfig,
    discovered_windows: (Option<u64>, Option<u32>),
) {
    let mut runtime = lock_runtime(runtime);
    sync_runtime_fields(&mut runtime, config);
    if !config.context_window_overridden {
        if let Some(window) = discovered_windows.0.filter(|&w| w > 0) {
            runtime.discovered_context_window = Some(window);
        }
    }
    if !config.max_completion_tokens_overridden {
        if let Some(max_out) = discovered_windows.1.filter(|&m| m > 0) {
            runtime.discovered_max_completion_tokens = Some(max_out);
        }
    }
    publish_model_windows(
        windows_tx,
        config.context_window,
        config.max_completion_tokens,
    );
}

fn sync_runtime_fields(runtime: &mut SamplerRuntimeConfig, config: &SamplerConfig) {
    runtime.context_window = config.context_window;
    runtime.max_completion_tokens = config.max_completion_tokens;
    runtime.context_window_overridden = config.context_window_overridden;
    runtime.max_completion_tokens_overridden = config.max_completion_tokens_overridden;
    runtime.parallel_tool_calls = config.parallel_tool_calls;
}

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

fn maybe_spawn_rediscovery(
    config: &SamplerConfig,
    client: &SamplingHttpClient,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    access: Option<Arc<GuardedAccess>>,
) {
    if !config.model_discovery {
        return;
    }
    if config.context_window_overridden
        && config.max_completion_tokens_overridden
        && config.parallel_tool_calls_overridden
    {
        return;
    }
    spawn_model_discovery(config.clone(), client.clone(), cmd_tx.clone(), access);
}

#[allow(clippy::too_many_arguments)]
fn flush_pending(
    config: &SamplerConfig,
    cache_limit: &CacheLimit,
    client: &SamplingHttpClient,
    pending_requests: &mut VecDeque<(String, RequestPayload, RequestTokenEstimate)>,
    tokens: &mut HashMap<String, CancellationToken>,
    pending_cancels: &mut PendingCancels,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    event_tx: &crate::delivery::SamplingSink,
) {
    while let Some((request_id, request, token_estimate)) = pending_requests.pop_front() {
        spawn_request(
            config,
            cache_limit.clone(),
            client,
            request_id,
            request,
            token_estimate,
            tokens,
            pending_cancels,
            cmd_tx,
            event_tx,
        );
    }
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
    if !cancel.is_cancelled() {
        if let Some(cap) = request.max_output_tokens().filter(|&cap| cap > 0) {
            config.max_completion_tokens = config.max_completion_tokens.min(cap);
        }
        match resolve_output_budget(
            token_estimate,
            config.context_window,
            config.max_completion_tokens,
            minimum_output_tokens(config.api_backend),
        ) {
            Ok(output_tokens) => config.max_completion_tokens = output_tokens,
            Err(short) => {
                let _ = event_tx.send(SamplingEvent::Error {
                    request_id,
                    error: SamplingError::OutputBudget {
                        available: short.available,
                        minimum: short.minimum,
                        backend: config.api_backend,
                    },
                });
                return;
            }
        }
    }
    tokens.insert(request_id.clone(), cancel.clone());
    let client = client.clone();
    let event_tx = event_tx.clone();
    let cmd_tx = cmd_tx.clone();
    let finished_id = request_id.clone();
    tokio::spawn(async move {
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
        let _ = cmd_tx.send(SamplerCommand::RequestFinished {
            request_id: finished_id,
        });
    });
}

struct Terminal {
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

pub(crate) fn encode_body(
    backend: ApiBackend,
    request: &RequestPayload,
    max_completion_tokens: u32,
    include_stream_options: bool,
    allow_messages_cache: bool,
    budget: Option<std::sync::Arc<protocol::ContentBudget>>,
) -> Result<(serde_json::Value, Vec<protocol::ContentReservation>), SamplingError> {
    protocol::enter_encode_budget(budget);
    let encoded = (|| {
        let prepared = crate::image_prepare::prepare_images_owned(request).map_err(|message| {
            if message == "content budget exceeded" {
                SamplingError::BudgetExceeded { bytes: 0 }
            } else {
                SamplingError::Image { message }
            }
        })?;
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
        Ok(body) => Ok((body, charges)),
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
) -> Result<(serde_json::Value, Vec<protocol::ContentReservation>), AttemptOutcome> {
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

async fn select_blocking<T, F>(cancel: &CancellationToken, work: F) -> Result<T, AttemptOutcome>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, SamplingError> + Send + 'static,
{
    let task = tokio::task::spawn_blocking(work);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AttemptOutcome::Cancelled),
        joined = task => match joined {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(AttemptOutcome::Fatal(error)),
            Err(_) => Err(AttemptOutcome::Fatal(SamplingError::Transport {
                message: "image prepare failed".into(),
            })),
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
) -> String {
    if is_context_overflow_hint(body, code)
        && !is_context_overflow_hint(&truncate_provider_error_body(body), code)
    {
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
                let _ = event_tx.send(SamplingEvent::Error {
                    request_id,
                    error: SamplingError::BudgetExceeded { bytes: 0 },
                });
                return;
            }
        }
    }
    tracing::debug!(
        request_id = %request_id,
        model = %config.model,
        backend = config.api_backend.as_str(),
        "sample start"
    );

    let mut terminal = Terminal {
        request_id: request_id.clone(),
        event_tx: event_tx.clone(),
        sent: false,
    };

    if cancel.is_cancelled() {
        terminal.error(SamplingError::Cancelled);
        return;
    }

    let mut redactor = ErrorRedactor::from_config_for_request(&config);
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
    redactor.add_resolved_headers(&headers);
    let initial = cache_limit.format();
    let mut format = RequestCacheFormat {
        initial,
        current: initial,
        sent: MessagesCacheFormat::Disabled,
        accepted_directly: false,
    };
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
        )
        .await;
        match outcome {
            AttemptOutcome::Success(response) => {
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
                        request_id = request_id.as_str(), cache_mode,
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
                tracing::info!(
                    request_id = %request_id,
                    attempt = scheduled_attempt,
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
    let (body, encode_charges) = if crate::image_prepare::request_has_images(request) {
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
            Err(outcome) => return outcome,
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
    let (response, redirected, sent) = match send_encoded(
        config,
        client,
        &url,
        request.prompt_cache_session_id.as_deref(),
        headers,
        cancel,
        &mut format.current,
        body,
    )
    .await
    {
        Ok(response) => response,
        Err(outcome) => return outcome,
    };
    drop(encode_charges);

    format.accepted_directly = !redirected;
    format.sent = sent;
    let _ = event_tx.send(SamplingEvent::StreamStarted {
        request_id: request_id.to_string(),
    });
    let mut session = StreamSession::new(
        StreamKind::from_backend(config.api_backend),
        config.provider_scope.clone(),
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
                    if let Err(error) = apply_sse(&mut session, &ev, request_id, event_tx) {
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
            if let Err(error) = apply_sse(&mut session, &ev, request_id, event_tx) {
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
    session_id: Option<&str>,
    headers: &ResolvedRequestHeaders,
    cancel: &CancellationToken,
    format: &mut MessagesCacheFormat,
    mut body: serde_json::Value,
) -> Result<(reqwest::Response, bool, MessagesCacheFormat), AttemptOutcome> {
    loop {
        let sent = if config.api_backend == ApiBackend::Messages {
            format.apply(&mut body)
        } else {
            MessagesCacheFormat::Disabled
        };
        let builder = client.post(url).json(&body);
        let builder = match apply_auth(builder, config.auth_scheme, config.api_key.as_deref()) {
            Ok(builder) => builder,
            Err(message) => return Err(AttemptOutcome::Fatal(SamplingError::Config { message })),
        };
        let builder = match apply_headers(builder, &headers.pairs) {
            Ok(builder) => builder,
            Err(message) => return Err(AttemptOutcome::Fatal(SamplingError::Config { message })),
        };

        let mut http = match builder.build() {
            Ok(http) => http,
            Err(error) => {
                return Err(AttemptOutcome::Fatal(SamplingError::Config {
                    message: error.to_string(),
                }))
            }
        };
        let mut cache_identified = body.get("prompt_cache_key").is_some();
        if config.prompt_cache.enabled {
            if let (Some(name), Some(id)) = (
                config.prompt_cache.session_header.as_deref(),
                session_id.and_then(protocol::normalize_prompt_cache_key),
            ) {
                let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
                    return Err(AttemptOutcome::Fatal(SamplingError::Config {
                        message: "invalid prompt cache session header".into(),
                    }));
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
            return Err(AttemptOutcome::Fatal(SamplingError::Config {
                message: untracked_redirect_client_message(
                    cache_identified,
                    headers.has_dynamic_values,
                    has_sensitive_headers,
                )
                .into(),
            }));
        }
        let (response, redirect) = tokio::select! {
            _ = cancel.cancelled() => return Err(AttemptOutcome::Cancelled),
            res = execute_tracked(client, http, RedirectScope::for_request(same_origin_only)) => match res {
                Ok(r) => r,
                Err(e) => {
                    let message = e.to_string();
                    return Err(AttemptOutcome::Retry {
                        reason: RetryReasonKind::NetworkError,
                        retry_after_ms: None,
                        final_error: SamplingError::Transport { message },
                    });
                }
            },
        };

        let status = response.status().as_u16();
        if redirect == RedirectOutcome::Blocked {
            return Err(AttemptOutcome::Fatal(blocked_redirect_error(
                status,
                cache_identified,
                headers.has_dynamic_values,
                has_sensitive_headers,
            )));
        }
        let redirected = redirect == RedirectOutcome::Followed;
        if status == 200 {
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
                return Err(AttemptOutcome::Cancelled);
            }
            Err(crate::one_shot::ErrorBodyAbort::Timeout) => String::new(),
        };
        if !redirected {
            if let Some(next) = next_cache_format(sent, status, &body) {
                tracing::warn!(?sent, ?next, "provider rejected Messages cache controls");
                *format = next;
                continue;
            }
        }
        let normalized = normalize_provider_error(&body);
        let error_code = normalized.code;
        let hint_message = match normalized.message.as_deref() {
            Some(message) if !message.is_empty() => format!("{message}\n{body}"),
            _ => body.clone(),
        };
        let context_overflow = is_context_overflow_hint(&hint_message, error_code.as_deref());
        let class = classify_with_retry_hint(
            status,
            &hint_message,
            error_code.as_deref(),
            retry_after_ms_header.as_deref(),
            retry_after.as_deref(),
            should_retry,
        );
        // Classify the full raw body, then redact before the display cap at
        // the request's event boundary. These values never leave the attempt.
        let diagnostic =
            diagnostic_provider_body(&body, normalized.message.as_deref(), error_code.as_deref());
        let error = || {
            let error = to_error(class, status, &diagnostic, error_code.clone(), should_retry);
            if context_overflow && !error.is_context_overflow_hint() {
                SamplingError::ContextOverflow(Box::new(error))
            } else {
                error
            }
        };
        let reason = classify_http_retry_reason(status, &hint_message, error_code.as_deref());
        return Err(match class {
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
        });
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
    if is_provider_refusal(&fault.body)
        || normalized
            .code
            .as_deref()
            .is_some_and(|code| code.eq_ignore_ascii_case("content_filter"))
    {
        let message = match normalized.message.as_deref() {
            Some(message) if !message.is_empty() => format!("{message}\n{}", fault.body),
            _ => fault.body.clone(),
        };
        return AttemptOutcome::Fatal(SamplingError::ProviderRefusal { message });
    }
    let hint = match normalized.message.as_deref() {
        Some(message) if !message.is_empty() => format!("{message}\n{}", fault.body),
        _ => fault.body.clone(),
    };
    let class = if fault.fatal {
        RetryClass::FatalHttp
    } else {
        classify_stream_payload(&hint, normalized.code.as_deref())
    };
    let should_retry = match class {
        RetryClass::FatalAuth | RetryClass::FatalHttp | RetryClass::RetryDelayRejected { .. } => {
            Some(false)
        }
        RetryClass::RetryRateLimit { .. } | RetryClass::RetryTransient => None,
    };
    let reason = classify_stream_retry_reason(class, &hint, normalized.code.as_deref());
    let error = SamplingError::Stream {
        message: hint,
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
) -> Result<(), SamplingError> {
    let _parsed = match event_tx.reserve_copy(ev.raw_data.len()) {
        Ok(held) => held,
        Err(bytes) => return Err(SamplingError::BudgetExceeded { bytes }),
    };
    let deltas = session.apply(ev)?;
    for delta in deltas {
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

    #[test]
    fn discovery_generation_mismatch_drops_windows() {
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
    }

    #[tokio::test]
    async fn exhausted_generation_cannot_accept_update_that_reuses_discovery_identity() {
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, oneshot, watch};

        // Inject the old completion to initialise a real unguarded actor at
        // the otherwise unreachable generation boundary. No network is used.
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
        let (windows, _) = watch::channel((old.context_window, old.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            None,
        ));
        let completion = |config: SamplerConfig| SamplerCommand::DiscoveryFinished {
            generation: config.generation,
            backend: config.api_backend,
            provider_id: config.provider_scope.provider_id.clone(),
            model: config.model.clone(),
            discovered: config,
            discovered_windows: (None, None),
            permit: None,
        };
        let observation = tokio::time::timeout(Duration::from_secs(3), async {
            commands.send(completion(old.clone())).ok()?;
            let mut replacement = EndpointUpdate::from_config(&old);
            replacement.context_window = 60_000;
            let (ack, rx) = oneshot::channel();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: replacement,
                    scope: None,
                    endpoint: endpoint.clone(),
                    ack,
                })
                .ok()?;
            let result = rx.await.ok()?;
            let after_update = runtime.lock().unwrap().context_window;
            let endpoint_unchanged =
                *endpoint.lock().unwrap().as_ref() == EndpointUpdate::from_config(&old);
            if result.is_ok() {
                // A completion from the old update has the same saturated
                // generation, model and provider as the new one.
                let mut stale = old.clone();
                stale.context_window = 42_000;
                commands.send(completion(stale)).ok()?;
                let mut invalid = EndpointUpdate::from_config(&old);
                invalid.base_url = "invalid URL".into();
                let (ack, rx) = oneshot::channel();
                commands
                    .send(SamplerCommand::UpdateEndpoint {
                        update: invalid,
                        scope: None,
                        endpoint: endpoint.clone(),
                        ack,
                    })
                    .ok()?;
                let _ = rx.await.ok()?;
            }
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
        assert_eq!(after_update, 50_000, "rejected update changed the runtime");
        assert!(endpoint_unchanged, "rejected update changed the endpoint");
    }

    #[tokio::test]
    async fn final_generation_accepts_once_and_ignores_previous_discovery() {
        use crate::delivery::SamplingSink;
        use crate::handle::{EndpointUpdate, SamplerCommand, SamplerRuntimeConfig};
        use std::sync::Mutex;
        use tokio::sync::{broadcast, mpsc, oneshot, watch};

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
        let (windows, _) = watch::channel((old.context_window, old.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            None,
        ));
        let completion = |config: SamplerConfig| SamplerCommand::DiscoveryFinished {
            generation: config.generation,
            backend: config.api_backend,
            provider_id: config.provider_scope.provider_id.clone(),
            model: config.model.clone(),
            discovered: config,
            discovered_windows: (None, None),
            permit: None,
        };
        let observation = tokio::time::timeout(Duration::from_secs(3), async {
            commands.send(completion(old.clone())).ok()?;
            let mut replacement = EndpointUpdate::from_config(&old);
            replacement.context_window = 60_000;
            let (ack, rx) = oneshot::channel();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: replacement.clone(),
                    scope: None,
                    endpoint: endpoint.clone(),
                    ack,
                })
                .ok()?;
            let first = rx.await.ok()?;
            let mut stale = old.clone();
            stale.context_window = 42_000;
            commands.send(completion(stale)).ok()?;
            let mut another = replacement.clone();
            another.context_window = 70_000;
            let (ack, rx) = oneshot::channel();
            commands
                .send(SamplerCommand::UpdateEndpoint {
                    update: another,
                    scope: None,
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
        use tokio::sync::{broadcast, mpsc, oneshot, watch};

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
        let (windows, _) = watch::channel((old.context_window, old.max_completion_tokens));
        let (events, _) = broadcast::channel(8);
        let (commands, rx) = mpsc::unbounded_channel();
        let mut task = tokio::spawn(super::run(
            rx,
            commands.clone(),
            SamplingSink::new(events),
            runtime.clone(),
            windows,
            crate::client::sampling_client(),
            Some((access.clone(), old.clone())),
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
        let (ack, rx) = oneshot::channel();
        let sent = commands
            .send(SamplerCommand::UpdateEndpoint {
                update: replacement,
                scope: Some(replacement_scope),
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
        assert_eq!(window, 50_000, "rejected update changed the runtime");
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
        assert!(matches!(outcome, Err(AttemptOutcome::Cancelled)));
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
}

#[cfg(test)]
#[path = "native_request_tests.rs"]
mod native_request_tests;
