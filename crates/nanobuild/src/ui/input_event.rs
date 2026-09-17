use std::path::PathBuf;

pub enum InputEvent {
    Line(String),
    ResumeSession(PathBuf),
    DeleteListedSession(PathBuf),
    RewindConfirm { target: u64 },
    RewindCancel,
    DeleteConfirm,
    DeleteCancel,
    McpsReconnect { server: String },
    SkillsReload,
    SkillsToggle { name: String },
    QueueRemove(String),
    QueueReorder { prompt_id: String, delta: i32 },
    QueueTake(String),
    QueueSendNow(String),
    CyclePermission,
    CtrlC,
    Eof,
    Error(String),
}
