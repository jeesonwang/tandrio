use std::path::PathBuf;

use protocol::ImageSpan;

use crate::settings_menu::SettingId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerDraft {
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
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
    SendNow,
    Steer,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InputEvent {
    Line(String),
    ComposerSubmit(Submission),
    ResumeSession(PathBuf),
    DeleteListedSession(PathBuf),
    RewindConfirm {
        target: u64,
    },
    RewindCancel,
    DeleteConfirm,
    DeleteCancel,
    McpsReconnect {
        server: String,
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
    QueueSendNow(String),
    QueueSteer(String),
    SteerSubmit,
    CyclePermission,
    CycleSetting(SettingId),
    CtrlC {
        queue_edit_aborted: bool,
        editing_prompt_id: Option<String>,
        edit_stash: Option<ComposerDraft>,
    },
    Eof,
    Error(String),
}
