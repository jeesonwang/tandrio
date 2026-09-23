use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;

use mcp::McpServerInfo;
use shell::{RestoredQueueItem, RewindReport, SessionHandle, TurnKey};
use skills::SkillInfo;
use tokio::sync::oneshot;

use crate::config::{FollowUpBehavior, ModelCatalogLoad, RunEditCards, ThemePreference};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::ui::PromptQueueView;

use super::restore::RestoreCapture;
use super::session_ops::{SessionFactory, SessionReplacePhase};

pub(crate) struct CancelWait {
    pub rx: oneshot::Receiver<Vec<RestoredQueueItem>>,
    pub restore: Option<RestoreCapture>,
    pub exit_ack: bool,
    /// This ack must clear prompts that never appeared in the queue view.
    pub ack_clears_unconfirmed: bool,
}

pub(crate) struct StatusSnapshot {
    pub(crate) model: String,
    pub(crate) used_tokens: Option<u64>,
    pub(crate) context_window: u64,
    pub(crate) auto_compact_threshold_percent: u8,
    pub(crate) base_url: String,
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
    pub cancel_wait: Option<CancelWait>,
    pub compact_rx: Option<oneshot::Receiver<Result<bool, String>>>,
    pub rewind_rx: Option<oneshot::Receiver<RewindReport>>,
    pub mcp_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub mcp_cache: Vec<McpServerInfo>,
    pub skills_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skill_toggle_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skills_cache: Vec<SkillInfo>,
    pub delete_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub pending_delete: bool,
    pub pending_rewind: Option<u64>,
    pub after_cancel: AfterCancel,
    pub pending_line: Option<String>,
    pub replace_phase: Option<SessionReplacePhase>,
    pub status: StatusSnapshot,
    pub catalog: ModelCatalogLoad,
    pub follow_up: FollowUpBehavior,
    pub running_key: Option<TurnKey>,
    pub echoed: HashSet<String>,
    pub startup_model: String,
    pub startup_choices: Vec<String>,
    pub theme: ThemePreference,
    pub run_edit: RunEditCards,
    pub live_auto_compact_threshold: Arc<AtomicU8>,
}
