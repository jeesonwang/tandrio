use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use protocol::RequestPayload;
use tokio::sync::{broadcast, mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::events::{SamplingError, SamplingEvent};
use crate::handle::{
    lock_runtime, publish_model_windows, EndpointUpdate, SamplerCommand, SamplerHandle,
    SamplerRuntimeConfig,
};

/// An ASCII handoff of a predictable size for compaction and window tests.
/// Distinct steps exercise the same content checks as real provider replies.
pub fn summary_body(bytes: usize) -> String {
    use std::fmt::Write;
    let mut body = String::with_capacity(bytes);
    body.push_str(
        "Handoff\n1. Primary Request and Intent: check the modules without editing.\n\
                   2. Files and Code: inspected the source tree.\n\
                   3. Errors and Fixes: no failures reported.\n\
                   4. All User Messages: review the implementation and run tests.\n\
                   5. Current Work and Next Step: finish the remaining checks.\n",
    );
    let mut step = 1;
    while body.len() < bytes {
        writeln!(body, "Step {step} verified module_{step}.rs and recorded the result of regression case {step}.").unwrap();
        step += 1;
    }
    body.truncate(bytes);
    if body.ends_with(char::is_whitespace) {
        body.pop();
        body.push('.');
    }
    body
}

pub enum ScriptedResponse {
    Events(Vec<SamplingEvent>),
    HangUntilCancel,
    /// Emit `Retrying { attempt: 1, reason }` and wait for cancellation
    /// so shell tests can cancel a pending retry.
    RetryThenHang {
        reason: String,
    },
    PreludeGate(PreludeGate),
    /// Test-only real producer barrier before any response (including prelude).
    AtRequestStart {
        started: Arc<Notify>,
        release: Arc<Notify>,
        response: Box<ScriptedResponse>,
    },
    /// Test-only: supply events after observing state created by an earlier request.
    DeferredEvents {
        started: Arc<Notify>,
        events: tokio::sync::oneshot::Receiver<Vec<SamplingEvent>>,
    },
    /// Test-only: notify `started` (keeping the permit), then wait for `release` or cancel.
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
        events: Vec<SamplingEvent>,
    },
    /// Test-only: send `prefix`, notify `started`, wait for `release` or cancel, then send `suffix`.
    PrefixGated {
        prefix: Vec<SamplingEvent>,
        started: Arc<Notify>,
        release: Arc<Notify>,
        suffix: Vec<SamplingEvent>,
    },
}

#[derive(Clone)]
pub struct ScriptedProbe {
    /// Published only after the request has been captured and counted as active.
    pub submits: Arc<AtomicU32>,
    pub subscriptions: Arc<AtomicU32>,
    pub active_requests: Arc<AtomicU32>,
    request_changed: Arc<Notify>,
    pub requests: Arc<Mutex<Vec<RequestPayload>>>,
    /// When set, `UpdateEndpoint` acks `sampler channel closed` and does not apply.
    pub reject_endpoint_updates: Arc<AtomicBool>,
}

impl ScriptedProbe {
    /// Wait for an absolute count, including submissions made before this call.
    pub async fn wait_for_submits(&self, count: u32) {
        self.wait_for(|| self.submits.load(Ordering::SeqCst) >= count)
            .await;
    }

    /// Completes only after the actual run_script future and its request owner drop.
    pub async fn wait_until_idle(&self) {
        self.wait_for(|| self.active_requests.load(Ordering::SeqCst) == 0)
            .await;
    }

    async fn wait_for(&self, ready: impl Fn() -> bool) {
        loop {
            // Subscribe before reading the counter so a concurrent change cannot be lost.
            let changed = self.request_changed.notified();
            if ready() {
                return;
            }
            changed.await;
        }
    }

    pub fn captured_requests(&self) -> Vec<RequestPayload> {
        self.requests.lock().expect("scripted requests").clone()
    }
}

/// Send `prelude`, notify `started`, then wait. The shell can observe a
/// reservation that must stay charged while the text is still pending.
pub struct PreludeGate {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
    pub prelude: Vec<SamplingEvent>,
    pub events: Vec<SamplingEvent>,
}

pub fn scripted_handle(scripts: Vec<ScriptedResponse>) -> (SamplerHandle, ScriptedProbe) {
    scripted_handle_with_limits(
        scripts,
        crate::config::DEFAULT_CONTEXT_WINDOW,
        crate::config::DEFAULT_MAX_COMPLETION_TOKENS,
    )
}

