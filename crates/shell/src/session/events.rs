use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use protocol::{ImageSpan, InvocationOutcome, InvocationPhase, SkillInvocationDisplay};
use tokio::sync::mpsc;
use tools::{AgentSnapshotV2, LogAvailability, TerminationReason, ToolDisplayData};

use super::commands::{ExtensionOperationKind, TurnKey, TurnPreparation};
use super::TurnOutcome;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueuedKind {
    Prompt,
    Skill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPromptView {
    pub prompt_id: String,
    pub preview: String,
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
    pub kind: QueuedKind,
    pub inject: bool,
    pub leased: bool,
}

// Tool streaming is a best-effort preview. Bound only those events so terminal
// backpressure cannot starve critical lifecycle and error notifications.
const MAX_PENDING_TOOL_OUTPUT_COST: usize = 256 * 1024;
const TOOL_OUTPUT_EVENT_OVERHEAD: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentEventCorrelation {
    pub root_session_id: String,
    pub parent_session_id: Option<String>,
    pub session_id: String,
    pub agent_path: String,
    pub turn_id: Option<String>,
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOperation {
    Compacting,
    Rewinding,
}

// Changes snapshots stay on `ChangesLedger::subscribe_display`. They are not
// session events, so a diff cannot wake the model or start a turn.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    StreamStarted,
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolCallWriting {
        tool_index: u32,
        name: Option<String>,
    },
    Retrying {
        attempt: u32,
    },
    ToolCallPrepared {
        call_id: String,
        name: String,
        summary: String,
        display: Option<ToolDisplayData>,
    },
    ToolPhaseChanged {
        call_id: String,
        phase: InvocationPhase,
    },
    ToolStarted {
        call_id: String,
        name: String,
        summary: String,
        display: Option<ToolDisplayData>,
    },
    ToolFinished {
        call_id: String,
        name: String,
        ok: bool,
        outcome: InvocationOutcome,
        summary: String,
        preview: String,
        preview_truncated: bool,
        display: Option<ToolDisplayData>,
    },
    TodosUpdated {
        items: Vec<tools::TodoItem>,
        prompt_text: String,
        generation: u64,
    },
    SkillInvocationUpdated {
        prompt_id: String,
        phase: Option<InvocationPhase>,
        outcome: Option<InvocationOutcome>,
        display: Option<SkillInvocationDisplay>,
        error: Option<String>,
    },
    ToolOutputDelta {
        call_id: String,
        name: String,
        text: String,
    },
    Error {
        message: String,
    },
    Notice {
        text: String,
    },
    PromptQueued {
        prompt_id: String,
        preview: String,
    },
    PromptQueueState {
        running_prompt_id: Option<String>,
        running_key: Option<TurnKey>,
        queued: Vec<QueuedPromptView>,
    },
    PromptStarted {
        prompt_id: String,
        text: String,
        skill_name: Option<String>,
    },
    PromptSteered {
        prompt_id: String,
        text: String,
    },
    TurnEnded {
        prompt_id: String,
        outcome: TurnOutcome,
    },
    Usage {
        used_tokens: u64,
    },
    ModelWindows {
        context_window: u64,
        max_completion_tokens: u32,
    },
    OperationStarted {
        operation: SessionOperation,
    },
    OperationFinished {
        operation: SessionOperation,
    },
    CompactionCompleted {
        elapsed: Duration,
        before_tokens: u64,
        after_tokens: u64,
    },
    ImagesOmitted,
    ExtensionOperationUpdated {
        operation_id: String,
        epoch: u64,
        generation: u64,
        kind: ExtensionOperationKind,
        in_flight: bool,
        error: Option<String>,
    },
    McpServersUpdated {
        epoch: u64,
        operation_id: String,
        generation: u64,
        servers: Vec<mcp::McpServerInfo>,
    },
    TurnPreparing {
        prompt_id: String,
        step: TurnPreparation,
    },
    /// Aggregate child status. Child display events travel as `SubagentTranscript`
    /// and are not parent text. Usage stays off this channel.
    SubagentUpdated {
        snapshot: AgentSnapshotV2,
    },
    /// One child display event. The inner event is boxed so it cannot nest directly.
    SubagentTranscript {
        correlation: AgentEventCorrelation,
        event: Box<SessionEvent>,
    },
    TaskStarted {
        session_id: String,
        task_id: String,
        tool_call_id: Option<String>,
        command: String,
        description: Option<String>,
        cwd: Option<String>,
        started_at_ms: u64,
        correlation: Option<AgentEventCorrelation>,
    },
    TaskCompleted {
        session_id: String,
        task_id: String,
        tool_call_id: Option<String>,
        label: String,
        duration_ms: u64,
        termination: TerminationReason,
        output_drain_incomplete: bool,
        cleanup_unconfirmed: bool,
        log_availability: LogAvailability,
        summary: String,
        correlation: Option<AgentEventCorrelation>,
    },
    BackgroundWakeStarted {
        turn_id: String,
        task_ids: Vec<String>,
    },
    ForegroundBashSpawned {
        call_id: String,
    },
    ForegroundBashCleared {
        call_id: String,
    },
}

impl SessionEvent {
    pub fn tool_finished(
        call_id: impl Into<String>,
        name: impl Into<String>,
        outcome: InvocationOutcome,
        summary: impl Into<String>,
        preview: impl Into<String>,
        preview_truncated: bool,
        display: Option<ToolDisplayData>,
    ) -> Self {
        let ok = outcome == InvocationOutcome::Succeeded;
        Self::ToolFinished {
            call_id: call_id.into(),
            name: name.into(),
            ok,
            outcome,
            summary: summary.into(),
            preview: preview.into(),
            preview_truncated,
            display,
        }
    }
}

#[derive(Clone)]
pub struct SessionEventSender {
    tx: mpsc::UnboundedSender<SessionEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    max_pending_tool_output_cost: usize,
}

/// Observers can publish while the actor is alive without keeping its stream open.
#[derive(Clone)]
pub(crate) struct WeakSessionEventSender {
    tx: mpsc::WeakUnboundedSender<SessionEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    max_pending_tool_output_cost: usize,
}

pub struct SessionEventReceiver {
    rx: mpsc::UnboundedReceiver<SessionEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
}

pub fn session_event_channel() -> (SessionEventSender, SessionEventReceiver) {
    session_event_channel_with_limit(MAX_PENDING_TOOL_OUTPUT_COST)
}

fn session_event_channel_with_limit(
    max_pending_tool_output_cost: usize,
) -> (SessionEventSender, SessionEventReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let pending_tool_output_cost = Arc::new(AtomicUsize::new(0));
    (
        SessionEventSender {
            tx,
            pending_tool_output_cost: pending_tool_output_cost.clone(),
            max_pending_tool_output_cost,
        },
        SessionEventReceiver {
            rx,
            pending_tool_output_cost,
        },
    )
}

impl SessionEventSender {
    pub(crate) fn downgrade(&self) -> WeakSessionEventSender {
        WeakSessionEventSender {
            tx: self.tx.downgrade(),
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn send(&self, event: SessionEvent) -> Result<(), mpsc::error::SendError<SessionEvent>> {
        let cost = tool_output_cost(&event);
        if cost > 0 && !self.reserve_tool_output(cost) {
            return Ok(());
        }
        match self.tx.send(event) {
            Ok(()) => Ok(()),
            Err(error) => {
                if cost > 0 {
                    self.pending_tool_output_cost
                        .fetch_sub(cost, Ordering::AcqRel);
                }
                Err(error)
            }
        }
    }

    fn reserve_tool_output(&self, cost: usize) -> bool {
        self.pending_tool_output_cost
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                pending
                    .checked_add(cost)
                    .filter(|next| *next <= self.max_pending_tool_output_cost)
            })
            .is_ok()
    }
}

impl WeakSessionEventSender {
    #[allow(clippy::result_large_err)]
    pub(crate) fn send(
        &self,
        event: SessionEvent,
    ) -> Result<(), mpsc::error::SendError<SessionEvent>> {
        let Some(tx) = self.tx.upgrade() else {
            return Err(mpsc::error::SendError(event));
        };
        SessionEventSender {
            tx,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
        }
        .send(event)
    }
}

impl SessionEventReceiver {
    pub async fn recv(&mut self) -> Option<SessionEvent> {
        let event = self.rx.recv().await?;
        self.release_tool_output(&event);
        Some(event)
    }

    pub fn try_recv(&mut self) -> Result<SessionEvent, mpsc::error::TryRecvError> {
        let event = self.rx.try_recv()?;
        self.release_tool_output(&event);
        Ok(event)
    }

    fn release_tool_output(&self, event: &SessionEvent) {
        let cost = tool_output_cost(event);
        if cost > 0 {
            self.pending_tool_output_cost
                .fetch_sub(cost, Ordering::AcqRel);
        }
    }
}

fn tool_output_cost(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::ToolOutputDelta { text, .. } => {
            text.len().saturating_add(TOOL_OUTPUT_EVENT_OVERHEAD)
        }
        _ => 0,
    }
}

#[derive(Debug)]
pub enum SubscribeError {
    AlreadySubscribed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn weak_observer_does_not_keep_the_event_stream_open() {
        let (tx, mut rx) = session_event_channel();
        let observer = tx.downgrade();
        observer
            .send(SessionEvent::Notice {
                text: "live".into(),
            })
            .unwrap();
        drop(tx);
        assert!(matches!(rx.recv().await, Some(SessionEvent::Notice { text }) if text == "live"));
        assert!(tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .unwrap()
            .is_none());
        assert!(observer
            .send(SessionEvent::Notice {
                text: "stopped".into()
            })
            .is_err());
    }

    #[tokio::test]
    async fn pending_tool_output_is_bounded_and_capacity_recovers() {
        let (tx, mut rx) = session_event_channel_with_limit(70);
        tx.send(SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "1234".into(),
        })
        .unwrap();
        tx.send(SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "drop".into(),
        })
        .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::ToolOutputDelta { text, .. }) if text == "1234"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        tx.send(SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "again".into(),
        })
        .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::ToolOutputDelta { text, .. }) if text == "again"
        ));
    }
}
