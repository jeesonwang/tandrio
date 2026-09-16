use std::path::Path;
use std::time::{Duration, Instant};

use protocol::ConversationItem;
use shell::SessionEvent;

use crate::ui::{
    CopyOverlay, DeleteOverlay, HelpOverlay, McpsOverlay, ModelOverlay, OverlayAck, OverlayCommand,
    OverlayKind, PromptQueueView, QueuePane, RenameOverlay, RewindOverlay, SessionPickerEntry,
    SkillSlashEntry, SkillsOverlay, StatusOverlay, SystemKind, UiOperation,
};

pub trait SessionView: Send {
    fn echo_user(&mut self, text: &str);
    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        let _ = (prompt_id, name);
        self.echo_user(original_input);
    }
    fn begin_turn(&mut self);
    fn apply_event(&mut self, event: &SessionEvent);
    fn system(&mut self, text: &str, kind: SystemKind);
    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>);
    fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
        self.set_permission_ask(Some((name, &tools::plain_text_preview(preview))));
    }
    fn set_rewind_overlay(&mut self, overlay: Option<RewindOverlay>);
    fn set_delete_overlay(&mut self, overlay: Option<DeleteOverlay>);
    fn permission_resolved(&mut self, allowed: bool);
    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool);
    fn set_cancelling(&mut self);
    fn set_queue(&mut self, queue: &PromptQueueView);
    fn set_model(&mut self, model: &str);
    fn set_header(&mut self, branch: Option<&str>, cwd: &Path);
    fn set_context_window(&mut self, window: u64);
    fn set_auto_compact_threshold_percent(&mut self, percent: u8) {
        let _ = percent;
    }
    fn replace_items(&mut self, items: &[ConversationItem]);
    fn reset_usage(&mut self);
    fn frame_interval(&self) -> Duration {
        Duration::from_millis(100)
    }
    fn needs_frame(&self) -> bool {
        false
    }
    fn tick(&mut self, now: Instant);
    fn input_is_empty(&self) -> bool;
    fn clear_input(&mut self);
    fn set_input(&mut self, text: &str);
    fn set_ui_operation(&mut self, operation: Option<UiOperation>);
    fn set_session_replace_pending(&mut self, pending: bool);
    fn set_session_picker(&mut self, entries: Option<&[SessionPickerEntry]>);
    fn set_help_overlay(&mut self, overlay: Option<HelpOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn toast(&mut self, text: &str, duration: Duration);
    fn set_mcps_overlay(&mut self, overlay: Option<McpsOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn set_skills_overlay(&mut self, overlay: Option<SkillsOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn set_copy_overlay(&mut self, overlay: Option<CopyOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn set_status_overlay(&mut self, overlay: Option<StatusOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn set_model_overlay(&mut self, overlay: Option<ModelOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn set_rename_overlay(&mut self, overlay: Option<RenameOverlay>) -> bool {
        let _ = overlay;
        false
    }
    fn set_queue_pane(&mut self, overlay: Option<QueuePane>) -> bool {
        let _ = overlay;
        false
    }
    fn mcps_overlay_is_open(&self) -> bool {
        false
    }
    fn skills_overlay_is_open(&self) -> bool {
        false
    }
    fn hosts_extension_overlays(&self) -> bool {
        false
    }
    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        let _ = entries;
    }
    fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
        let _ = cmd;
        OverlayAck::Unhosted
    }
    fn overlay_open(&self, kind: OverlayKind) -> bool {
        let _ = kind;
        false
    }
    fn hosts_overlays(&self) -> bool {
        self.hosts_extension_overlays()
    }
}
