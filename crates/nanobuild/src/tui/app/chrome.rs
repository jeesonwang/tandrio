use super::*;

const ACTION_SEP: &str = " · ";

fn muted_span(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(rgb(MUTED)))
}

fn key_span(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(rgb(FG)))
}

/// Keys use FG, descriptions use MUTED, and separators use the darker DIM.
fn paint_action_hint(hint: &str) -> Line<'static> {
    if hint.is_empty() {
        return Line::default();
    }
    let mut spans = Vec::new();
    for (index, item) in hint.split(ACTION_SEP).enumerate() {
        if item.is_empty() {
            continue;
        }
        if index > 0 && !spans.is_empty() {
            spans.push(Span::styled(ACTION_SEP, Style::default().fg(rgb(DIM))));
        }
        match item.split_once(' ') {
            Some((key, rest)) => {
                if !key.is_empty() {
                    spans.push(key_span(key));
                }
                spans.push(muted_span(format!(" {rest}")));
            }
            None => spans.push(key_span(item)),
        }
    }
    Line::from(spans)
}

struct ActionHints {
    full: String,
    compact: String,
}

impl ActionHints {
    fn new(full: impl Into<String>, compact: impl Into<String>) -> Self {
        Self {
            full: full.into(),
            compact: compact.into(),
        }
    }

    fn single(hint: &str) -> Self {
        Self::new(hint, hint)
    }

    fn parts(full: Vec<&str>, compact: Vec<&str>) -> Self {
        Self::new(full.join(ACTION_SEP), compact.join(ACTION_SEP))
    }
}

