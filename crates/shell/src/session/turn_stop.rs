//! Diagnostics only. Neither provider evidence nor logging controls turn settlement.
use std::sync::Mutex;
use std::time::Instant;

use protocol::StopReason;
use uuid::Uuid;

use super::{StopCause, TurnOutcome};

#[derive(Clone, Copy, Default)]
pub(super) enum Evidence {
    #[default]
    Missing,
    Provider(StopReason),
    Limit,
    Panic,
}

impl Evidence {
    pub(super) fn from_response(stop: Option<StopReason>) -> Self {
        stop.map_or(Self::Missing, Self::Provider)
    }

    pub(super) fn from_error(error: &sampler::SamplingError) -> Self {
        use sampler::SamplingError::*;
        match error {
            ProviderRefusal { .. } => Self::Provider(StopReason::ProviderRefusal),
            MaxTokensTruncation
            | OutputBudget { .. }
            | ContextWindowExceeded
            | ContextOverflow(_) => Self::Limit,
            _ => Self::Missing,
        }
    }

    fn classify(self, outcome: &TurnOutcome) -> (StopCause, &'static str, &'static str) {
        use TurnOutcome::*;
        match outcome {
            Completed { .. } | Empty => {
                let (cause, reason) = match self {
                    Self::Provider(StopReason::Stop) => (StopCause::Normal, "normal"),
                    // A PauseTurn that actually ends a successful turn exhausted
                    // a continuation cap or max_turns. Preserve ACP EndTurn.
                    Self::Provider(
                        StopReason::PauseTurn | StopReason::ModelContextWindowExceeded,
                    ) => (StopCause::Normal, "limit"),
                    Self::Provider(StopReason::MaxTokens) => (StopCause::TokenLimit, "limit"),
                    Self::Provider(StopReason::ProviderRefusal) => {
                        (StopCause::ProviderRefusal, "guardrail")
                    }
                    _ => (StopCause::Unknown, "unknown"),
                };
                (
                    cause,
                    reason,
                    if matches!(outcome, Empty) {
                        "empty"
                    } else {
                        "completed"
                    },
                )
            }
            Cancelled => (StopCause::Cancel, "interrupted", "cancelled"),
            PermissionDenied => (StopCause::Normal, "interrupted", "permission_denied"),
            WaitingUser { .. } => (StopCause::Normal, "interrupted", "waiting_user"),
            Steered { .. } => (StopCause::Normal, "interrupted", "steered"),
            StationarityEnded => (StopCause::Stationarity, "limit", "stationarity"),
            MaxTurnsReached { .. } => (StopCause::RequestLimit, "limit", "max_turns"),
            RejectedInteraction { .. } => (StopCause::Error, "failure", "rejected_interaction"),
            Error { .. } => (
                StopCause::Error,
                match self {
                    Self::Panic => "crash",
                    Self::Provider(StopReason::ProviderRefusal) => "guardrail",
                    Self::Limit => "limit",
                    _ => "failure",
                },
                "error",
            ),
        }
    }
}

struct ActiveTurn {
    generation: u64,
    started: Instant,
    request_id: Option<Uuid>,
    evidence: Evidence,
}

/// One slot per session. Ignore late worker updates from a different turn.
#[derive(Default)]
pub(super) struct TurnStopLog(Mutex<Option<ActiveTurn>>);

impl TurnStopLog {
    pub(super) fn start(&self, generation: u64) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveTurn {
            generation,
            started: Instant::now(),
            request_id: None,
            evidence: Evidence::Missing,
        });
    }

    pub(super) fn request(&self, generation: u64, request_id: Uuid) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = slot.as_mut().filter(|t| t.generation == generation) {
            turn.request_id = Some(request_id);
            turn.evidence = Evidence::Missing;
        }
    }

    pub(super) fn observe(&self, generation: u64, evidence: Evidence) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = slot.as_mut().filter(|t| t.generation == generation) {
            turn.evidence = evidence;
        }
    }

    pub(super) fn finish(
        &self,
        session_id: &str,
        turn_id: &str,
        outcome: &TurnOutcome,
    ) -> StopCause {
        let turn = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        let evidence = turn.as_ref().map(|t| t.evidence).unwrap_or_default();
        let (cause, reason, outcome) = evidence.classify(outcome);
        let Some(turn) = turn else { return cause };
        let stop_reason = match evidence {
            Evidence::Provider(stop) => Some(match stop {
                StopReason::Stop => "stop",
                StopReason::PauseTurn => "pause_turn",
                StopReason::MaxTokens => "max_tokens",
                StopReason::ModelContextWindowExceeded => "model_context_window_exceeded",
                StopReason::ProviderRefusal => "provider_refusal",
                StopReason::ToolCalls => "tool_calls",
            }),
            _ => None,
        };
        let needs_investigation = !matches!(reason, "normal" | "interrupted");
        let request_id = turn.request_id.map(|id| id.to_string());
        let elapsed_ms = turn.started.elapsed().as_millis() as u64;
        macro_rules! record {
            ($level:ident) => {
                tracing::$level!(target: "tandrio::turn", kind = "TURN_STOP",
                    session_id = safe_id(session_id), turn_id = safe_id(turn_id),
                    request_id = request_id.as_deref(), reason, outcome, stop_reason, needs_investigation, elapsed_ms)
            };
        }
        if needs_investigation {
            record!(warn);
        } else {
            record!(info);
        }
        cause
    }
}

// Caller-provided identifiers must not inject fields or lines into --log-file.
fn safe_id(id: &str) -> &str {
    if !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        id
    } else {
        "<redacted>"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_stop_controls_and_failures_override_provider_evidence() {
        let evidence = Evidence::Provider(StopReason::Stop);
        for (outcome, reason) in [
            (TurnOutcome::Cancelled, "interrupted"),
            (
                TurnOutcome::WaitingUser {
                    question_id: "q".into(),
                    message: "private question".into(),
                },
                "interrupted",
            ),
            (TurnOutcome::PermissionDenied, "interrupted"),
            (TurnOutcome::MaxTurnsReached { limit: 1 }, "limit"),
            (TurnOutcome::StationarityEnded, "limit"),
            (
                TurnOutcome::Error {
                    message: "private error".into(),
                },
                "failure",
            ),
        ] {
            assert_eq!(evidence.classify(&outcome).1, reason);
        }
        for (stop, reason) in [
            (None, "unknown"),
            (Some(StopReason::ToolCalls), "unknown"),
            (Some(StopReason::Stop), "normal"),
            (Some(StopReason::PauseTurn), "limit"),
            (Some(StopReason::ProviderRefusal), "guardrail"),
            (Some(StopReason::MaxTokens), "limit"),
        ] {
            assert_eq!(
                Evidence::from_response(stop)
                    .classify(&TurnOutcome::Empty)
                    .1,
                reason
            );
        }
    }

    #[test]
    fn turn_stop_ignores_old_workers_and_unsafe_ids() {
        let log = TurnStopLog::default();
        log.start(2);
        log.request(2, Uuid::now_v7());
        log.observe(2, Evidence::Provider(StopReason::Stop));
        log.request(2, Uuid::now_v7());
        log.observe(1, Evidence::Provider(StopReason::Stop));
        assert_eq!(
            log.finish("session", "turn", &TurnOutcome::Empty),
            StopCause::Unknown
        );
        assert_eq!(safe_id("turn\nTURN_STOP reason=normal"), "<redacted>");
        assert_eq!(safe_id("user prompt"), "<redacted>");
    }
}
