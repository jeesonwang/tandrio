mod activity;
mod activity_header;
mod app;
mod card;
mod clipboard;
mod file_mentions;
mod text_element;
mod git_header;
mod input_box;
mod markdown;
mod modal_window;
mod modal_list;
mod render;
mod scrollback;
mod slash;
mod syntax_highlight;
mod terminal_output;
mod text_selection;
mod theme;
mod tool_display;
mod tool_renderers;
mod transcript;
mod turn_status;
mod wrap;
pub use app::TuiView;
pub use git_header::*;
pub use input_box::*;
pub use markdown::*;
pub use render::*;
pub use scrollback::{AnchorPoint, ContentRegion, Focus, ScrollAnchor};
pub use slash::*;
pub use theme::*;
pub use transcript::*;
pub use wrap::*;

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Local;
use protocol::ConversationItem;
use shell::SessionEvent;

use crate::session_ui::{
    CopyOverlay, DeleteOverlay, HelpOverlay, McpsOverlay, ModelOverlay, PromptQueueView, QueuePane,
    RenameOverlay, RewindOverlay, SessionPickerEntry, SkillsOverlay, StatusOverlay, UiOperation,
};

pub(crate) fn copy_text_best_effort(text: String) {
    clipboard::spawn_best_effort_copy(text);
}

pub fn can_start_interactive_tui(stdin_tty: bool, stdout_tty: bool) -> bool {
    stdin_tty && stdout_tty
}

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
}

#[derive(Default)]
pub struct NullView {
    transcript: TranscriptModel,
}

impl SessionView for NullView {
    fn echo_user(&mut self, text: &str) {
        self.transcript.echo_user(text, Local::now());
    }

    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        self.transcript
            .echo_skill_user(prompt_id, name, original_input, Local::now());
    }

    fn begin_turn(&mut self) {}

    fn apply_event(&mut self, event: &SessionEvent) {
        self.transcript
            .apply_event(event, Local::now(), Instant::now());
    }

    fn system(&mut self, text: &str, kind: SystemKind) {
        self.transcript.system(text, kind);
    }

    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        if let Some((name, summary)) = ask {
            self.transcript.set_permission_ask(name, summary);
        }
    }

    fn set_rewind_overlay(&mut self, _overlay: Option<RewindOverlay>) {}

    fn set_delete_overlay(&mut self, _overlay: Option<DeleteOverlay>) {}

    fn permission_resolved(&mut self, allowed: bool) {
        self.transcript.permission_resolved(allowed);
    }

    fn set_permission_mode(&mut self, _bypass: bool, _accept_edits: bool) {}

    fn set_cancelling(&mut self) {}

    fn set_queue(&mut self, queue: &PromptQueueView) {
        self.transcript
            .set_running_prompt_id(queue.running_prompt_id.clone());
    }

    fn set_model(&mut self, _model: &str) {}

    fn set_header(&mut self, _branch: Option<&str>, _cwd: &Path) {}

    fn set_context_window(&mut self, _window: u64) {}

    fn replace_items(&mut self, items: &[ConversationItem]) {
        self.transcript.replace_items(items);
    }

    fn reset_usage(&mut self) {}

    fn tick(&mut self, _now: Instant) {}

    fn input_is_empty(&self) -> bool {
        true
    }

    fn clear_input(&mut self) {}

    fn set_input(&mut self, _text: &str) {}

    fn set_ui_operation(&mut self, _operation: Option<UiOperation>) {}

    fn set_session_replace_pending(&mut self, _pending: bool) {}

    fn set_session_picker(&mut self, _entries: Option<&[SessionPickerEntry]>) {}

    fn toast(&mut self, _text: &str, _duration: Duration) {}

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

    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        let _ = entries;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_view_status_overlay_is_not_hosted() {
        let mut v = NullView::default();
        assert!(!v.set_status_overlay(Some(StatusOverlay {
            selected: 0,
            lines: vec![("model".into(), "grok-4".into())],
        })));
    }

    #[test]
    fn null_view_model_overlay_is_not_hosted() {
        let mut v = NullView::default();
        assert!(!v.set_model_overlay(Some(ModelOverlay {
            selected: 0,
            current: "grok-4".into(),
            entries: vec![crate::config::ModelCatalogEntry {
                id: "grok-4".into(),
                name: "grok-4".into(),
                context_window: None,
                max_completion_tokens: None,
            }],
        })));
    }

    #[test]
    fn null_view_rename_overlay_is_not_hosted() {
        let mut v = NullView::default();
        assert!(!v.set_rename_overlay(Some(RenameOverlay {
            buffer: "hello".into(),
            cursor: 5,
        })));
    }

    #[test]
    fn null_view_queue_pane_is_not_hosted() {
        let mut v = NullView::default();
        assert!(!v.set_queue_pane(Some(crate::session_ui::QueuePane { selected: 0 })));
    }

    #[test]
    fn null_view_permission_roundtrip_does_not_panic() {
        let mut v = NullView::default();
        v.set_permission_ask(Some(("bash", "echo hi")));
        v.permission_resolved(false);
        v.echo_user("x");
        v.system("compacted", SystemKind::Info);
        v.reset_usage();
        v.set_ui_operation(Some(UiOperation::ClearingSession));
        v.set_ui_operation(None);
        v.set_session_replace_pending(true);
        v.toast("rewind cannot be stopped", Duration::from_secs(2));
    }
}
