use std::path::Path;
use std::time::{Duration, Instant};

use protocol::ConversationItem;
use shell::SessionEvent;

use crate::config::{FollowUpBehavior, RunEditCards, ThemePreference};
use crate::ui::{
    OverlayAck, OverlayCommand, OverlayKind, PromptQueueView, SkillSlashEntry, SystemKind,
    ToastKind, UiOperation,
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
    fn permission_resolved(&mut self, allowed: bool);
    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool);
    fn set_follow_up_behavior(&mut self, behavior: FollowUpBehavior) {
        let _ = behavior;
    }
    fn set_theme(&mut self, theme: ThemePreference) {
        let _ = theme;
    }
    fn set_run_edit_cards(&mut self, cards: RunEditCards) {
        let _ = cards;
    }
    fn set_cancelling(&mut self);
    fn set_queue(&mut self, queue: &PromptQueueView);
    fn set_model(&mut self, model: &str);
    fn set_header(&mut self, branch: Option<&str>, cwd: &Path);
    fn set_context_window(&mut self, window: u64);
    fn set_auto_compact_threshold_percent(&mut self, percent: u8) {
        let _ = percent;
    }
    fn replace_items(&mut self, items: &[ConversationItem]);
    fn clear_todos(&mut self) {}
    fn reset_usage(&mut self);
    fn frame_interval(&self) -> Duration {
        Duration::from_millis(100)
    }
    fn needs_frame(&self) -> bool {
        false
    }
    fn tick(&mut self, now: Instant);
    fn input_is_empty(&self) -> bool;
    fn input_text(&self) -> String {
        String::new()
    }
    fn clear_input(&mut self);
    fn set_input(&mut self, text: &str);
    fn take_input(&mut self) -> Option<String> {
        None
    }
    fn set_ui_operation(&mut self, operation: Option<UiOperation>);
    fn set_session_replace_pending(&mut self, pending: bool);
    fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind);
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
        false
    }
}
