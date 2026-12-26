//! Read-only local commands use the shell's normal event source and terminal.
//! Only the admission receipt and the decision to journal their text differ.

use super::{
    cancelled_error, ForegroundShare, Intake, RpcToken, SessionCell, SessionInner, V1Events,
    WriteTicket,
};
use crate::error::{AcpResult, ProtocolError};
use crate::ServerLimits;
use agent_client_protocol::schema::{v1, v2};
use chat::PromptInsertError;
use serde_json::Value;
use shell::{slash_commands::SlashCommand, ContextReport, SessionEvent, TurnOutcome};
use std::sync::atomic::Ordering;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub(super) enum LocalInput {
    Client(Box<crate::content::PreparedPrompt>),
    Query(Vec<Value>),
}

pub(super) enum LocalReceipt {
    Client(chat::PromptAccepted),
    Query(Option<oneshot::Receiver<Vec<WriteTicket>>>),
    Rejected(ProtocolError),
    CommitUnknown,
    Closed,
}

pub(super) struct ActiveQuery {
    prompt_id: String,
    echo: Option<oneshot::Sender<Vec<WriteTicket>>>,
    failure: Option<ProtocolError>,
}

impl SessionInner {
    pub(super) fn query_owns(&self, source: Option<&shell::PresentationSource>) -> bool {
        let Some(id) = source.and_then(|s| s.display_source().owner.turn_id.as_deref()) else {
            return false;
        };
        self.query
            .lock()
            .expect("local query")
            .as_ref()
            .is_some_and(|q| q.prompt_id == id)
    }

    pub(super) fn query_admitted(&self, event: &SessionEvent, writes: &[WriteTicket]) {
        match event {
            SessionEvent::PromptStarted { prompt_id, .. } => {
                let mut slot = self.query.lock().expect("local query");
                if let Some(query) = slot.as_mut().filter(|q| q.prompt_id == *prompt_id) {
                    if let Some(echo) = query.echo.take() {
                        let _ = echo.send(writes.to_vec());
                    }
                }
            }
            SessionEvent::TurnEnded { prompt_id, .. } => self.clear_query(prompt_id),
            _ => {}
        }
    }

    fn clear_query(&self, prompt_id: &str) {
        let mut slot = self.query.lock().expect("local query");
        if slot.as_ref().is_some_and(|q| q.prompt_id == prompt_id) {
            *slot = None;
        }
    }

    // finish_local reports successful delivery of an empty reply as Empty. The
    // actual command failure belongs on that turn's idle, never in a text delta.
    pub(super) fn project_query_error(&self, event: &SessionEvent, update: &mut v2::SessionUpdate) {
        let SessionEvent::TurnEnded {
            prompt_id,
            outcome: TurnOutcome::Empty,
            ..
        } = event
        else {
            return;
        };
        let v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(idle)) = update else {
            return;
        };
        let slot = self.query.lock().expect("local query");
        if let Some(error) = slot
            .as_ref()
            .filter(|q| q.prompt_id == *prompt_id)
            .and_then(|q| q.failure.as_ref())
        {
            *idle = v2::IdleStateUpdate::new().stop_reason(v2::StopReason::Error(
                v2::ErrorStopReason::new().error(v2::Error::new(error.code, error.message.clone())),
            ));
        }
    }
}

