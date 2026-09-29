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
            "Enter unavailable"
        } else if self.editing_queue.is_some() {
            "Enter save"
        } else if self.input.buffer().trim().is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
            && self.running_queue_head().is_some()
        {
            "Enter send now"
        } else if self.transcript.running_prompt_id().is_some() {
            if self.steer {
                "Enter steer"
            } else {
                "Enter queue"
            }
        } else {
            "Enter send"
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
            "Enter save · Esc"
        } else if self.focus == Focus::Scrollback {
            "Enter fold · Tab input"
        } else if self.modal_is_open() {
            ""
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
        if self.modal_is_open() {
            let preferred = self.footer_model_text(usize::MAX);
            let footer = render_footer(
                &preferred,
                self.bypass,
                self.accept_edits,
                self.queued.len(),
                self.steer,
            );
            if footer.width() <= width {
                return paint_footer(&footer, self.bypass, self.accept_edits);
            }
            if preferred != self.model {
                let bare = render_footer(
                    &self.model,
                    self.bypass,
                    self.accept_edits,
                    self.queued.len(),
                    self.steer,
                );
                if bare.width() <= width {
                    return paint_footer(&bare, self.bypass, self.accept_edits);
                }
            }
        }
        let compact = self.compact_footer_hint(slash_open, mention_open);
        let mode = super::super::permission_label(self.bypass, self.accept_edits);
        // An elevated permission mode always stays visible. At narrow widths,
        // the default mode yields to the action and its cancel key.
        let mode =
            if self.bypass || self.accept_edits || compact.width() + mode.width() + 3 <= width {
                mode
            } else {
                ""
            };
        let full = if let Some(hint) = self.footer_context_hint(slash_open) {
            hint.to_string()
        } else if self.modal_is_open() {
            String::new()
        } else if self.focus == Focus::Scrollback {
            "↑/↓ select · ←/→ fold · Tab input".into()
        } else if self.editing_queue.is_some() {
            "Enter save · Esc cancel · Shift+Enter newline".into()
        } else if self.transcript.running_prompt_id().is_some() {
            format!(
                "{} · Ctrl+O steer · Shift+Enter newline",
                self.composer_action()
            )
        } else {
            format!("{} · Shift+Enter newline · ? help", self.composer_action())
        };
        let mode_width = mode.width();
        if mode_width >= width {
            return paint_footer(
                &truncate_ellipsis(mode, width),
                self.bypass,
                self.accept_edits,
            );
        }
        let hint_budget = width.saturating_sub(mode_width + if mode.is_empty() { 0 } else { 3 });
        let hint = if full.width() <= hint_budget {
            full
        } else if compact.width() <= hint_budget {
            compact
        } else {
            // Keep the verb when dropping less important shortcut labels.
            truncate_ellipsis(compact.split(" · ").next().unwrap_or(""), hint_budget)
        };
        let mut parts = Vec::new();
        if !hint.is_empty() {
            parts.push(hint.clone());
        }
        if !mode.is_empty() {
            parts.push(mode.to_string());
        }
        let mut used = parts.join(" · ").width();
        if !self.queued.is_empty() {
            let queued = format!("queued {}", self.queued.len());
            if used + 3 + queued.width() <= width {
                used += 3 + queued.width();
                parts.push(queued);
            }
        }
        let model_budget = width.saturating_sub(used + 3);
        if !self.model.is_empty() && model_budget >= 8 {
            let model = truncate_ellipsis(&self.footer_model_text(model_budget), model_budget);
            parts.insert(usize::from(!hint.is_empty()), model);
        }
        paint_footer(&parts.join(" · "), self.bypass, self.accept_edits)
    }

    /// Bare model id, or `(provider) id` when several providers fit in `budget`.
    fn footer_model_text(&self, budget: usize) -> String {
        footer_model_segment(
            &self.model,
            &self.model_provider,
            self.model_provider_count,
            budget,
        )
    }
}
