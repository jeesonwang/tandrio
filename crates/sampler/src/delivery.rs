use std::sync::{Arc, Mutex};

use protocol::{ContentBudget, ContentReservation};
use tokio::sync::broadcast;

use crate::events::{SamplingError, SamplingEvent};

#[derive(Clone)]
pub(crate) struct SamplingSink {
    event_tx: broadcast::Sender<SamplingEvent>,
    budget: Arc<Mutex<Option<Arc<ContentBudget>>>>,
    inflight: Arc<Mutex<VecDequeInflight>>,
}

#[derive(Debug)]
pub(crate) struct SamplingSendError;

impl From<broadcast::error::SendError<SamplingEvent>> for SamplingSendError {
    fn from(_: broadcast::error::SendError<SamplingEvent>) -> Self {
        Self
    }
}

struct VecDequeInflight {
    items: std::collections::VecDeque<ContentReservation>,
}

impl SamplingSink {
    pub(crate) fn new(event_tx: broadcast::Sender<SamplingEvent>) -> Self {
        Self {
            event_tx,
            budget: Arc::new(Mutex::new(None)),
            inflight: Arc::new(Mutex::new(VecDequeInflight {
                items: std::collections::VecDeque::new(),
            })),
        }
    }

    pub(crate) fn set_budget(&self, budget: Option<Arc<ContentBudget>>) {
        *self
            .budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = budget;
    }

    pub(crate) fn budget(&self) -> Option<Arc<ContentBudget>> {
        self.budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn take_one(&self) -> Option<ContentReservation> {
        self.inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .items
            .pop_front()
    }

    /// Drop `n` skipped inflight reservations. `Lagged(n)` did not deliver them.
    pub(crate) fn release_n(&self, n: u64) {
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for _ in 0..n {
            if inflight.items.pop_front().is_none() {
                break;
            }
        }
    }

    /// Reserve a transient copy such as parsed JSON or decoded pixels.
    /// `Ok(None)` when this sink has no content budget.
    pub(crate) fn reserve_copy(&self, bytes: usize) -> Result<Option<ContentReservation>, usize> {
        let Some(budget) = self.budget() else {
            return Ok(None);
        };
        match budget.try_reserve(1, bytes) {
            Ok(reservation) => Ok(Some(reservation)),
            Err(error) => Err(error.requested_bytes),
        }
    }

    pub(crate) fn send(&self, event: SamplingEvent) -> Result<usize, SamplingSendError> {
        let Some(budget) = self.budget() else {
            return self.event_tx.send(event).map_err(SamplingSendError::from);
        };
        let bytes = sampling_bytes(&event);
        match budget.try_reserve(1, bytes) {
            Ok(reservation) => match self.event_tx.send(event) {
                Ok(receivers) => {
                    self.push(reservation);
                    Ok(receivers)
                }
                Err(error) => {
                    drop(reservation);
                    Err(SamplingSendError::from(error))
                }
            },
            Err(_) if sampling_is_body(&event) => {
                let request_id = sampling_request_id(&event).to_string();
                let replacement = SamplingEvent::Error {
                    request_id,
                    error: SamplingError::BudgetExceeded { bytes },
                };
                self.send_marker(budget, replacement)
            }
            Err(_) => {
                let marker = budget.try_reserve(0, 0).ok();
                let sent = self.event_tx.send(event)?;
                if let Some(marker) = marker {
                    self.push(marker);
                }
                Ok(sent)
            }
        }
    }

    fn send_marker(
        &self,
        budget: Arc<ContentBudget>,
        event: SamplingEvent,
    ) -> Result<usize, SamplingSendError> {
        let marker = budget.try_reserve(0, 0).ok();
        let sent = self.event_tx.send(event)?;
        if let Some(marker) = marker {
            self.push(marker);
        }
        Ok(sent)
    }

    fn push(&self, reservation: ContentReservation) {
        self.inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .items
            .push_back(reservation);
    }
}

fn sampling_is_body(event: &SamplingEvent) -> bool {
    matches!(
        event,
        SamplingEvent::TextDelta { .. }
            | SamplingEvent::ReasoningDelta { .. }
            | SamplingEvent::ToolCallDelta { .. }
            | SamplingEvent::ToolCallReady { .. }
            | SamplingEvent::Completed { .. }
    )
}

fn sampling_bytes(event: &SamplingEvent) -> usize {
    match event {
        SamplingEvent::TextDelta { text, .. } | SamplingEvent::ReasoningDelta { text, .. } => {
            text.len()
        }
        SamplingEvent::ToolCallDelta {
            id,
            name,
            arguments_delta,
            ..
        } => {
            id.as_ref().map(String::len).unwrap_or(0)
                + name.as_ref().map(String::len).unwrap_or(0)
                + arguments_delta.as_ref().map(String::len).unwrap_or(0)
        }
        SamplingEvent::ToolCallReady { call, .. } => {
            call.id.len() + call.name.len() + call.arguments.len()
        }
        SamplingEvent::Completed { response, .. } => response
            .items
            .iter()
            .map(protocol::provider_state_size_bytes)
            .sum(),
        SamplingEvent::Error { error, .. } => error.to_string().len(),
        SamplingEvent::Retrying { reason, .. } => reason.len(),
        SamplingEvent::StreamStarted { .. } => 0,
    }
}

fn sampling_request_id(event: &SamplingEvent) -> &str {
    match event {
        SamplingEvent::StreamStarted { request_id }
        | SamplingEvent::TextDelta { request_id, .. }
        | SamplingEvent::ReasoningDelta { request_id, .. }
        | SamplingEvent::ToolCallDelta { request_id, .. }
        | SamplingEvent::ToolCallReady { request_id, .. }
        | SamplingEvent::Retrying { request_id, .. }
        | SamplingEvent::Completed { request_id, .. }
        | SamplingEvent::Error { request_id, .. } => request_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_send_keeps_no_reserved_content_or_error_allocation() {
        let (tx, receiver) = broadcast::channel(2);
        drop(receiver);
        let sink = SamplingSink::new(tx);
        assert_eq!(std::mem::size_of::<SamplingSendError>(), 0);
        let event = || SamplingEvent::TextDelta {
            request_id: "request".into(),
            text: "x".into(),
        };
        assert!(sink.send(event()).is_err());

        let budget = ContentBudget::new(1, 4);
        sink.set_budget(Some(budget.clone()));
        assert!(sink.send(event()).is_err());
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
        let held = budget.try_reserve(1, 4).expect("hold budget");
        assert!(sink.send(event()).is_err());
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (1, 4));
        drop(held);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }
}
