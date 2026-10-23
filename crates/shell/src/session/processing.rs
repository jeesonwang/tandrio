//! Source admission estimates only. Actual bytes remain exclusively charged by
//! the connection ContentBudget and transferred by ContentWorkspace.
use super::SessionEvent;
use protocol::{BudgetExceeded, ContentBudget, ContentReservation, ContentWorkspace};
use std::sync::{Arc, Mutex};

pub struct EventProcessingEstimate {
    pub workspace_bytes: usize,
    /// Maximum additional retained translator state this event can introduce.
    pub retained_growth: usize,
}

pub(crate) const COMPLETION_NOTICE_BYTES: usize = 8192;
// One complete UTF-8 scalar past the notice cap preserves truncation truth.
pub(crate) const COMPLETION_SOURCE_TEXT_BYTES: usize = COMPLETION_NOTICE_BYTES + 4;

pub(crate) const COMPLETION_RESOURCE_ERROR: &str = "content budget exceeded";

type Estimate = dyn Fn(&SessionEvent, usize) -> EventProcessingEstimate + Send + Sync;
#[derive(Default)]
struct Retained {
    live: usize,
    pending: usize,
}

pub struct EventProcessingAdmission {
    budget: Arc<ContentBudget>,
    retained: Mutex<Retained>,
    estimate: Box<Estimate>,
    _metadata: ContentReservation,
}
impl std::fmt::Debug for EventProcessingAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventProcessingAdmission")
            .finish_non_exhaustive()
    }
}
impl EventProcessingAdmission {
    pub fn new<F>(budget: Arc<ContentBudget>, estimate: F) -> Result<Arc<Self>, BudgetExceeded>
    where
        F: Fn(&SessionEvent, usize) -> EventProcessingEstimate + Send + Sync + 'static,
    {
        let metadata = budget.try_reserve(
            0,
            std::mem::size_of::<Self>()
                + std::mem::size_of::<F>()
                + 2 * std::mem::size_of::<usize>(),
        )?;
        Ok(Arc::new(Self {
            budget,
            retained: Mutex::new(Retained::default()),
            estimate: Box::new(estimate),
            _metadata: metadata,
        }))
    }
    pub(crate) fn terminal_bytes(&self, event: &SessionEvent) -> usize {
        (self.estimate)(event, 0).workspace_bytes
    }
    pub(crate) fn prepare_completion(
        &self,
        prompt_id: &str,
    ) -> Result<Arc<ContentWorkspace>, BudgetExceeded> {
        // Temporary schema sample is paid before copying the known prompt id.
        let _sample = self.budget.try_reserve(
            0,
            std::mem::size_of::<SessionEvent>() + prompt_id.len() + COMPLETION_RESOURCE_ERROR.len(),
        )?;
        let event = SessionEvent::TurnEnded {
            prompt_id: prompt_id.to_owned(),
            outcome: super::TurnOutcome::Error {
                message: COMPLETION_RESOURCE_ERROR.to_owned(),
            },
        };
        let estimate = (self.estimate)(&event, 0);
        ContentWorkspace::reserve_with_items(
            &self.budget,
            1,
            estimate
                .workspace_bytes
                .saturating_add(prompt_id.len())
                .saturating_add(COMPLETION_RESOURCE_ERROR.len())
                .saturating_add(std::mem::size_of::<SessionEvent>())
                .saturating_add(COMPLETION_SOURCE_TEXT_BYTES),
        )
    }
    /// Publish actual state replacement before retiring its source token. Each
    /// consumer supplies its own previous value; there is no keyed side table.
    pub fn replace_retained(&self, previous: usize, current: usize) {
        let mut retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        retained.live = retained
            .live
            .checked_sub(previous)
            .expect("retained owner")
            .saturating_add(current);
    }
    pub(crate) fn prepare(
        self: &Arc<Self>,
        event: &SessionEvent,
    ) -> Result<Option<ProcessingClaim>, BudgetExceeded> {
        let mut retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        let estimate = (self.estimate)(event, retained.live.saturating_add(retained.pending));
        if estimate.workspace_bytes == 0 && estimate.retained_growth == 0 {
            return Ok(None);
        }
        let metadata = self
            .budget
            .try_reserve(0, std::mem::size_of::<ProcessingClaim>())?;
        let workspace = ContentWorkspace::reserve(&self.budget, estimate.workspace_bytes)?;
        retained.pending = retained.pending.saturating_add(estimate.retained_growth);
        Ok(Some(ProcessingClaim {
            admission: Some(self.clone()),
            growth: estimate.retained_growth,
            workspace,
            _metadata: Some(metadata),
            completion: None,
        }))
    }
}

