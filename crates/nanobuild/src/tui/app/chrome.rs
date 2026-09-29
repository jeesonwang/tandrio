use super::*;

impl TuiView {
    pub(super) fn prepare_status_line(&self, width: usize) -> Line<'static> {
        compose_status_line(
            &StatusLineInput {
                model_id: &self.model,
                provider: &self.model_provider,
                provider_count: self.model_provider_count,
                effort: self.thinking_level.as_deref(),
                used: self.used_tokens,
                window: self.context_window,
                threshold: self.auto_compact_threshold_percent,
                cwd: &self.cwd_disp,
                branch: self.branch_segment.as_ref(),
            },
            width,
        )
    }

    fn composer_action(&self) -> &'static str {
        if self.replace_pending {
            "↵ Unavailable"
        } else if self.editing_queue.is_some() {
            "↵ Save"
        } else if self.input.buffer().trim().is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
            && self.running_queue_head().is_some()
        {
            "↵ Send now"
        } else if self.transcript.running_prompt_id().is_some() {
            if self.steer {
                "↵ Steer"
            } else {
                "↵ Queue"
            }
        } else {
            "↵ Send"
        }
    }

    fn compact_footer_hint(&self, slash_open: bool, mention_open: bool) -> String {
        let hint = if self.permission.is_some() {
            "y allow · Esc"
        } else if self.overlays.delete.is_some() {
            "y delete · Esc"
        } else if matches!(self.overlays.rewind, Some(RewindState::Picker { .. })) {
            "Enter select · Esc"
        } else if matches!(self.overlays.rewind, Some(RewindState::Confirm { .. })) {
            "y rewind · Esc"
        } else if self.overlays.rename.is_some() {
            "Enter save · Esc"
        } else if self.overlays.copy.is_some() || self.overlays.status.is_some() {
            "Enter copy · Esc"
        } else if self.overlays.model.is_some() || self.overlays.effort.is_some() {
            "Enter select · Esc"
        } else if self.overlays.queue_focused() {
            "Enter send · Esc"
        } else if mention_open {
            "Enter insert · Esc"
        } else if slash_open {
            "Enter submit · Esc"
        } else if self.editing_queue.is_some() {
            "↵ Save · Esc"
        } else if self.focus == Focus::Scrollback {
            "Enter fold · Tab input"
        } else if self.modal_is_open() {
            ""
        } else if self.composer_action() == "↵ Send" {
            "? Help"
        } else {
            self.composer_action()
        };
        hint.to_string()
    }

    pub(super) fn prepare_action_line(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
    ) -> Line<'static> {
        let full = if let Some(hint) = self.footer_context_hint(slash_open) {
            hint.to_string()
        } else if self.modal_is_open() {
            String::new()
        } else if self.focus == Focus::Scrollback {
            "↑/↓ select · ←/→ fold · Tab input".into()
        } else if self.editing_queue.is_some() {
            "↵ Save   Esc Cancel".into()
        } else if self.transcript.running_prompt_id().is_some() {
            format!("{}   Ctrl+O Steer", self.composer_action())
        } else if self.composer_action() == "↵ Send" {
            "? Help".into()
        } else {
            format!("{}   ? Help", self.composer_action())
        };
        let compact = self.compact_footer_hint(slash_open, mention_open);
        let hint = if full.width() <= width {
            full
        } else if compact.width() <= width {
            compact
        } else {
            truncate_ellipsis(compact.split(" · ").next().unwrap_or(""), width)
        };
        if hint.is_empty() {
            return Line::default();
        }
        Line::from(Span::styled(hint, Style::default().fg(rgb(MUTED))))
    }
}