impl SessionCell {
    pub(super) async fn accept_local(
        &self,
        rpc: RpcToken,
        prompt_id: &str,
        input: LocalInput,
        cancel: &CancellationToken,
        share: Option<&ForegroundShare>,
    ) -> LocalReceipt {
        match input {
            LocalInput::Client(prepared) => {
                let accepted = match self.handle().insert_local_client(
                    prompt_id.to_owned(),
                    prepared.text,
                    prepared.client_submission.with_turn_cancel(cancel.clone()),
                ) {
                    Ok(rx) => rx,
                    Err(error) => return LocalReceipt::Rejected(ProtocolError::internal(error)),
                };
                if let Some(share) = share {
                    share.started.store(true, Ordering::SeqCst);
                }
                match accepted.await {
                    Ok(Ok(receipt)) => LocalReceipt::Client(receipt),
                    Ok(Err(PromptInsertError::CommitUnknown)) => LocalReceipt::CommitUnknown,
                    Ok(Err(error)) => {
                        LocalReceipt::Rejected(ProtocolError::internal(error.to_string()))
                    }
                    Err(_) => LocalReceipt::Closed,
                }
            }
            LocalInput::Query(blocks) => {
                let (text, guard) = match self
                    .normalizer(prompt_id.to_owned())
                    .transient_text(blocks, cancel)
                {
                    Ok(input) => input,
                    Err(error) => return LocalReceipt::Rejected(error),
                };
                // V1 suppresses the root echo. V2 must fit the complete start before
                // shell acceptance, when rejection can still be a normal RPC error.
                if share.is_some() {
                    if self.v2_cancelled(rpc) {
                        return LocalReceipt::Rejected(cancelled_error());
                    }
                    if let Err(error) = self.preflight_query_start(rpc, prompt_id, &text) {
                        return LocalReceipt::Rejected(error);
                    }
                }
                let (echo_tx, echo_rx) = oneshot::channel();
                // The shell can publish PromptStarted before waking the acceptance waiter.
                *self.inner.query.lock().expect("local query") = Some(ActiveQuery {
                    prompt_id: prompt_id.to_owned(),
                    echo: share.map(|_| echo_tx),
                    failure: None,
                });
                let accepted = match self.handle().start_local_query(
                    prompt_id.to_owned(),
                    text,
                    cancel.clone(),
                ) {
                    Ok(rx) => rx
                        .await
                        .unwrap_or_else(|_| Err("local query receipt closed".into())),
                    Err(error) => Err(error),
                };
                drop(guard);
                match accepted {
                    Ok(()) => {
                        if let Some(share) = share {
                            share.started.store(true, Ordering::SeqCst);
                        }
                        LocalReceipt::Query(share.map(|_| echo_rx))
                    }
                    Err(error) => {
                        self.inner.clear_query(prompt_id);
                        LocalReceipt::Rejected(match error.as_str() {
                            "cancelled" => cancelled_error(),
                            "session operation in progress" => {
                                ProtocolError::invalid_request(error)
                            }
                            _ => ProtocolError::internal(error),
                        })
                    }
                }
            }
        }
    }

    fn preflight_query_start(&self, rpc: RpcToken, id: &str, text: &str) -> AcpResult<()> {
        let updates = self
            .inner
            .usage_v2
            .lock()
            .expect("v2 usage")
            .preview_prompt_start(id, text);
        let count = updates.len();
        let session = self.handle().session_id();
        let mut bytes = 0usize;
        for update in updates {
            let params =
                serde_json::to_value(v2::UpdateSessionNotification::new(session.as_str(), update))
                    .map_err(|error| ProtocolError::internal(error.to_string()))?;
            bytes = bytes
                .checked_add(agent_client_protocol::accounted_notification_bytes(
                    "session/update",
                    &params,
                ))
                .ok_or_else(budget_error)?;
        }
        self.inner
            .links
            .outbox
            .preflight_prompt_start(rpc, count, bytes)
    }

    pub(super) fn query_failure(&self, prompt_id: &str, error: ProtocolError) {
        let mut slot = self.inner.query.lock().expect("local query");
        if let Some(query) = slot.as_mut().filter(|q| q.prompt_id == prompt_id) {
            query.failure = Some(error);
        }
    }
}

impl Intake {
    pub(super) fn is_context(&self) -> bool {
        matches!(
            self,
            Self::Command(
                SlashCommand::Context
                    | SlashCommand::InvalidUsage {
                        command: "/context",
                        ..
                    }
            )
        )
    }
}

fn budget_error() -> ProtocolError {
    ProtocolError::internal("outbound budget exceeded")
}

fn available_bytes(limits: ServerLimits, queued_bytes: usize, sample: &Value) -> usize {
    // A single ASCII character forces the same nonempty content shape as the report.
    let envelope = agent_client_protocol::accounted_notification_bytes("session/update", sample)
        .saturating_sub(1);
    limits
        .outbound_bytes
        .saturating_sub(limits.outbound_reserved_bytes)
        .saturating_sub(queued_bytes)
        .saturating_sub(envelope)
}

fn encoded_len(text: &str) -> AcpResult<usize> {
    serde_json::to_string(text)
        .map(|encoded| encoded.len().saturating_sub(2))
        .map_err(|error| ProtocolError::internal(error.to_string()))
}

