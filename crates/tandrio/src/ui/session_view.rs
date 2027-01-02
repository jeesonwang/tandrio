use std::path::Path;
use std::time::{Duration, Instant};

use protocol::ConversationItem;
use shell::SessionEvent;

use crate::config::{FollowUpBehavior, RunEditCards, ShowTimestamps, ThemePreference};
use crate::ui::{
    ComposerDraft, OverlayAck, OverlayCommand, OverlayKind, PromptQueueView, SkillSlashEntry,
    Submission, SystemKind, ToastKind, UiOperation,
};

pub enum HistoryNotice {
    Refreshing,
    Outdated(String),
}

/// Availability of complete, own-session background task metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailTaskLoadState {
    Loading,
    Ready,
    Failed,
}

/// A versioned rail snapshot. Missing records mean the total is unknown.
#[derive(Clone, Debug)]
pub struct RailTaskSnapshot {
    pub session_id: String,
    pub binding_generation: u64,
    pub refresh_version: u64,
    pub state: RailTaskLoadState,
    pub records: Option<Vec<tools::TaskRecordSnapshot>>,
}

/// Snapshot of an active permission ask passed to the UI.
#[derive(Clone, Debug)]
pub struct PermissionCardSnapshot {
    pub prompt_id: uuid::Uuid,
    pub name: String,
    pub summary: String,
    pub preview: Option<tools::PermissionPreview>,
    pub can_allow_session: bool,
    pub can_guide: bool,
    pub grant_label: Option<String>,
}