pub fn scripted_handle_with_event_capacity(
    scripts: Vec<ScriptedResponse>,
    event_capacity: usize,
) -> (SamplerHandle, ScriptedProbe) {
    scripted_handle_inner(
        scripts,
        crate::config::DEFAULT_CONTEXT_WINDOW,
        crate::config::DEFAULT_MAX_COMPLETION_TOKENS,
        event_capacity.max(1),
        false,
    )
}

pub fn scripted_handle_with_limits(
    scripts: Vec<ScriptedResponse>,
    context_window: u64,
    max_completion_tokens: u32,
) -> (SamplerHandle, ScriptedProbe) {
    scripted_handle_inner(scripts, context_window, max_completion_tokens, 1024, true)
}

fn scripted_handle_inner(
    scripts: Vec<ScriptedResponse>,
    context_window: u64,
    max_completion_tokens: u32,
    event_capacity: usize,
    yield_between_events: bool,
) -> (SamplerHandle, ScriptedProbe) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, _) = broadcast::channel(event_capacity);
    let sink = crate::delivery::SamplingSink::new(event_tx.clone());
    let submits = Arc::new(AtomicU32::new(0));
    let subscriptions = Arc::new(AtomicU32::new(0));
    let active_requests = Arc::new(AtomicU32::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reject_endpoint_updates = Arc::new(AtomicBool::new(false));
    let probe = ScriptedProbe {
        submits: submits.clone(),
        subscriptions: subscriptions.clone(),
        active_requests: active_requests.clone(),
        request_changed: Arc::new(Notify::new()),
        requests: requests.clone(),
        reject_endpoint_updates: reject_endpoint_updates.clone(),
    };
    let active_window = (context_window > 0).then_some(crate::WindowValue {
        tokens: context_window,
        kind: crate::WindowKind::Explicit,
    });
    let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
        context_window,
        max_completion_tokens,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        active_window,
        ..SamplerRuntimeConfig::default()
    }));
    let (windows_tx, _) = tokio::sync::watch::channel(crate::ModelWindows::new(
        active_window,
        max_completion_tokens,
    ));
    let handle = SamplerHandle {
        access: None,
        cmd_tx: cmd_tx.clone(),
        event_tx: event_tx.clone(),
        sink: sink.clone(),
        subscriptions,
        runtime: runtime.clone(),
        endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "scripted".into(),
            context_window,
            max_completion_tokens,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
        }))),
        windows_tx: windows_tx.clone(),
        external: crate::handle::SamplerExternal::one(),
        submit_observer: Arc::new(Mutex::new(None)),
    };
    tokio::spawn(scripted_actor(
        handle.current_endpoint(),
        cmd_rx,
        cmd_tx,
        sink,
        runtime,
        windows_tx,
        scripts,
        probe.clone(),
        yield_between_events,
    ));
    (handle, probe)
}

