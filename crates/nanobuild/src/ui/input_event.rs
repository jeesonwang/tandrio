use std::path::PathBuf;

#[derive(Debug)]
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
    QueueSteer(String),
    SteerSubmit,
    CyclePermission,
    CtrlC,
    Eof,
    Error(String),
}
