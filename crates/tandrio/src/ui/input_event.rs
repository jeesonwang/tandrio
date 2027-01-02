use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use protocol::ImageSpan;

use crate::settings_menu::SettingId;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerDraft {
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
    /// Highest image chip number issued in this draft. Deleting a chip does not lower it.
    pub image_counter: usize,
}

pub(crate) fn image_chip_text(number: usize) -> String {
    format!("[Image #{number}]")
}

pub(crate) fn image_display_high_water(spans: &[ImageSpan]) -> usize {
    spans
        .iter()
        .filter_map(|span| image_display_number(&span.placeholder))
        .max()
        .unwrap_or(0)
}

pub(crate) fn image_display_number(placeholder: &str) -> Option<usize> {
    let rest = placeholder.strip_prefix("[Image #")?.strip_suffix(']')?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submission {
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
    pub command_text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueEditThen {
    None,
    Defer,
    Steer,
}

/// User intent emitted by the interactive permission approval card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionAction {
    /// Approve the current tool call once.
    AllowOnce,
    /// Approve the permission grant scope for the remainder of the session.
    AllowSession,
    /// Deny the current tool call.
    Deny,
    /// Enter inline denial guidance editing mode on the active card.
    EditGuidance,
    /// Return from inline guidance editing back to the option choices.
    CancelGuidance,
    /// Deny the call and submit follow-up guidance text for the next turn.
    SubmitGuidance(String),
}

/// User intent emitted by the interactive question card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionAction {
    Submit(Vec<tools::interaction::QuestionAnswer>),
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// An ordinary input line. To capture a permission answer, use
    /// [`crate::InteractivePermission::capture_line`] at the input producer.
    Line(String),
    /// Fully qualified picker identities bypass the textual slash command grammar.
    PickModel(String),
    /// None explicitly clears the role. A model named "none" is a valid selection.
    PickSmallModel(Option<String>),
    /// A line captured for a particular presented permission prompt.
    PermissionLine {
        prompt_id: uuid::Uuid,
        line: String,
    },
    /// A typed permission action captured for a particular presented permission prompt.
    PermissionAction {
        prompt_id: uuid::Uuid,
        action: PermissionAction,
    },
    /// User response to a presented `ask_user` interactive question card.
    QuestionAction {
        prompt_id: uuid::Uuid,
        action: QuestionAction,
    },
    ComposerSubmit(Submission),
    ResumeSession(PathBuf),
    DeleteListedSession(PathBuf),
    LoadResumePreview(super::overlay::ResumePreviewRequest),
    RewindConfirm {
        target: u64,
    },
    RewindCancel,
    DeleteConfirm,
    DeleteCancel,
    NewSessionDecision(Option<super::overlay::NewSessionChoice>),
    ForkConfirm {
        kind: super::overlay::WorktreeChoiceKind,
        worktree: bool,
        remember: Option<crate::config::WorktreePreference>,
        title: Option<String>,
    },
    ForkCancel,
    McpsReconnect {
        server: String,
    },
    AddMcpServer {
        name: String,
        url: String,
    },
    CreateSkill {
        name: String,
        instructions: String,
    },
    SkillsReload,
    SkillsToggle {
        name: String,
    },
    QueueRemove(String),
    QueueReorder {
        prompt_id: String,
        delta: i32,
    },
    QueueTake(String),
    QueueBeginEdit(String),
    QueueAbortEdit {
        drain: bool,
    },
    QueueEdit {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        then: QueueEditThen,
    },
    QueueSendNow {
        prompt_id: String,
        running_id: String,
    },
    QueueSteer(String),
    SteerSubmit,
    QueueSubmit,
    /// Captured on Enter in the root composer. Never synthesized from a
    /// message, a queued prompt, or a generic input line.
    CloseCompletedSubagent {
        root_session_id: String,
        session_id: String,
    },
    SubagentSubmit {
        root_session_id: String,
        session_id: String,
        agent_path: String,
        expected_turn_id: Option<String>,
        draft_generation: u64,
        submission: Submission,
    },
    SubagentSkillInvoke {
        root_session_id: String,
        session_id: String,
        agent_path: String,
        expected_turn_id: Option<String>,
        draft_generation: u64,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
    },
    SubagentCancel {
        root_session_id: String,
        session_id: String,
        agent_path: String,
        expected_turn_id: Option<String>,
    },
    SubagentCopy {
        session_id: String,
        agent_path: String,
        last_only: bool,
    },
    CyclePermission,
    CycleSetting(SettingId),
    SelectSetting(crate::settings_menu::SettingChoice),
    OpenChanges,
    OpenTasks,
    TasksSelectPage {
        owner_session_id: Option<String>,
        task_id: String,
        offset: u64,
    },
    TasksKill {
        owner_session_id: Option<String>,
        task_id: String,
    },
    CtrlC {
        queue_edit_aborted: bool,
        editing_prompt_id: Option<String>,
        edit_stash: Option<ComposerDraft>,
    },
    Eof,
    Error(String),
}

