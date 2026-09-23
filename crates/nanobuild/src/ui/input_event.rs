use std::path::PathBuf;

use crate::settings_menu::SettingId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueEditThen {
    None,
    SendNow,
    Steer,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InputEvent {
    Line(String),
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
        edit_stash: Option<String>,
    },
    Eof,
    Error(String),
}