fn list_action_hints(has_rows: bool, action: Option<&str>, exit: &str) -> ActionHints {
    let mut full = Vec::new();
    let mut compact = Vec::new();
    if has_rows {
        full.push("↑/↓ select");
    }
    if let Some(action) = action {
        full.push(action);
        compact.push(action);
    }
    full.push(exit);
    compact.push("Esc");
    ActionHints::parts(full, compact)
}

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

    fn queue_edit_can_save(&self) -> bool {
        let draft = self.input_draft();
        !draft.text.trim().is_empty()
            && protocol::validate_image_spans(&draft.text, &draft.image_spans).is_ok()
    }

    fn composer_action(&self) -> Option<&'static str> {
        if self.replace_pending {
            None
        } else if self.editing_queue.is_some() {
            self.queue_edit_can_save().then_some("↵ Save")
        } else if !self.input.buffer().trim().is_empty()
            || !self.input.image_spans().is_empty()
            || self.input.has_pending_continuation()
        {
            if self.transcript.running_prompt_id().is_none() {
                Some("↵ Send")
            } else if self.steer {
                Some("↵ Steer")
            } else {
                Some("↵ Queue")
            }
        } else if self.running_queue_head().is_some()
            && self.queued.first().is_some_and(|item| !item.leased)
        {
            Some("↵ Send now")
        } else {
            None
        }
    }

    fn composer_action_hints(&self) -> ActionHints {
        let mut full = Vec::new();
        let mut compact = Vec::new();
        if let Some(action) = self.composer_action() {
            full.push(action);
            compact.push(action);
        }
        if self.editing_queue.is_some() {
            full.push("Esc Cancel");
            compact.push("Esc");
        } else {
            if !self.replace_pending
                && self.transcript.running_prompt_id().is_some()
                && (!self.input.buffer().trim().is_empty() || !self.input.image_spans().is_empty())
            {
                full.push("Ctrl+O Steer");
            }
            if self.question_help_available() {
                full.push("? Help");
                if compact.is_empty() {
                    compact.push("? Help");
                }
            }
        }
        ActionHints::parts(full, compact)
    }

    fn scrollback_action_hints(&self) -> ActionHints {
        let mut full = Vec::new();
        // Names the direction `toggle_selected_collapsed` will take.
        let mut compact_enter: Option<&str> = None;
        if !self.scrollback.interactive_targets().is_empty() {
            full.push("↑/↓ select");
        }
        match self.selection {
            Some(InteractionTarget::GroupHeader(id)) => {
                if self.activity_state.expanded(id) {
                    compact_enter = Some("Enter fold");
                    full.push("← collapse");
                    if first_member_of(&self.activity_units, id).is_some() {
                        full.push("→ enter group");
                    }
                } else {
                    compact_enter = Some("Enter expand");
                    full.push("→ expand");
                }
            }
            Some(InteractionTarget::Member(id)) => match self.member_collapsed(id) {
                Some(false) => {
                    compact_enter = Some("Enter fold");
                    full.push("← collapse");
                }
                Some(true) => {
                    compact_enter = Some("Enter expand");
                    full.push("→ expand");
                    if group_id_of(&self.activity_units, id).is_some() {
                        full.push("← collapse group");
                    }
                }
                None => {
                    if group_id_of(&self.activity_units, id).is_some() {
                        full.push("← collapse group");
                    }
                }
            },
            None => {}
        }
        full.push("Tab to input");
        let mut compact = Vec::new();
        if let Some(enter) = compact_enter {
            compact.push(enter);
        }
        compact.push("Tab to input");
        ActionHints::parts(full, compact)
    }

    fn queue_action_hints(&self) -> ActionHints {
        let pane = self.overlays.queue.as_ref().expect("focused queue");
        let selected = self.queued.get(pane.selected).filter(|item| !item.leased);
        let mut full = Vec::new();
        let mut compact = Vec::new();
        if !self.queued.is_empty() {
            full.push("↑/↓ select");
        }
        if self.queued.len() > 1
            && self.queued.get(pane.selected).is_some()
            && !self.queued.iter().any(|item| item.leased)
        {
            full.push("j/k reorder");
        }
        if let Some(item) = selected {
            let editing = self
                .editing_queue
                .as_ref()
                .is_some_and(|session| session.prompt_id == item.prompt_id);
            if !editing && protocol::validate_image_spans(&item.text, &item.image_spans).is_ok() {
                full.push("e edit");
            }
            full.push("d delete");
            if !editing || self.queue_edit_can_save() {
                full.push("Enter send now");
                compact.push("Enter send");
            }
        }
        full.push("Esc back");
        compact.push(if selected.is_some() {
            "Esc"
        } else {
            "Esc back"
        });
        ActionHints::parts(full, compact)
    }

    fn context_action_hints(&self, slash_open: bool, mention_open: bool) -> Option<ActionHints> {
        let hints = if self.permission.is_some() {
            if permission_overlay::context_visible(self) {
                ActionHints::new(
                    "y allow once · a allow for session · w always allow · n/Esc cancel",
                    "y allow · Esc",
                )
            } else {
                ActionHints::single("n/Esc cancel")
            }
        } else if self.overlays.delete.is_some() {
            ActionHints::new("y delete · n/Esc cancel", "y delete · Esc")
        } else if let Some(state) = self.overlays.rewind.as_ref() {
            match state {
                RewindState::Picker { points, selected } => list_action_hints(
                    !points.is_empty(),
                    points.get(*selected).map(|_| "Enter review"),
                    "Esc cancel",
                ),
                RewindState::Confirm { .. } => {
                    ActionHints::new("y rewind · n/Esc cancel", "y rewind · Esc")
                }
            }
        } else if self.modal_is_open() {
            ActionHints::single("")
        } else if let Some(state) = self.overlays.copy.as_ref() {
            list_action_hints(
                !state.items.is_empty(),
                state.items.get(state.selected).map(|_| "Enter copy"),
                "Esc close",
            )
        } else if let Some(state) = self.overlays.status.as_ref() {
            // The compact label can omit "value", but only when copying is available.
            let mut hints = list_action_hints(
                !state.lines.is_empty(),
                state.lines.get(state.selected).map(|_| "Enter copy value"),
                "Esc close",
            );
            if state.lines.get(state.selected).is_some() {
                hints.compact = "Enter copy · Esc".into();
            }
            hints
        } else if let Some(state) = self.overlays.model.as_ref() {
            let action = state.entries.get(state.selected).map(|_| {
                if model_overlay::is_current(state) {
                    "Enter close"
                } else {
                    "Enter apply"
                }
            });
            list_action_hints(!state.entries.is_empty(), action, "Esc cancel")
        } else if let Some(state) = self.overlays.effort.as_ref() {
            let action = state.levels.get(state.selected).map(|_| {
                if effort_overlay::is_current(state) {
                    "Enter close"
                } else {
                    "Enter apply"
                }
            });
            list_action_hints(!state.levels.is_empty(), action, "Esc cancel")
        } else if let Some(state) = self.overlays.rename.as_ref() {
            list_action_hints(
                false,
                (!state.buffer.trim().is_empty()).then_some("Enter save"),
                "Esc cancel",
            )
        } else if self.overlays.queue_focused() {
            self.queue_action_hints()
        } else if slash_open {
            if self.replace_pending {
                ActionHints::new(
                    "↑/↓ select · Tab complete · Esc close",
                    "Tab complete · Esc",
                )
            } else {
                ActionHints::new(
                    "↑/↓ select · Tab complete · Enter submit · Esc close",
                    "Enter submit · Esc",
                )
            }
        } else if mention_open {
            if self.filtered_mentions().is_empty() {
                if self.replace_pending || self.focus != Focus::Input {
                    ActionHints::single("Esc close")
                } else {
                    ActionHints::new("Enter submit · Esc close", "Enter submit · Esc")
                }
            } else if self.replace_pending {
                ActionHints::new("↑/↓ select · Tab/→ insert · Esc close", "Tab insert · Esc")
            } else {
                ActionHints::new(
                    "↑/↓ select · Tab/Enter/→ insert · Esc close",
                    "Enter insert · Esc",
                )
            }
        } else {
            return None;
        };
        Some(hints)
    }

    pub(super) fn prepare_action_line(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
    ) -> Line<'static> {
        let hints = self
            .context_action_hints(slash_open, mention_open)
            .unwrap_or_else(|| {
                if self.focus == Focus::Scrollback {
                    self.scrollback_action_hints()
                } else {
                    self.composer_action_hints()
                }
            });
        let hint = if hints.full.width() <= width {
            hints.full
        } else if hints.compact.width() <= width {
            hints.compact
        } else {
            truncate_ellipsis(hints.compact.split(ACTION_SEP).next().unwrap_or(""), width)
        };
        paint_action_hint(&hint)
    }
}
