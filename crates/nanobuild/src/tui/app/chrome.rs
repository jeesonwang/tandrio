use super::*;

impl TuiView {
    pub(super) fn prepare_header(&self, width: usize, cue_active: bool) -> (Line<'static>, u16) {
        let cue = if cue_active {
            truncate_cols(
                if self.new_output {
                    "↓ New output"
                } else {
                    "↓ Latest"
                },
                width,
            )
        } else {
            String::new()
        };
        let cue_width = cue.width();
        let header_width = if cue_width > 0 {
            width.saturating_sub(cue_width + 2)
        } else {
            width
        };
        let header = render_header(
            self.branch.as_deref(),
            &self.cwd_disp,
            self.used_tokens,
            self.context_window,
            header_width,
        );
        let mut line = paint_header(
            &header,
            self.branch.as_deref(),
            self.used_tokens,
            self.context_window,
            self.auto_compact_threshold_percent,
        );
        if cue_width > 0 {
            let gap = width.saturating_sub(line.width() + cue_width);
            line.push_span(Span::raw(" ".repeat(gap)));
            line.push_span(Span::styled(cue, Style::default().fg(rgb(RUNNING))));
        }
        (line, cue_width as u16)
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

    pub(super) fn prepare_footer(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
    ) -> Line<'static> {
        let compact = self.compact_footer_hint(slash_open, mention_open);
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
        let bare_width = self.model.width()
            + self
                .thinking_level
                .as_deref()
                .map(|level| level.width() + 3)
                .unwrap_or(0);
        let fits_with_model = |hint: &str| {
            hint.width() + bare_width + usize::from(!hint.is_empty() && !self.model.is_empty()) * 2
                <= width
        };
        let hint = if fits_with_model(&full) {
            full
        } else if compact.width() <= width {
            compact
        } else {
            truncate_ellipsis(compact.split(" · ").next().unwrap_or(""), width)
        };
        // left_budget already excludes the two-column gap when a model id and a hint are both present.
        let gap_reserved = !hint.is_empty() && !self.model.is_empty();
        let left_budget = width.saturating_sub(hint.width() + usize::from(gap_reserved) * 2);
        let mut left = self.footer_model_text(left_budget);
        if !self.queued.is_empty() {
            let queued = format!("queued {}", self.queued.len());
            let separator = if left.is_empty() { "" } else { " · " };
            let gap = if hint.is_empty() || gap_reserved {
                0
            } else {
                2
            };
            if left.width() + separator.width() + queued.width() + gap <= left_budget {
                left.push_str(separator);
                left.push_str(&queued);
            }
        }
        paint_footer(&left, &hint, width)
    }

    /// Show the model and active effort, with a provider prefix when it fits.
    fn footer_model_text(&self, budget: usize) -> String {
        if self.model.is_empty() || budget == 0 {
            return String::new();
        }
        let suffix = self
            .thinking_level
            .as_deref()
            .map(|level| format!(" · {level}"))
            .unwrap_or_default();
        // A long id keeps four columns for itself. A shorter id only needs its own width.
        let model_floor = self.model.width().min(4);
        let show_effort = !suffix.is_empty() && budget >= model_floor + suffix.width();
        let model_budget = budget.saturating_sub(if show_effort { suffix.width() } else { 0 });
        let model = footer_model_segment(
            &self.model,
            &self.model_provider,
            self.model_provider_count,
            model_budget,
        );
        let mut text = truncate_ellipsis(&model, model_budget);
        if show_effort {
            text.push_str(&suffix);
        }
        text
    }
}