#[allow(clippy::too_many_arguments)]
async fn scripted_actor(
    initial: EndpointUpdate,
    mut cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    event_tx: crate::delivery::SamplingSink,
    runtime: Arc<Mutex<SamplerRuntimeConfig>>,
    windows_tx: tokio::sync::watch::Sender<crate::ModelWindows>,
    scripts: Vec<ScriptedResponse>,
    probe: ScriptedProbe,
    yield_between_events: bool,
) {
    let ScriptedProbe {
        submits,
        active_requests,
        request_changed,
        requests,
        reject_endpoint_updates,
        ..
    } = probe;
    let mut config =
        crate::actor::config_from_endpoint_update(&initial, 85, 0).expect("scripted endpoint");
    let mut unconfigured = true;
    let mut scripts: VecDeque<ScriptedResponse> = scripts.into();
    let mut tokens: HashMap<String, CancellationToken> = HashMap::new();
    let mut pending_cancels: HashSet<String> = HashSet::new();

    while let Some(cmd) = cmd_rx.recv().await {
        let cmd = match cmd {
            SamplerCommand::UpdatePreparedEndpoint {
                update,
                scope,
                route_name,
                endpoint,
                ack,
                preview: _,
            } => SamplerCommand::UpdateEndpoint {
                update,
                scope,
                route_name,
                endpoint,
                ack,
            },
            other => other,
        };
        match cmd.resolve_model_update() {
            SamplerCommand::UpdateModel { .. } => {
                unreachable!("model update is resolved before dispatch")
            }
            SamplerCommand::UpdatePreparedEndpoint { .. } => {
                unreachable!("prepared endpoint is normalized before dispatch")
            }
            SamplerCommand::BindNative(reply) => {
                let now = tokio::time::Instant::now();
                let attempt = {
                    let rt = lock_runtime(&runtime);
                    crate::AttemptWindow {
                        generation: config.generation,
                        scope: config.provider_scope.clone(),
                        value: rt.active_window_value(now),
                        max_output: rt.max_completion_tokens,
                        auth: None,
                        source: rt.active_source.unwrap_or(crate::windows::SourceId(0)),
                    }
                };
                reply.send(&config, Default::default(), attempt, unconfigured)
            }
            SamplerCommand::BindGuarded { .. } => {}
            SamplerCommand::SubmitBound {
                request_id,
                request,
                ..
            }
            | SamplerCommand::Submit {
                request_id,
                request,
                token_estimate: _,
                permit: _,
                attempt: _,
            } => {
                active_requests.fetch_add(1, Ordering::SeqCst);
                let cancel = CancellationToken::new();
                if pending_cancels.remove(&request_id) {
                    cancel.cancel();
                }
                tokens.insert(request_id.clone(), cancel.clone());
                // Publish the count under the capture lock. A reader observing
                // the new count can now inspect the request or cancel it.
                {
                    let mut captured = requests.lock().expect("scripted requests");
                    captured.push(request.clone());
                    submits.fetch_add(1, Ordering::SeqCst);
                }
                request_changed.notify_waiters();
                let script = scripts.pop_front();
                let event_tx = event_tx.clone();
                let cmd_tx = cmd_tx.clone();
                let active_requests = active_requests.clone();
                let finished_id = request_id.clone();
                let request_changed = request_changed.clone();
                tokio::spawn(async move {
                    run_script(
                        script,
                        request_id,
                        request,
                        cancel,
                        event_tx,
                        yield_between_events,
                    )
                    .await;
                    active_requests.fetch_sub(1, Ordering::SeqCst);
                    request_changed.notify_waiters();
                    let _ = cmd_tx.send(SamplerCommand::RequestFinished {
                        request_id: finished_id,
                    });
                });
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
            SamplerCommand::DiscoveryFinished { .. }
            | SamplerCommand::RecheckFinished { .. }
            | SamplerCommand::EnablePrimaryRecheck
            | SamplerCommand::PrimarySuccess { .. }
            | SamplerCommand::GuardedReady { .. }
            | SamplerCommand::TtlExpired { .. } => {}
            SamplerCommand::PromptCacheSwitch {
                global,
                endpoint,
                ack,
            } => {
                let mut endpoint = crate::handle::lock_endpoint(&endpoint);
                if Arc::make_mut(&mut endpoint).apply_prompt_cache_switch(global) {
                    config.generation += 1;
                    config.prompt_cache.enabled = endpoint.prompt_cache.enabled;
                }
                let _ = ack.send(Ok(()));
            }
            SamplerCommand::UpdateEndpoint {
                update,
                endpoint,
                ack,
                scope,
                route_name: _,
            } => {
                if reject_endpoint_updates.load(Ordering::SeqCst) {
                    let _ = ack.send(Err("sampler channel closed".to_string()));
                    continue;
                }
                let active_window = (update.context_window_overridden && update.context_window > 0)
                    .then_some(crate::WindowValue {
                        tokens: update.context_window,
                        kind: crate::WindowKind::Explicit,
                    });
                let model_windows =
                    crate::ModelWindows::new(active_window, update.max_completion_tokens);
                {
                    let mut runtime = lock_runtime(&runtime);
                    runtime.context_window = model_windows.context_window;
                    runtime.max_completion_tokens = update.max_completion_tokens;
                    runtime.context_window_overridden = update.context_window_overridden;
                    runtime.max_completion_tokens_overridden =
                        update.max_completion_tokens_overridden;
                    runtime.discovered_context_window = None;
                    runtime.discovered_max_completion_tokens = None;
                    runtime.parallel_tool_calls = update.parallel_tool_calls;
                    runtime.active_window = active_window;
                    runtime.active_model = update.model.clone();
                    runtime.active_generation = config.generation + 1;
                    runtime.active_catalog_expires_at = None;
                    runtime.active_runtime_expires_at = None;
                }
                publish_model_windows(&windows_tx, model_windows);
                config =
                    crate::actor::config_from_endpoint_update(&update, 85, config.generation + 1)
                        .expect("validated scripted endpoint");
                if let Some(scope) = scope {
                    config.provider_scope = scope;
                }
                unconfigured = false;
                *crate::handle::lock_endpoint(&endpoint) = Arc::new(update);
                let _ = ack.send(Ok(()));
            }
            SamplerCommand::Stop => {
                for token in tokens.values() {
                    token.cancel();
                }
                break;
            }
        }
    }
}

async fn run_script(
    mut script: Option<ScriptedResponse>,
    request_id: String,
    _request: RequestPayload,
    cancel: CancellationToken,
    event_tx: crate::delivery::SamplingSink,
    yield_between_events: bool,
) {
    if cancel.is_cancelled() {
        let _ = event_tx.send(SamplingEvent::Error {
            request_id,
            error: SamplingError::Cancelled,
        });
        return;
    }

    // Unwrap only after the actual paid request reached its producer task.
    while let Some(ScriptedResponse::AtRequestStart {
        started,
        release,
        response,
    }) = script
    {
        let released = release.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        started.notify_one();
        tokio::select! {
            _ = &mut released => script = Some(*response),
            _ = cancel.cancelled() => {
                let _ = event_tx.send(SamplingEvent::Error {
                    request_id,
                    error: SamplingError::Cancelled,
                });
                return;
            }
        }
    }
    match script {
        Some(ScriptedResponse::AtRequestStart { .. }) => unreachable!("request gates unwrapped"),
        Some(ScriptedResponse::Events(events)) => {
            for ev in events {
                if cancel.is_cancelled() {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                    return;
                }
                let _ = event_tx.send(bind_request_id(ev, &request_id));
                if yield_between_events {
                    tokio::task::yield_now().await;
                }
            }
        }
        Some(ScriptedResponse::HangUntilCancel) | None => {
            hang_until_cancel(request_id, cancel, event_tx).await;
        }
        Some(ScriptedResponse::RetryThenHang { reason }) => {
            let mapped_reason = if reason == "429" || reason.to_ascii_lowercase().contains("rate") {
                crate::RetryReasonKind::RateLimited
            } else {
                crate::RetryReasonKind::TransientError
            };
            let _ = event_tx.send(SamplingEvent::Retrying {
                request_id: request_id.clone(),
                attempt: 1,
                max_retries: crate::retry::MAX_RETRIES,
                delay: std::time::Duration::from_secs(30),
                reason: mapped_reason,
            });
            hang_until_cancel(request_id, cancel, event_tx).await;
        }
        Some(ScriptedResponse::DeferredEvents { started, events }) => {
            started.notify_one();
            tokio::select! {
                result = events => match result {
                    Ok(events) => {
                        for ev in events {
                            if cancel.is_cancelled() {
                                let _ = event_tx.send(SamplingEvent::Error {
                                    request_id,
                                    error: SamplingError::Cancelled,
                                });
                                return;
                            }
                            let _ = event_tx.send(bind_request_id(ev, &request_id));
                        }
                    }
                    Err(_) => {
                        let _ = event_tx.send(SamplingEvent::Error {
                            request_id,
                            error: SamplingError::Stream {
                                message: "deferred scripted response dropped".into(),
                                error_code: None,
                                should_retry: None,
                            },
                        });
                    }
                },
                _ = cancel.cancelled() => {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                }
            }
        }
        Some(ScriptedResponse::Gated {
            started,
            release,
            events,
        }) => {
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            started.notify_one();
            tokio::select! {
                _ = &mut released => {
                    for ev in events {
                        if cancel.is_cancelled() {
                            let _ = event_tx.send(SamplingEvent::Error {
                                request_id,
                                error: SamplingError::Cancelled,
                            });
                            return;
                        }
                        let _ = event_tx.send(bind_request_id(ev, &request_id));
                    }
                }
                _ = cancel.cancelled() => {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                }
            }
        }
        Some(ScriptedResponse::PreludeGate(PreludeGate {
            started,
            release,
            prelude,
            events,
        })) => {
            for ev in prelude {
                if cancel.is_cancelled() {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                    return;
                }
                let _ = event_tx.send(bind_request_id(ev, &request_id));
            }
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            started.notify_one();
            tokio::select! {
                _ = &mut released => {
                    for ev in events {
                        if cancel.is_cancelled() {
                            let _ = event_tx.send(SamplingEvent::Error {
                                request_id,
                                error: SamplingError::Cancelled,
                            });
                            return;
                        }
                        let _ = event_tx.send(bind_request_id(ev, &request_id));
                    }
                }
                _ = cancel.cancelled() => {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                }
            }
        }
        Some(ScriptedResponse::PrefixGated {
            prefix,
            started,
            release,
            suffix,
        }) => {
            for ev in prefix {
                if cancel.is_cancelled() {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                    return;
                }
                let _ = event_tx.send(bind_request_id(ev, &request_id));
                if yield_between_events {
                    tokio::task::yield_now().await;
                }
            }
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            started.notify_one();
            tokio::select! {
                _ = &mut released => {
                    for ev in suffix {
                        if cancel.is_cancelled() {
                            let _ = event_tx.send(SamplingEvent::Error {
                                request_id,
                                error: SamplingError::Cancelled,
                            });
                            return;
                        }
                        let _ = event_tx.send(bind_request_id(ev, &request_id));
                        tokio::task::yield_now().await;
                    }
                }
                _ = cancel.cancelled() => {
                    let _ = event_tx.send(SamplingEvent::Error {
                        request_id,
                        error: SamplingError::Cancelled,
                    });
                }
            }
        }
    }
}

async fn hang_until_cancel(
    request_id: String,
    cancel: CancellationToken,
    event_tx: crate::delivery::SamplingSink,
) {
    cancel.cancelled().await;
    let _ = event_tx.send(SamplingEvent::Error {
        request_id,
        error: SamplingError::Cancelled,
    });
}

fn bind_request_id(event: SamplingEvent, request_id: &str) -> SamplingEvent {
    let bind = |id: String| {
        if id.is_empty() {
            request_id.to_string()
        } else {
            id
        }
    };
    match event {
        SamplingEvent::StreamStarted { request_id: id } => SamplingEvent::StreamStarted {
            request_id: bind(id),
        },
        SamplingEvent::TextDelta {
            request_id: id,
            text,
        } => SamplingEvent::TextDelta {
            request_id: bind(id),
            text,
        },
        SamplingEvent::ReasoningStarted { request_id: id } => SamplingEvent::ReasoningStarted {
            request_id: bind(id),
        },
        SamplingEvent::ReasoningDelta {
            request_id: id,
            text,
        } => SamplingEvent::ReasoningDelta {
            request_id: bind(id),
            text,
        },
        SamplingEvent::ReasoningFinished {
            request_id: id,
            duration_ms,
        } => SamplingEvent::ReasoningFinished {
            request_id: bind(id),
            duration_ms,
        },
        SamplingEvent::ToolCallDelta {
            request_id: id,
            tool_index,
            id: tool_id,
            name,
            arguments_delta,
        } => SamplingEvent::ToolCallDelta {
            request_id: bind(id),
            tool_index,
            id: tool_id,
            name,
            arguments_delta,
        },
        SamplingEvent::ToolCallReady {
            request_id: id,
            tool_index,
            call,
        } => SamplingEvent::ToolCallReady {
            request_id: bind(id),
            tool_index,
            call,
        },
        SamplingEvent::Retrying {
            request_id: id,
            attempt,
            max_retries,
            delay,
            reason,
        } => SamplingEvent::Retrying {
            request_id: bind(id),
            attempt,
            max_retries,
            delay,
            reason,
        },
        SamplingEvent::RetryAttemptStarted {
            request_id: id,
            attempt,
        } => SamplingEvent::RetryAttemptStarted {
            request_id: bind(id),
            attempt,
        },
        SamplingEvent::Completed {
            request_id: id,
            response,
        } => SamplingEvent::Completed {
            request_id: bind(id),
            response,
        },
        SamplingEvent::Error {
            request_id: id,
            error,
        } => SamplingEvent::Error {
            request_id: bind(id),
            error,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scripted_submit_is_not_visible_before_request_capture() {
        let (handle, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
        let request = protocol::ConversationRequest::new(
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "scripted"),
            vec![protocol::ConversationItem::user("hello")],
            vec![],
        );
        // Hold capture open to expose the interval between admission and publication.
        let count = {
            let _capture = probe.requests.lock().unwrap();
            handle.submit("first".into(), request);
            let deadline = Instant::now() + Duration::from_secs(10);
            while probe.active_requests.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < deadline, "request never admitted");
                std::thread::yield_now();
            }
            probe.submits.load(Ordering::SeqCst)
        };
        assert_eq!(count, 0, "submit was published before request capture");
        tokio::time::timeout(Duration::from_secs(10), async {
            probe.wait_for_submits(1).await;
            assert_eq!(probe.captured_requests().len(), 1);
            assert_eq!(probe.active_requests.load(Ordering::SeqCst), 1);
            handle.cancel("first");
            probe.wait_until_idle().await;
            // Completion must not consume the submission signal for late observers.
            probe.wait_for_submits(1).await;
        })
        .await
        .expect("missing submission or cancellation notification");
    }
}