/// Snapshot of an active `ask_user` prompt passed to the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionCardSnapshot {
    pub prompt_id: uuid::Uuid,
    pub questions: Vec<tools::interaction::QuestionItem>,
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
        let mut text = tools::plain_text_preview(preview);
        if preview.requirement == tools::PermissionRequirement::Once {
            let reason = preview.classifier_reason.as_deref().unwrap_or_default();
            text = format!("{reason}\n{}", tools::sanitize_display_text(&text));
        }
        if !preview.requirement.allows_reusable() {
            text.push_str("\n1/y Allow once · 2/n Deny");
        }
        self.set_permission_ask(Some((name, &text)));
    }
    fn set_permission_card(&mut self, card: Option<&PermissionCardSnapshot>) {
        match card {
            Some(card) => {
                if let Some(preview) = card.preview.as_ref() {
                    self.set_permission_preview(&card.name, preview);
                } else {
                    self.set_permission_ask(Some((&card.name, &card.summary)));
                }
            }
            None => self.set_permission_ask(None),
        }
    }
    /// Remaining live requests after the currently displayed prompt.
    fn set_pending_approval_count(&mut self, _prompt_id: uuid::Uuid, _count: usize) {}
    fn set_permission_guidance(&mut self, _prompt_id: uuid::Uuid, _active: bool) {}
    fn set_question_card(&mut self, _card: Option<&QuestionCardSnapshot>) {}
    /// Text hosts present synchronously. The terminal waits for a committed frame.
    fn permission_presented(&self) -> bool {
        true
    }
    /// Did this continuous key press start in a previous view of the same approval?
    fn stale_permission_hold(&self, _pressed_at: Instant) -> bool {
        false
    }
    fn permission_resolved(&mut self, allowed: bool);
    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool, auto_approve: bool);
    fn bind_permission_session(
        &mut self,
        session_id: &str,
        workspace: Option<&protocol::WorkspaceIdentity>,
    ) {
        let _ = (session_id, workspace);
    }
    fn permission_view_session_id(&self) -> Option<String> {
        None
    }
    fn set_follow_up_behavior(&mut self, behavior: FollowUpBehavior) {
        let _ = behavior;
    }
    fn set_theme(&mut self, theme: ThemePreference) {
        let _ = theme;
    }
    fn set_run_edit_cards(&mut self, cards: RunEditCards) {
        let _ = cards;
    }
    fn set_show_timestamps(&mut self, show: ShowTimestamps) {
        let _ = show;
    }
    fn set_cancelling(&mut self);
    fn clear_cancelling(&mut self) {}
    fn set_queue(&mut self, queue: &PromptQueueView);
    fn set_model(&mut self, model: &str);
    /// Status-bar model and active thinking level.
    /// `provider_count` is how many providers currently have models.
    fn set_model_footer(
        &mut self,
        model_id: &str,
        provider: &str,
        provider_count: usize,
        thinking: Option<&str>,
    ) {
        let _ = (provider, provider_count, thinking);
        self.set_model(model_id);
    }
    fn set_header(&mut self, branch: Option<&str>, cwd: &Path);
    fn set_context_window(&mut self, window: Option<u64>);
    fn set_auto_compact_threshold_percent(&mut self, percent: u8) {
        let _ = percent;
    }
    fn replace_items(&mut self, items: &[ConversationItem]);
    fn set_subagents(&mut self, snapshots: &[tools::AgentSnapshot]) {
        let _ = snapshots;
    }
    fn set_running_tasks(&mut self, tasks: &[tools::RunningTaskSnapshot]) {
        let _ = tasks;
    }
    /// Initialize the activity hint before consuming mirrored task events.
    fn seed_child_tasks(&mut self, _tasks: std::collections::HashSet<(String, String)>) {}
    /// Establish the binding before publishing any task metadata.
    fn bind_rail_tasks(&mut self, session_id: &str, binding_generation: u64) {
        let _ = (session_id, binding_generation);
    }
    fn set_rail_task_snapshot(&mut self, snapshot: &RailTaskSnapshot) {
        let _ = snapshot;
    }
    fn take_rail_task_refresh_request(&mut self) -> bool {
        false
    }
    /// Demand from the last successful, unobscured frame, not activity polling.
    fn rail_task_metadata_demand(&self) -> bool {
        false
    }
    fn set_rewind_preview(&mut self, _preview: shell::RewindPreview) {}
    fn bind_changes(&mut self, session_id: &str) {
        let _ = session_id;
    }
    fn set_changes(&mut self, snapshot: &tools::TurnDiffSnapshot) {
        let _ = snapshot;
    }
    fn set_changes_parent_name(&mut self, name: Option<&str>) {
        let _ = name;
    }
    fn needs_running_task_poll(&self) -> bool {
        false
    }
    fn bind_subagent_reader(&mut self, reader: Option<std::sync::Arc<dyn tools::AgentControl>>) {
        let _ = reader;
    }
    fn subagent_submit_settled(
        &mut self,
        session_id: &str,
        draft_generation: u64,
        outcome: Result<(), String>,
    ) {
        let _ = (session_id, draft_generation, outcome);
    }
    fn subagent_cancel_settled(
        &mut self,
        session_id: &str,
        expected_turn_id: Option<&str>,
        outcome: shell::HostCancelOutcome,
    ) {
        let _ = (session_id, expected_turn_id, outcome);
    }
    fn upgrade_subagent_to_live(&mut self, session_id: &str, agent_path: &str) {
        let _ = (session_id, agent_path);
    }
    fn clear_todos(&mut self) {}
    fn set_history_notice(&mut self, _notice: Option<HistoryNotice>) {}
    fn reset_for_session(&mut self) {}
    fn reset_usage(&mut self);
    fn frame_interval(&self) -> Duration {
        Duration::from_millis(100)
    }
    fn branch_poll_interval(&self) -> Option<Duration> {
        None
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
    fn input_draft(&self) -> ComposerDraft {
        ComposerDraft {
            text: self.input_text(),
            image_spans: Vec::new(),
            image_counter: 0,
        }
    }
    fn set_input_draft(&mut self, draft: &ComposerDraft) {
        self.set_input(&draft.text);
    }
    fn root_input_draft(&self) -> ComposerDraft {
        self.input_draft()
    }
    fn restore_root_input_draft(&mut self, draft: ComposerDraft) {
        if draft.text.is_empty() {
            self.clear_input();
        } else {
            self.set_input_draft(&draft);
        }
    }
    fn take_input_submission(&mut self) -> Option<Submission> {
        let text = self.take_input()?;
        Some(Submission {
            command_text: text.clone(),
            text,
            image_spans: Vec::new(),
        })
    }
    fn set_ui_operation(&mut self, operation: Option<UiOperation>);
    fn set_session_replace_pending(&mut self, pending: bool);
    fn set_prompt_history_directory(&mut self, _directory: Option<&Path>) {}
    fn set_session_image_store(
        &mut self,
        session_id: &str,
        store: Option<std::sync::Arc<chat::SessionImageStore>>,
    ) {
        let _ = session_id;
        let _ = store;
    }
    fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind);
    /// A successful retry can supersede an error for the same setting.
    fn setting_toast(
        &mut self,
        _id: crate::settings_menu::SettingId,
        text: &str,
        duration: Duration,
        kind: ToastKind,
    ) {
        self.toast(text, duration, kind);
    }
    fn background_notice(&mut self, text: &str) {
        self.toast(text, Duration::from_secs(2), ToastKind::Info);
    }
    /// Only the live detail being viewed should receive a mirrored task failure.
    fn shows_subagent_tasks(&self, _owner: &shell::AgentEventCorrelation) -> bool {
        false
    }
    /// A terminal can surface an asynchronous failure without closing a live reply.
    fn background_task_error(
        &mut self,
        text: &str,
        _summary: &str,
        _exit_code: Option<i32>,
        subagent: Option<&shell::AgentEventCorrelation>,
    ) {
        if subagent.is_none() {
            self.system(text, SystemKind::Error);
        }
    }
    /// None when showing an async list would steal focus.
    fn worktree_revision(&self) -> Option<u64> {
        Some(0)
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
        false
    }
    fn add_exit_warnings(&mut self, warnings: Vec<String>) {
        for warning in warnings {
            eprintln!("{warning}");
        }
    }
}
