use std::path::PathBuf;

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
    Decline,
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// An ordinary input line. To capture a permission answer, use
    /// [`crate::InteractivePermission::capture_line`] at the input producer.
    Line(String),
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
    BackgroundActiveBash,
    BackgroundSubagentBash {
        root_session_id: String,
        session_id: String,
    },
    CtrlC {
        queue_edit_aborted: bool,
        editing_prompt_id: Option<String>,
        edit_stash: Option<ComposerDraft>,
    },
    Eof,
    Error(String),
}
