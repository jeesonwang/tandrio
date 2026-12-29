mod activity;
mod activity_header;
mod app;
mod card;
mod clipboard;
mod file_mentions;
mod git_header;
mod input_box;
mod markdown;
mod modal_list;
mod modal_window;
mod overlays;
mod rail;
mod render;
mod scrollback;
mod search_highlight;
mod slash;
mod slash_menu;
pub(crate) mod startup_trust;
mod sticky;
mod syntax_highlight;
mod terminal_output;
#[cfg(test)]
pub(crate) mod test_support;
mod text_element;
mod text_selection;
mod theme;
pub mod todo_list;
mod tool_display;
mod tool_renderers;
mod transcript;
mod turn_status;
mod wrap;
pub use app::ChangesTurnScope;
pub use app::TuiView;
pub(crate) use clipboard::prewarm_image_pasteboard;
pub use git_header::*;
pub use input_box::*;
pub use markdown::*;
pub(crate) use overlays::changes::sanitize_single_line_display;
pub(crate) use overlays::permissions::PERMISSION_CHOICES;
#[cfg(test)]
pub(crate) use overlays::settings::sample_snapshot as sample_settings_snapshot;
pub(crate) use rail::changes_snapshot_applies;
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

use crate::ui::{OverlayAck, OverlayCommand, PromptQueueView, UiOperation};
pub use crate::ui::{SessionView, SystemKind, ToastKind};

pub(crate) fn copy_text_best_effort(text: String) {
    clipboard::spawn_best_effort_copy(text);
}

pub fn can_start_interactive_tui(stdin_tty: bool, stdout_tty: bool) -> bool {
    stdin_tty && stdout_tty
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

    fn permission_resolved(&mut self, allowed: bool) {
        self.transcript.permission_resolved(allowed);
    }

    fn set_permission_mode(&mut self, _bypass: bool, _accept_edits: bool, _auto_approve: bool) {}

    fn set_cancelling(&mut self) {}

    fn set_queue(&mut self, queue: &PromptQueueView) {
        self.transcript
            .set_running_prompt_id(queue.running_prompt_id.clone());
    }

    fn set_model(&mut self, _model: &str) {}

    fn set_header(&mut self, _branch: Option<&str>, _cwd: &Path) {}

    fn set_context_window(&mut self, _window: Option<u64>) {}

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

    fn toast(&mut self, _text: &str, _duration: Duration, _kind: ToastKind) {}

    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        let _ = entries;
    }

    fn subagent_submit_settled(
        &mut self,
        _session_id: &str,
        _draft_generation: u64,
        outcome: Result<(), String>,
    ) {
        if let Err(err) = outcome {
            self.system(&err, SystemKind::Error);
        }
    }

    fn subagent_cancel_settled(
        &mut self,
        _session_id: &str,
        _expected_turn_id: Option<&str>,
        outcome: shell::HostCancelOutcome,
    ) {
        match outcome {
            shell::HostCancelOutcome::Confirmed => {}
            shell::HostCancelOutcome::StaleOrIdle => {
                self.system("subagent turn already finished", SystemKind::Info);
            }
            shell::HostCancelOutcome::TimedOut => {
                self.system("subagent stop timed out", SystemKind::Error);
            }
            shell::HostCancelOutcome::Failed(err) => {
                self.system(&format!("subagent stop failed: {err}"), SystemKind::Error);
            }
        }
    }

    fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
        match cmd {
            OverlayCommand::Open(_) => OverlayAck::Unhosted,
            _ => OverlayAck::Hosted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_view_status_overlay_is_not_hosted() {
        use crate::ui::{OverlayAck, OverlayCommand, OverlayOpen};

        let mut v = NullView::default();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Status {
                lines: vec![(crate::ui::StatusKey::Model, "gpt-5".into())],
            })),
            OverlayAck::Unhosted
        );
    }

    #[test]
    fn null_view_model_overlay_is_not_hosted() {
        use crate::ui::{OverlayAck, OverlayCommand, OverlayOpen};

        let mut v = NullView::default();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Model {
                current: "gpt-5".into(),
                small: None,
                entries: vec![crate::ui::ModelPickerEntry {
                    context_window: None,
                    token: "gpt-5".into(),
                    model_id: "gpt-5".into(),
                    provider: String::new(),
                    name: "gpt-5".into(),
                }],
            })),
            OverlayAck::Unhosted
        );
    }

    #[test]
    fn null_view_rename_overlay_is_not_hosted() {
        use crate::ui::{OverlayAck, OverlayCommand, OverlayOpen};

        let mut v = NullView::default();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
                initial: "hello".into(),
            })),
            OverlayAck::Unhosted
        );
    }

    #[test]
    fn null_view_queue_pane_is_not_hosted() {
        use crate::ui::{OverlayAck, OverlayCommand, OverlayOpen};

        let mut v = NullView::default();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Queue)),
            OverlayAck::Unhosted
        );
    }

    #[test]
    fn null_view_open_is_unhosted_refresh_is_hosted() {
        use crate::ui::{OverlayAck, OverlayCommand, OverlayKind, OverlayOpen, OverlayRefresh};

        let mut v = NullView::default();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "s".into()
            })),
            OverlayAck::Unhosted
        );
        v.system("dumped", SystemKind::Info);
        assert_eq!(
            v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
                crate::ui::ResumeOverlayUpdate::Reset {
                    generation: 1,
                    scanning: false,
                    entries: Vec::new(),
                },
            ))),
            OverlayAck::Hosted
        );
        assert_eq!(
            v.overlay(OverlayCommand::Close(OverlayKind::Help)),
            OverlayAck::Hosted
        );
        assert!(!v.overlay_open(OverlayKind::Help));
        assert!(!v.hosts_overlays());
    }

    #[test]
    fn null_view_permission_roundtrip_does_not_panic() {
        let mut v = NullView::default();
        v.set_permission_ask(Some(("bash", "echo hi")));
        v.permission_resolved(false);
        v.echo_user("x");
        v.system("compacted", SystemKind::Info);
        v.reset_usage();
        v.set_ui_operation(Some(UiOperation::Clearing));
        v.set_ui_operation(None);
        v.set_session_replace_pending(true);
        v.toast(
            "rewind cannot be stopped",
            Duration::from_secs(2),
            ToastKind::Danger,
        );
    }
}