/// Stable projection identity and the parent's estimator, without retaining a
/// manager or actor. Epoch, generation and turn remain exact-token authority.
pub struct ChildCompletionAdmission {
    processing: Arc<EventProcessingAdmission>,
    agent_id: String,
    native_id: String,
    _metadata: ContentReservation,
}
impl std::fmt::Debug for ChildCompletionAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildCompletionAdmission")
            .finish_non_exhaustive()
    }
}
impl ChildCompletionAdmission {
    pub(crate) fn new(
        processing: Arc<EventProcessingAdmission>,
        agent_id: &str,
        native_id: &str,
    ) -> Result<Arc<Self>, BudgetExceeded> {
        let metadata = processing.budget.try_reserve(
            0,
            std::mem::size_of::<Self>()
                + 2 * std::mem::size_of::<usize>()
                + agent_id.len()
                + native_id.len(),
        )?;
        Ok(Arc::new(Self {
            processing,
            agent_id: agent_id.to_owned(),
            native_id: native_id.to_owned(),
            _metadata: metadata,
        }))
    }
    fn wrapper_bytes(&self, prompt_id: &str) -> usize {
        std::mem::size_of::<SessionEvent>()
            .saturating_add(self.agent_id.len())
            .saturating_add(self.native_id.len().saturating_mul(2))
            .saturating_add(prompt_id.len())
    }
    fn wrap(&self, event: SessionEvent, prompt_id: &str, epoch: u64) -> SessionEvent {
        SessionEvent::SubagentTranscript {
            agent_id: self.agent_id.clone(),
            generation: 0,
            written: None,
            source: Some(protocol::DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: self.native_id.clone(),
                    executor_id: Some(self.native_id.clone()),
                    turn_id: Some(prompt_id.to_owned()),
                },
                history_epoch: epoch,
            }),
            event: Box::new(event),
        }
    }
    pub(crate) fn prepare_completion(
        &self,
        prompt_id: &str,
        epoch: u64,
    ) -> Result<Arc<ContentWorkspace>, BudgetExceeded> {
        let source_bytes = prompt_id.len().saturating_add(COMPLETION_SOURCE_TEXT_BYTES);
        let sample_bytes = self.wrapper_bytes(prompt_id).saturating_add(source_bytes);
        // The finite maximum notice sample is paid before any owned strings or
        // outer Box are built. No private configuration enters this sample.
        let sample_guard = self.processing.budget.try_reserve(0, sample_bytes)?;
        let event = self.wrap(
            SessionEvent::TurnEnded {
                prompt_id: prompt_id.to_owned(),
                outcome: super::TurnOutcome::Completed {
                    final_text: "x".repeat(COMPLETION_SOURCE_TEXT_BYTES),
                },
            },
            prompt_id,
            epoch,
        );
        let processing = self.processing.terminal_bytes(&event);
        drop(event);
        drop(sample_guard);
        // Two live source payloads: the child event and its parent envelope.
        // The outer envelope owns one Box and its own stable source IDs.
        ContentWorkspace::reserve_with_items(
            &self.processing.budget,
            2,
            processing
                .saturating_add(source_bytes)
                .saturating_add(sample_bytes),
        )
    }
    pub(crate) fn terminal_bytes(
        &self,
        event: &SessionEvent,
        epoch: u64,
        workspace: &Arc<ContentWorkspace>,
    ) -> Result<usize, BudgetExceeded> {
        let prompt_id = match event {
            SessionEvent::TurnEnded { prompt_id, .. }
            | SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } => prompt_id,
            _ => unreachable!("completion event"),
        };
        let source_bytes = super::events::event_payload_bytes(event);
        let sample_bytes = self.wrapper_bytes(prompt_id).saturating_add(source_bytes);
        workspace.ensure_available(sample_bytes)?;
        let sample_guard = workspace.take(0, sample_bytes)?;
        let sample = self.wrap(event.clone(), prompt_id, epoch);
        let processing = self.processing.terminal_bytes(&sample);
        drop(sample);
        drop(sample_guard);
        // prepare_reliable adds the child's own source bytes separately.
        Ok(processing.saturating_add(sample_bytes))
    }
}

