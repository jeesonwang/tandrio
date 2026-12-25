use crate::settings_menu::SettingsSnapshot;
use std::sync::Arc;

use super::snapshots::{
    McpsServerSnapshot, RewindPick, RoleCatalogItem, SessionPickerEntry, SkillsOverlayItem,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayCommand {
    Open(OverlayOpen),
    Refresh(OverlayRefresh),
    Close(OverlayKind),
    CloseAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Help,
    Resume,
    Mcps,
    Skills,
    Copy,
    Status,
    Worktrees,
    Context,
    Subagents,
    Agents,
    Model,
    Effort,
    Permissions,
    Fork,
    Rename,
    Queue,
    Rewind,
    Delete,
    NewSessionConfirm,
    Settings,
    Tasks,
    Changes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAck {
    Hosted,
    Unhosted,
}

/// Group membership is independent of the displayed labels and their translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusSection {
    Session,
    Model,
    Workspace,
    Diagnostics,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusKey {
    Session,
    Permission,
    Requested,
    FollowUp,
    Model,
    Thinking,
    Input,
    MaxOutput,
    SmallModel,
    Cwd,
    Trust,
    Endpoint,
    PromptCache,
    Notification(String),
}

impl StatusKey {
    pub fn section(&self) -> StatusSection {
        match self {
            Self::Session | Self::Permission | Self::Requested | Self::FollowUp => {
                StatusSection::Session
            }
            Self::Model | Self::Thinking | Self::Input | Self::MaxOutput | Self::SmallModel => {
                StatusSection::Model
            }
            Self::Cwd | Self::Trust => StatusSection::Workspace,
            Self::Endpoint | Self::PromptCache | Self::Notification(_) => {
                StatusSection::Diagnostics
            }
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Session => "session",
            Self::Permission => "permission",
            Self::Requested => "requested",
            Self::FollowUp => "follow-up",
            Self::Model => "model",
            Self::Thinking => "thinking",
            Self::Input => "input",
            Self::MaxOutput => "max output",
            Self::SmallModel => "small model",
            Self::Cwd => "cwd",
            Self::Trust => "workspace trust",
            Self::Endpoint => "endpoint",
            Self::PromptCache => "prompt cache",
            Self::Notification(label) => label,
        }
    }
}

pub type StatusLine = (StatusKey, String);

/// One row in the `/model` card. `token` is what Enter submits; the card paints `model_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerEntry {
    pub context_window: Option<u64>,
    pub token: String,
    pub model_id: String,
    /// Empty omits the bracket. Otherwise the row ends with `[provider]`.
    pub provider: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResumePage {
    #[default]
    Sessions,
    Headless,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeScanStatus {
    Batch(Vec<SessionPickerEntry>),
    Finished { unreadable: usize },
    DirectoryError(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeScanUpdate {
    pub generation: u64,
    pub status: ResumeScanStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumePreviewRequest {
    pub generation: u64,
    pub session_id: String,
    pub request_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeOverlayUpdate {
    Scan(ResumeScanUpdate),
    Preview {
        request: ResumePreviewRequest,
        result: Result<Vec<chat::TranscriptPreviewLine>, String>,
    },
    Reset {
        generation: u64,
        scanning: bool,
        entries: Vec<SessionPickerEntry>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeChoiceKind {
    Fork,
    New,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeStatus {
    Clean,
    Modified,
    Unverifiable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeRow {
    pub name: String,
    pub status: WorktreeStatus,
    pub locked: bool,
    pub sessions: usize,
    pub details: String,
}

/// The worktree choice stays tied to the session that displayed the warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSessionChoice {
    pub source_session_id: String,
    pub worktree: bool,
    pub remember: Option<crate::config::WorktreePreference>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayOpen {
    Help {
        session_id: String,
    },
    Resume {
        generation: u64,
        scanning: bool,
        entries: Vec<SessionPickerEntry>,
    },
    Mcps {
        servers: Vec<McpsServerSnapshot>,
    },
    Skills {
        items: Vec<SkillsOverlayItem>,
    },
    Copy {
        items: Vec<String>,
    },
    Worktrees {
        lines: Vec<WorktreeRow>,
    },
    Context {
        report: Arc<shell::ContextReport>,
    },
    Status {
        lines: Vec<StatusLine>,
    },
    Subagents,
    Agents {
        roles: Vec<RoleCatalogItem>,
    },
    Model {
        current: String,
        small: Option<String>,
        entries: Vec<ModelPickerEntry>,
    },
    Effort {
        current: String,
        levels: Vec<String>,
    },
    Permissions {
        current: shell::PermissionMode,
        configured: shell::PermissionMode,
    },
    Fork {
        kind: WorktreeChoiceKind,
        title: Option<String>,
        dirty: bool,
    },
    Rename {
        initial: String,
    },
    Queue,
    RewindPicker {
        points: Vec<RewindPick>,
    },
    /// `/rewind` opens the picker. Tests still construct this to open the confirm card.
    #[cfg_attr(not(test), allow(dead_code))]
    RewindConfirm {
        target: u64,
        preview: String,
    },
    Delete,
    NewSessionConfirm(NewSessionChoice),
    Settings {
        snapshot: SettingsSnapshot,
    },
    Tasks {
        tasks: Vec<tools::TaskRecordSnapshot>,
    },
    Changes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayRefresh {
    Mcps {
        servers: Vec<McpsServerSnapshot>,
    },
    Skills {
        items: Vec<SkillsOverlayItem>,
    },
    Resume(ResumeOverlayUpdate),
    Model {
        current: String,
        small: Option<String>,
        entries: Vec<ModelPickerEntry>,
    },
    Settings {
        snapshot: SettingsSnapshot,
    },
    Tasks {
        tasks: Vec<tools::TaskRecordSnapshot>,
    },
    TaskLogError {
        owner_session_id: Option<String>,
        task_id: String,
        offset: u64,
        message: String,
    },
    TaskLogPage {
        owner_session_id: Option<String>,
        page: tools::TaskLogPage,
    },
}
