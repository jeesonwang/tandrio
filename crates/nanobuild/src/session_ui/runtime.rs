use std::path::PathBuf;
use std::sync::Arc;

use mcp::McpServerInfo;
use shell::{RewindReport, SessionHandle};
use skills::SkillInfo;
use tokio::sync::oneshot;

use crate::config::ModelCatalogLoad;
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::ui::{McpsOverlay, PromptQueueView, SessionView, SkillsOverlay};

use super::session_ops::{SessionFactory, SessionReplacePhase};

pub(crate) struct StatusSnapshot {
    pub(crate) model: String,
    pub(crate) used_tokens: Option<u64>,
    pub(crate) context_window: u64,
    pub(crate) auto_compact_threshold_percent: u8,
    pub(crate) base_url: String,
}

#[derive(Default)]
pub(crate) struct McpsSkillsUi {
    pub(crate) mcps: Option<McpsOverlay>,
    pub(crate) skills: Option<SkillsOverlay>,
    pub(crate) mcps_open: bool,
    pub(crate) skills_open: bool,
}

impl McpsSkillsUi {
    pub(crate) fn close(&mut self, view: &mut dyn SessionView) {
        self.mcps = None;
        self.skills = None;
        self.mcps_open = false;
        self.skills_open = false;
        let _ = view.set_mcps_overlay(None);
        let _ = view.set_skills_overlay(None);
    }

    pub(crate) fn sync_from_view(&mut self, view: &dyn SessionView) {
        // Esc closes the overlay in the view with no InputEvent.
        self.mcps_open = view.mcps_overlay_is_open();
        self.skills_open = view.skills_overlay_is_open();
        if !self.mcps_open {
            self.mcps = None;
        }
        if !self.skills_open {
            self.skills = None;
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum AfterCancel {
    #[default]
    None,
    Exit(i32),
    Delete,
}

pub(crate) struct SessionRuntime {
    pub handle: SessionHandle,
    pub permission: Arc<InteractivePermission>,
    pub factory: SessionFactory,
    pub config_path: Option<PathBuf>,
    pub skill_user_dir: Option<PathBuf>,
    pub skill_home: Option<PathBuf>,
    pub queue: PromptQueueView,
    pub active_ask: Option<PermissionAsk>,
    pub cancel_ack: Option<oneshot::Receiver<()>>,
    pub compact_rx: Option<oneshot::Receiver<Result<bool, String>>>,
    pub rewind_rx: Option<oneshot::Receiver<RewindReport>>,
    pub mcp_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub mcp_cache: Vec<McpServerInfo>,
    pub skills_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skill_toggle_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skills_cache: Vec<SkillInfo>,
    pub overlays: McpsSkillsUi,
    pub delete_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub delete_overlay_open: bool,
    pub pending_rewind: Option<u64>,
    pub after_cancel: AfterCancel,
    pub pending_line: Option<String>,
    pub replace_phase: Option<SessionReplacePhase>,
    pub status: StatusSnapshot,
    pub catalog: ModelCatalogLoad,
}