/// Capacity of the normal input queue feeding one session UI.
pub const SESSION_INPUT_CHANNEL_CAPACITY: usize = 64;
const SESSION_INPUT_CONTROL_CAPACITY: usize = 8;

struct QueuedInput {
    event: InputEvent,
    control: bool,
    // Deferred input still counts against its lane until it is delivered.
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
struct InputSlots {
    normal: Arc<Semaphore>,
    control: Arc<Semaphore>,
}

/// One FIFO with separate capacity reserved for interrupt and exit events.
#[derive(Clone)]
pub struct InputEventSender {
    tx: mpsc::Sender<QueuedInput>,
    slots: InputSlots,
}

pub struct InputEventReceiver {
    rx: mpsc::Receiver<QueuedInput>,
    slots: InputSlots,
    deferred: VecDeque<QueuedInput>,
}

pub fn input_event_channel() -> (InputEventSender, InputEventReceiver) {
    let slots = InputSlots {
        normal: Arc::new(Semaphore::new(SESSION_INPUT_CHANNEL_CAPACITY)),
        control: Arc::new(Semaphore::new(SESSION_INPUT_CONTROL_CAPACITY)),
    };
    let (tx, rx) = mpsc::channel(SESSION_INPUT_CHANNEL_CAPACITY + SESSION_INPUT_CONTROL_CAPACITY);
    (
        InputEventSender {
            tx,
            slots: slots.clone(),
        },
        InputEventReceiver {
            rx,
            slots,
            deferred: VecDeque::new(),
        },
    )
}

impl Drop for InputEventReceiver {
    fn drop(&mut self) {
        self.slots.normal.close();
        self.slots.control.close();
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Both public send methods return the original InputEvent by value for retry"
)]
impl InputEventSender {
    fn is_control(event: &InputEvent) -> bool {
        matches!(
            event,
            InputEvent::CtrlC { .. } | InputEvent::Eof | InputEvent::Error(_)
        ) || matches!(
            event,
            InputEvent::Line(line)
                if matches!(
                    crate::input::parse_input(line),
                    crate::input::ParsedInput::Slash(crate::input::SlashCommand::Exit)
                )
        )
    }

    fn lane(&self, control: bool) -> Arc<Semaphore> {
        Arc::clone(if control {
            &self.slots.control
        } else {
            &self.slots.normal
        })
    }

    fn enqueue(
        &self,
        event: InputEvent,
        control: bool,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), InputEvent> {
        // The two permit limits sum to channel capacity, so a reserved event
        // always fits unless the receiver has already closed.
        self.tx
            .try_send(QueuedInput {
                event,
                control,
                _permit: permit,
            })
            .map_err(|error| error.into_inner().event)
    }

    /// Try to enqueue an event without dropping it. A full queue returns the event.
    pub fn send(&self, event: InputEvent) -> Result<(), InputEvent> {
        let control = Self::is_control(&event);
        let Ok(permit) = self.lane(control).try_acquire_owned() else {
            return Err(event);
        };
        self.enqueue(event, control, permit)
    }

    /// Wait for bounded queue capacity and enqueue an event without dropping it.
    pub async fn send_async(&self, event: InputEvent) -> Result<(), InputEvent> {
        let control = Self::is_control(&event);
        let Ok(permit) = self.lane(control).acquire_owned().await else {
            return Err(event);
        };
        self.enqueue(event, control, permit)
    }
}

impl InputEventReceiver {
    pub async fn recv(&mut self) -> Option<InputEvent> {
        if let Some(input) = self.deferred.pop_front() {
            return Some(input.event);
        }
        self.rx.recv().await.map(|input| input.event)
    }

    /// Only bypass earlier input when the route queue cannot accept more.
    pub async fn recv_control(&mut self) -> Option<InputEvent> {
        while let Some(input) = self.rx.recv().await {
            if input.control {
                return Some(input.event);
            }
            self.deferred.push_back(input);
        }
        if self.deferred.is_empty() {
            return None;
        }
        // Let the pending route receipt wake the event loop to drain input.
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exit_respects_fifo_unless_the_route_queue_is_blocked() {
        let (tx, mut rx) = input_event_channel();
        tx.send(InputEvent::CyclePermission).unwrap();
        tx.send(InputEvent::Line("/exit".into())).unwrap();
        assert!(matches!(rx.recv().await, Some(InputEvent::CyclePermission)));
        assert!(matches!(rx.recv().await, Some(InputEvent::Line(line)) if line == "/exit"));

        for i in 0..SESSION_INPUT_CHANNEL_CAPACITY {
            tx.send(InputEvent::Line(i.to_string())).unwrap();
        }
        tx.send(InputEvent::Eof).unwrap();
        assert!(matches!(rx.recv_control().await, Some(InputEvent::Eof)));
        assert!(tx.send(InputEvent::CyclePermission).is_err());
        drop(tx);
        for i in 0..SESSION_INPUT_CHANNEL_CAPACITY {
            assert!(
                matches!(rx.recv().await, Some(InputEvent::Line(line)) if line == i.to_string())
            );
        }
        assert!(rx.recv().await.is_none());
    }
}
