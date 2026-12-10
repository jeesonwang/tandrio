use crate::settings_menu::SettingsSnapshot;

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
    Subagents,
    Agents,
    Model,
    Effort,
    Fork,
    Rename,
    Queue,
    Rewind,
    Delete,
    Settings,
    Tasks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAck {
    Hosted,
    Unhosted,
}

/// One row in the `/model` card. `token` is what Enter submits; the card paints `model_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerEntry {
    pub token: String,
    pub model_id: String,
    /// Empty omits the bracket. Otherwise the row ends with `[provider]`.
    pub provider: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayOpen {
    Help {
        session_id: String,
    },
    Resume {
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
    Status {
        lines: Vec<(String, String)>,
    },
    Subagents,
    Agents {
        roles: Vec<RoleCatalogItem>,
    },
    Model {
        current: String,
        entries: Vec<ModelPickerEntry>,
    },
    Effort {
        current: String,
        levels: Vec<String>,
    },
    Fork {
        title: Option<String>,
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
    Settings {
        snapshot: SettingsSnapshot,
    },
    Tasks {
        tasks: Vec<tools::TaskRecordSnapshot>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayRefresh {
    Mcps {
        servers: Vec<McpsServerSnapshot>,
    },
    Skills {
        items: Vec<SkillsOverlayItem>,
    },
    Resume {
        entries: Vec<SessionPickerEntry>,
    },
    Settings {
        snapshot: SettingsSnapshot,
    },
    Tasks {
        tasks: Vec<tools::TaskRecordSnapshot>,
    },
    TaskLogPage {
        owner_session_id: Option<String>,
        page: tools::TaskLogPage,
    },
}