/// One actual translator/state owner. Replacement removes its old footprint;
/// completed compaction summaries do not become permanent historical claims.
#[derive(Default, Debug)]
pub struct EventRetainedOwner {
    admission: std::sync::Weak<EventProcessingAdmission>,
    bytes: usize,
}
impl EventRetainedOwner {
    pub fn new(admission: Option<Arc<EventProcessingAdmission>>) -> Self {
        Self {
            admission: admission.as_ref().map(Arc::downgrade).unwrap_or_default(),
            bytes: 0,
        }
    }
    pub fn replace(&mut self, bytes: usize) {
        if let Some(admission) = self.admission.upgrade() {
            admission.replace_retained(self.bytes, bytes);
        }
        self.bytes = bytes;
    }
}
impl Drop for EventRetainedOwner {
    fn drop(&mut self) {
        self.replace(0);
    }
}

pub(crate) struct ProcessingClaim {
    pub(crate) admission: Option<Arc<EventProcessingAdmission>>,
    pub(crate) growth: usize,
    pub(crate) workspace: Arc<ContentWorkspace>,
    pub(crate) _metadata: Option<ContentReservation>,
    pub(crate) completion: Option<super::events::CompletionLease>,
}
impl Drop for ProcessingClaim {
    fn drop(&mut self) {
        if let Some(admission) = &self.admission {
            let mut retained = admission.retained.lock().unwrap_or_else(|e| e.into_inner());
            retained.pending = retained
                .pending
                .checked_sub(self.growth)
                .expect("exact source claim");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session_event_channel, EventDeliveryPolicy};
    #[tokio::test]
    async fn prepared_notification_is_owned_before_commit_and_needs_no_new_quota() {
        let budget = ContentBudget::new(100, 32768);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_bytes: 256,
                retained_growth: 32,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot().bytes;
        let abandoned = tx
            .prepare_event(SessionEvent::TextDelta {
                text: "not committed".into(),
            })
            .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        drop(abandoned);
        assert_eq!(budget.snapshot().bytes, baseline);
        assert_eq!(admission.retained.lock().unwrap().pending, 0);
        let prepared = tx
            .prepare_event(SessionEvent::TextDelta {
                text: "committed".into(),
            })
            .unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        prepared.send().unwrap();
        assert!(
            matches!(rx.recv().await, Some(SessionEvent::TextDelta { text }) if text == "committed")
        );
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        rx.finish_write_token(rx.last_write_token().unwrap());
        assert_eq!(admission.retained.lock().unwrap().pending, 0);
        drop(pressure);
        drop(rx);
        drop(tx);
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[tokio::test]
    async fn claims_follow_exact_tokens_and_rejection_leaves_no_growth() {
        let budget = ContentBudget::new(100, 32768);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, retained| EventProcessingEstimate {
                workspace_bytes: 256 + retained,
                retained_growth: 32,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.send(SessionEvent::TextDelta {
            text: "first".into(),
        })
        .unwrap();
        tx.send(SessionEvent::TextDelta {
            text: "second".into(),
        })
        .unwrap();
        assert_eq!(admission.retained.lock().unwrap().pending, 64);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        assert!(tx
            .send(SessionEvent::TextDelta {
                text: "rejected".into()
            })
            .is_err());
        assert_eq!(admission.retained.lock().unwrap().pending, 64);
        drop(pressure);
        rx.recv().await.unwrap();
        let first = rx.last_write_token().unwrap();
        rx.recv().await.unwrap();
        let second = rx.last_write_token().unwrap();
        let workspace = rx.processing_workspace(Some(second)).unwrap();
        let owner = protocol::with_content_workspace(Some(workspace.clone()), async {
            budget.try_reserve(1, 128).unwrap()
        })
        .await;
        let mut retained = EventRetainedOwner::new(Some(admission.clone()));
        retained.replace(10);
        retained.replace(7);
        assert_eq!(admission.retained.lock().unwrap().live, 7);
        rx.finish_write_token(second);
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        rx.finish_write_token(second);
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        rx.finish_write_token(first);
        assert_eq!(admission.retained.lock().unwrap().pending, 0);
        retained.replace(0);
        assert_eq!(admission.retained.lock().unwrap().live, 0);
        drop(retained);
        drop(workspace);
        drop(rx);
        drop(tx);
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 128);
        drop(owner);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use crate::{session_event_channel, EventDeliveryPolicy, TurnOutcome};
    #[tokio::test]
    async fn completion_detail_preserves_class_and_normal_text_before_resource_fallback() {
        for rejected in [false, true] {
            for oversized in [false, true] {
                let budget = ContentBudget::new(8, 64 * 1024);
                let admission =
                    EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                        workspace_bytes: 1024,
                        retained_growth: 0,
                    })
                    .unwrap();
                let (tx, mut rx) = session_event_channel();
                let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
                    budget.clone(),
                    admission.clone(),
                ));
                tx.prepare_completion("detail").unwrap().commit();
                tx.set_turn_generation("detail", 5);
                let state = budget.snapshot();
                let pressure = budget
                    .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
                    .unwrap();
                let message = if oversized {
                    "detail".repeat(32 * 1024)
                } else {
                    "normal provider detail".to_owned()
                };
                let outcome = if rejected {
                    TurnOutcome::RejectedInteraction {
                        code: -32017,
                        message: message.clone(),
                    }
                } else {
                    TurnOutcome::Error {
                        message: message.clone(),
                    }
                };
                tx.send_turn_ended("detail", &outcome).unwrap();
                let SessionEvent::TurnEnded {
                    outcome: actual, ..
                } = rx.recv().await.unwrap()
                else {
                    panic!("terminal")
                };
                let expected = if oversized {
                    COMPLETION_RESOURCE_ERROR.to_owned()
                } else {
                    message.clone()
                };
                assert_eq!(
                    actual,
                    if rejected {
                        TurnOutcome::RejectedInteraction {
                            code: -32017,
                            message: expected,
                        }
                    } else {
                        TurnOutcome::Error { message: expected }
                    }
                );
                assert_eq!(
                    outcome,
                    if rejected {
                        TurnOutcome::RejectedInteraction {
                            code: -32017,
                            message,
                        }
                    } else {
                        TurnOutcome::Error { message }
                    }
                );
                drop(pressure);
                rx.finish_write();
                drop(rx);
                drop(tx);
                drop(admission);
                assert_eq!(budget.snapshot().bytes, 0);
                assert_eq!(budget.snapshot().items, 0);
            }
        }
    }

    #[tokio::test]
    async fn accepted_completion_keeps_its_source_item_when_items_are_full() {
        let budget = ContentBudget::new(4, 64 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.prepare_completion("accepted").unwrap().commit();
        tx.set_turn_generation("accepted", 1);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        tx.send_turn_ended("accepted", &TurnOutcome::Cancelled)
            .expect("accepted turn owns its terminal source slot before admission");
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::TurnEnded {
                outcome: TurnOutcome::Cancelled,
                ..
            })
        ));
        let token = rx.last_write_token().unwrap();
        let workspace = rx.processing_workspace(Some(token)).unwrap();
        let before = budget.snapshot();
        assert_eq!(before.items, before.max_items);
        drop(pressure);
        rx.finish_write_token(token);
        drop(workspace);
        drop(rx);
        drop(tx);
        drop(admission);
        assert_eq!(budget.snapshot().items, 0);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn completion_funding_rejects_stale_generation_and_holds_exact_written_token() {
        let budget = ContentBudget::new(100, 64 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |event, _| EventProcessingEstimate {
                workspace_bytes: if matches!(event, SessionEvent::TurnEnded { .. }) {
                    1024
                } else {
                    0
                },
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot().bytes;
        let abandoned = tx.prepare_completion("abandoned").unwrap();
        assert!(budget.snapshot().bytes > baseline);
        drop(abandoned);
        assert_eq!(budget.snapshot().bytes, baseline);
        tx.prepare_completion("one").unwrap().commit();
        assert!(tx.prepare_completion("one").is_err());
        tx.set_turn_generation("one", 1);
        let before = budget.snapshot().bytes;
        let stale = tx.scoped_turn("one", 0);
        assert!(
            stale
                .send_turn_ended("one", &TurnOutcome::Cancelled)
                .is_err(),
            "stale generation must not synthesize or borrow a completion owner"
        );
        assert_eq!(budget.snapshot().bytes, before);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let full_text = "界".repeat(6000);
        let outcome = TurnOutcome::Completed {
            final_text: full_text.clone(),
        };
        tx.send_turn_ended("one", &outcome).unwrap();
        let event = rx.recv().await.unwrap();
        let SessionEvent::TurnEnded {
            outcome: TurnOutcome::Completed { final_text },
            ..
        } = event
        else {
            panic!("completed terminal")
        };
        assert_eq!(final_text.len(), 8193);
        assert_eq!(&full_text[..8190], &final_text[..8190]);
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: full_text
            }
        );
        let token = rx.last_write_token().unwrap();
        let workspace = rx.processing_workspace(Some(token)).unwrap();
        let wire = protocol::with_content_workspace(Some(workspace.clone()), async {
            budget.try_reserve(1, 100).unwrap()
        })
        .await;
        assert!(tx.send_turn_ended("one", &TurnOutcome::Cancelled).is_err());
        drop(pressure);
        assert!(budget.snapshot().bytes > baseline);
        rx.finish_write_token(token);
        drop(workspace);
        drop(rx);
        drop(tx);
        drop(stale);
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 100);
        drop(wire);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
