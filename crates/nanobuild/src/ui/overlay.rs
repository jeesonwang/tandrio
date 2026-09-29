use crate::config::ModelCatalogEntry;
use crate::settings_menu::SettingsSnapshot;

use super::snapshots::{McpsServerSnapshot, RewindPick, SessionPickerEntry, SkillsOverlayItem};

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
    Model,
    Effort,
    Rename,
    Queue,
    Rewind,
    Delete,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAck {
    Hosted,
    Unhosted,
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
    Model {
        current: String,
        entries: Vec<ModelCatalogEntry>,
    },
    Effort {
        current: String,
        levels: Vec<String>,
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayRefresh {
    Mcps { servers: Vec<McpsServerSnapshot> },
    Skills { items: Vec<SkillsOverlayItem> },
    Resume { entries: Vec<SessionPickerEntry> },
    Settings { snapshot: SettingsSnapshot },
}