fn render_context(
    report: &ContextReport,
    limits: ServerLimits,
    encoded_bytes: usize,
) -> AcpResult<String> {
    // plain_text measures UTF-8. JSON also escapes newlines, quotes and controls.
    // Try the full allowance first. Only re-render if escaping crosses the limit.
    let mut high = limits.text_bytes.min(encoded_bytes);
    let mut low = 0;
    let mut cap = high;
    let mut best = None;
    loop {
        match report.plain_text(Some(cap)) {
            Ok(text) => {
                if encoded_len(&text)? <= encoded_bytes {
                    best = Some(text);
                    if cap == high {
                        break;
                    }
                    low = cap + 1;
                } else {
                    high = text.len().saturating_sub(1);
                }
            }
            Err(_) if cap == high => break,
            Err(_) => low = cap + 1,
        }
        if low > high {
            break;
        }
        cap = low + (high - low) / 2;
    }
    best.ok_or_else(budget_error)
}

impl SessionCell {
    fn context_budget(&self) -> AcpResult<usize> {
        let session_id = self.handle().session_id();
        let sample = if self.inner.protocol_v2.load(Ordering::SeqCst) {
            let update = self
                .inner
                .usage_v2
                .lock()
                .expect("v2 usage")
                .preview_assistant_text("x");
            serde_json::to_value(v2::UpdateSessionNotification::new(session_id, update))
        } else {
            let displays = self
                .inner
                .history_displays
                .lock()
                .expect("history displays");
            let id = displays.0.as_ref().map_or("agent", |id| id.value.as_str());
            serde_json::to_value(v1::SessionNotification::new(
                v1::SessionId::new(session_id),
                V1Events::assistant_chunk("x", id),
            ))
        }
        .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let links = &self.inner.links;
        Ok(available_bytes(
            links.limits,
            links.outbox.queued_bytes(),
            &sample,
        ))
    }

    pub(crate) fn context_text(&self, report: &ContextReport) -> AcpResult<String> {
        render_context(report, self.inner.links.limits, self.context_budget()?)
    }

    pub(crate) fn check_context_text(&self, text: &str) -> AcpResult<()> {
        if text.len() > self.inner.links.limits.text_bytes
            || encoded_len(text)? > self.context_budget()?
        {
            return Err(budget_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_budget_counts_envelope_escapes_and_reserved_bytes() {
        let report = ContextReport {
            model: "模型 \"test\"".into(),
            window: Some(64_000),
            breakdown: shell::Breakdown {
                prompts: vec![shell::PromptRow {
                    input: 42,
                    items: vec![("Input".into(), 42)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let full = report.plain_text(Some(4096)).unwrap();
        let summary = report.plain_text(Some(full.len() - 1)).unwrap();
        assert!(summary.contains("1 omitted (~42 tokens)"), "{summary}");
        for kind in 0..3 {
            let mut translator = crate::events::V2Events::default();
            if kind == 2 {
                translator
                    .translate(&SessionEvent::TextDelta {
                        text: "prior".into(),
                    })
                    .unwrap();
            }
            let params = |text: &str| {
                if kind == 0 {
                    serde_json::to_value(v1::SessionNotification::new(
                        v1::SessionId::new("session"),
                        V1Events::assistant_chunk(text, "existing-display"),
                    ))
                    .unwrap()
                } else {
                    serde_json::to_value(v2::UpdateSessionNotification::new(
                        "session",
                        translator.preview_assistant_text(text),
                    ))
                    .unwrap()
                }
            };
            let sample = params("x");
            let actual = params(&summary);
            if kind != 0 {
                let updates = translator
                    .translate(&SessionEvent::TextDelta {
                        text: summary.clone(),
                    })
                    .unwrap();
                assert_eq!(actual["update"], serde_json::to_value(&updates[0]).unwrap());
            }
            let cost =
                agent_client_protocol::accounted_notification_bytes("session/update", &actual);
            let queued = 29;
            let mut limits = ServerLimits {
                outbound_reserved_bytes: 100,
                outbound_bytes: cost + queued + 100,
                ..Default::default()
            };
            assert_eq!(
                render_context(&report, limits, available_bytes(limits, queued, &sample)).unwrap(),
                summary
            );
            limits.outbound_bytes -= 1;
            let error = render_context(&report, limits, available_bytes(limits, queued, &sample))
                .unwrap_err();
            assert_eq!(error.message, "outbound budget exceeded");
        }
    }
}
