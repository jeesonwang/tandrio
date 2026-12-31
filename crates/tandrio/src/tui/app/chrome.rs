use super::*;

const ACTION_SEP: &str = " · ";

fn muted_span(theme: ThemePreference, text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(rgb(theme.colors().muted)))
}

fn key_span(theme: ThemePreference, text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(rgb(theme.colors().fg)))
}

/// Keys use FG, descriptions use MUTED, and separators use the darker DIM.
pub(super) fn paint_action_hint(theme: ThemePreference, hint: &str) -> Line<'static> {
    if hint.is_empty() {
        return Line::default();
    }
    let mut spans = Vec::new();
    for (index, item) in hint.split(ACTION_SEP).enumerate() {
        if item.is_empty() {
            continue;
        }
        if index > 0 && !spans.is_empty() {
            spans.push(Span::styled(
                ACTION_SEP,
                Style::default().fg(rgb(theme.colors().dim)),
            ));
        }
        match item.split_once(' ') {
            Some((key, rest)) => {
                if !key.is_empty() {
                    spans.push(key_span(theme, key));
                }
                spans.push(muted_span(theme, format!(" {rest}")));
            }
            None => spans.push(key_span(theme, item)),
        }
    }
    Line::from(spans)
}

pub(super) fn approval_hints(
    state: &PermissionCardState,
    width: usize,
    unavailable: bool,
    pageable: bool,
    details: bool,
    nav: Option<&str>,
) -> String {
    let fit = |labels: &[&str]| {
        labels
            .iter()
            .find(|s| s.width() <= width)
            .copied()
            .unwrap_or_default()
            .to_owned()
    };
    if state.focus != PermissionFocus::Review {
        let review = "Tab review approval";
        return if state.focus == PermissionFocus::Composer {
            fit(&[
                "Tab review approval · Draft not sent",
                review,
                "Tab review",
                "Tab",
            ])
        } else {
            fit(&[review, "Tab review", "Tab"])
        };
    }
    if state.guidance_active {
        return fit(&["Enter send · Esc back", "Esc back", "Esc"]);
    }
    let deny = if unavailable {
        "n/Esc deny"
    } else {
        "Esc deny"
    };
    if deny.width() > width {
        return fit(&["Esc"]);
    }
    // Reserve in priority order, then draw in reading order.
    let mut remaining = width - deny.width();
    let mut reserve = |item: &str| {
        let cost = ACTION_SEP.width() + item.width();
        if cost > remaining {
            return false;
        }
        remaining -= cost;
        true
    };
    let nav = nav.filter(|s| reserve(s));
    let mut parts = Vec::with_capacity(6);
    if !unavailable {
        let arrows = if state.edit_preview {
            "↑↓ diff"
        } else {
            "↑↓ select"
        };
        for item in [
            Some(arrows),
            pageable.then_some("PgUp/PgDn"),
            Some("Enter confirm"),
        ]
        .into_iter()
        .flatten()
        {
            if reserve(item) {
                parts.push(item);
            }
        }
    }
    parts.push(deny);
    if !unavailable && details {
        let detail = match (state.classifier_reason.is_some(), state.expanded) {
            (true, false) => "→ details",
            (true, true) => "← less",
            (false, false) => "Ctrl+F details",
            (false, true) => "Ctrl+F less",
        };
        if reserve(detail) {
            parts.push(detail);
        }
    }
    if let Some(short) = nav {
        let full = match short {
            "F6 Agent" => "F6 View agent",
            "F6 Root" => "F6 View root",
            _ => short,
        };
        parts.push(if full.width() <= remaining + short.width() {
            full
        } else {
            short
        });
    }
    parts.join(ACTION_SEP)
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

fn build_scrollback_action_hints(
    has_targets: bool,
    selection: Option<InteractionTarget>,
    activity_state: &ActivityState,
    activity_units: &[ActivityUnit],
    transcript: &TranscriptModel,
    extra_esc: Option<&'static str>,
) -> ActionHints {
    let mut full = Vec::new();
    // Names the direction `toggle_selected_collapsed` will take.
    let mut compact_enter: Option<&str> = None;
    if has_targets {
        full.push("↑/↓ select");
    }
    match selection {
        Some(InteractionTarget::GroupHeader(id)) => {
            if activity_state.expanded(id) {
                compact_enter = Some("Enter fold");
                full.push("← collapse");
            } else {
                compact_enter = Some("Enter expand");
                full.push("→ expand");
            }
        }
        Some(InteractionTarget::Member(id))
            if matches!(
                transcript.entry(id),
                Some(TranscriptEntry::SubagentRow { .. })
            ) =>
        {
            compact_enter = Some("Enter open agent");
            full.push("Enter open agent");
        }
        Some(InteractionTarget::Member(id)) => {
            match super::navigation::entry_member_collapsed(transcript, id) {
                Some(false) => {
                    compact_enter = Some("Enter fold");
                    full.push("← collapse");
                }
                Some(true) => {
                    compact_enter = Some("Enter expand");
                    full.push("→ expand");
                    if group_id_of(activity_units, id).is_some() {
                        full.push("← collapse group");
                    }
                }
                None => {
                    if group_id_of(activity_units, id).is_some() {
                        full.push("← collapse group");
                    }
                }
            }
        }
        None => {}
    }
    full.push("Tab to input");
    if let Some(esc) = extra_esc {
        full.push(esc);
    }
    let mut compact = Vec::new();
    if let Some(enter) = compact_enter {
        compact.push(enter);
    }
    compact.push("Tab to input");
    if let Some(esc) = extra_esc {
        compact.push(esc);
    }
    ActionHints::parts(full, compact)
}

pub(super) fn subagent_composer_target_label(agent_path: &str, budget: usize) -> String {
    if budget == 0 || agent_path.is_empty() {
        return String::new();
    }
    let relative = agent_path.strip_prefix("/root/").unwrap_or(agent_path);
    let leaf = relative.rsplit('/').next().unwrap_or(relative);
    let prefix = if budget >= 24 {
        "Message @"
    } else if budget >= 6 {
        "@"
    } else {
        ""
    };
    let available = budget.saturating_sub(prefix.len());
    let target = if relative.width() <= available {
        relative
    } else {
        leaf
    };
    let name = super::super::render::truncate_middle(target, available);
    format!("{prefix}{name}")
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
            self.theme,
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
        if self.active_subagent_view().is_some() {
            return None;
        }
        if self.replace_pending {
            None
        } else if self.editing_queue.is_some() {
            self.queue_edit_can_save().then_some("Enter save")
        } else if !self.input.buffer().trim().is_empty()
            || !self.input.image_spans().is_empty()
            || self.input.has_pending_continuation()
        {
            if self.transcript.running_prompt_id().is_none() {
                Some("Enter send")
            } else if self.steer {
                Some("Enter steer")
            } else {
                Some("Enter queue")
            }
        } else {
            None
        }
    }

    fn failed_prompt_hints(&self) -> Option<ActionHints> {
        use crate::tui::input_box::PromptRecall;

        let prompt = self.transcript.failed_prompt()?;
        if !self.input.is_empty()
            || self.replace_pending
            || self.editing_queue.is_some()
            || self.queue_review_available()
            || self.transcript.running_prompt_id().is_some()
            || self.turn_status.animation_active()
        {
            return None;
        }
        Some(match self.input.prompt_recall(prompt) {
            PromptRecall::Text => ActionHints::new(
                "↑ edit last prompt · /model switch · /status details",
                "↑ edit · /model · /status",
            ),
            PromptRecall::TextWithoutImages => ActionHints::new(
                "↑ edit text · reattach images · /model · /status",
                "↑ edit text · reattach images",
            ),
            PromptRecall::ImagesOnly => {
                ActionHints::new("reattach images · /model · /status", "reattach images")
            }
            PromptRecall::Unavailable => {
                ActionHints::new("/model switch · /status details", "/model · /status")
            }
        })
    }

    fn composer_action_hints(&self, unread: usize) -> ActionHints {
        match self.root_history_notice() {
            Some(crate::ui::HistoryNotice::Refreshing) => {
                return ActionHints::single("Refreshing history…")
            }
            Some(crate::ui::HistoryNotice::Outdated(_)) => {
                return ActionHints::new("History outdated · F5 retry", "F5 retry")
            }
            None => {}
        }
        if self.active_subagent_view().is_some() {
            let mut full = Vec::new();
            let mut compact = Vec::new();
            let has_draft = !self.input.buffer().trim().is_empty()
                || !self.input.image_spans().is_empty()
                || self.input.has_pending_continuation();
            if !self.replace_pending && has_draft {
                let hint = if self.subagent_draft_is_local() {
                    "Enter run"
                } else {
                    self.subagent_submit_blocker().unwrap_or("Enter send")
                };
                full.push(hint);
                compact.push(hint);
            }
            if let Some(cancel) = self.subagent_cancel_status_line() {
                full.push(cancel);
                compact.push(cancel);
            }
            if self.question_help_available() {
                full.push("? help");
                if compact.is_empty() {
                    compact.push("? help");
                }
            }
            full.push("Esc back");
            compact.push("Esc back");
            return ActionHints::parts(full, compact);
        }
        if unread == 0 {
            if let Some(hints) = self.failed_prompt_hints() {
                return hints;
            }
        }
        let mut full = Vec::new();
        let mut compact = Vec::new();
        let jump;
        let short_jump;
        if unread > 0 {
            let noun = if unread == 1 { "reply" } else { "replies" };
            jump = format!("Tab view {unread} agent {noun}");
            short_jump = format!("Tab {unread} {noun}");
            full.push(jump.as_str());
            compact.push(short_jump.as_str());
        }
        if let Some(action) = self.composer_action() {
            full.push(action);
            compact.push(action);
        }
        if self.editing_queue.is_some() {
            full.push("Esc cancel");
            compact.push("Esc");
        } else {
            if !self.replace_pending
                && self.transcript.running_prompt_id().is_some()
                && (!self.input.buffer().trim().is_empty() || !self.input.image_spans().is_empty())
            {
                full.push(if self.steer {
                    "Ctrl+Q queue"
                } else {
                    "Ctrl+O steer"
                });
            }
            if self.question_help_available() {
                full.push("? help");
                if compact.is_empty() {
                    compact.push("? help");
                }
            }
        }
        ActionHints::parts(full, compact)
    }

    fn scrollback_action_hints(&self) -> ActionHints {
        if let Some(view) = self.active_subagent_view() {
            return build_scrollback_action_hints(
                !view.scrollback.interactive_targets().is_empty(),
                view.selection,
                &view.activity_state,
                &view.activity_units,
                &view.transcript,
                Some("Esc back"),
            );
        }
        build_scrollback_action_hints(
            !self.scrollback.interactive_targets().is_empty(),
            self.selection,
            &self.activity_state,
            &self.activity_units,
            &self.transcript,
            None,
        )
    }

    fn queue_action_hints(&self, width: usize) -> ActionHints {
        if !self.queue_actions_visible() {
            return ActionHints::new(
                "Resize to review · Esc back · Ctrl+C stop turn",
                "Esc · Ctrl+C stop",
            );
        }
        if self.queue_selection_offscreen() {
            return ActionHints::new("↑/↓ select · Esc back", "↑/↓ · Esc");
        }
        if self.queue_interrupt_valid() {
            return ActionHints::new(
                "Stop the current task and run this message? · y yes · n cancel",
                "Stop & run? y/n",
            );
        }
        let pane = self.overlays.queue.as_ref().expect("focused queue");
        let selected = self.queued.get(pane.selected).filter(|item| !item.leased);
        let mut full = Vec::new();
        let mut compact = Vec::new();
        if !self.queued.is_empty() {
            full.push("↑/↓ select");
            compact.push("↑/↓");
        }
        if self.queued.len() > 1
            && self.queued.get(pane.selected).is_some()
            && !self.queued.iter().any(|item| item.leased)
        {
            full.push("j/k reorder");
            compact.push("j/k move");
        }
        if let Some(item) = selected {
            let editing = self
                .editing_queue
                .as_ref()
                .is_some_and(|session| session.prompt_id == item.prompt_id);
            if !editing
                && !self.queue_edit_has_changes()
                && protocol::validate_image_spans(&item.text, &item.image_spans).is_ok()
            {
                full.push("e edit");
                compact.push("e edit");
            }
            full.push("d delete");
            compact.push("d delete");
            if self.transcript.running_prompt_id().is_some() {
                if item.kind == shell::QueuedKind::Prompt
                    && !item.inject
                    && (!editing || self.queue_edit_can_save())
                {
                    full.push("Enter steer");
                    compact.insert(0, "Enter steer");
                }
                if self.editing_queue.is_none() {
                    full.push("x interrupt & run");
                    compact.push("x interrupt");
                }
            }
        }
        full.extend(["Esc back", "Ctrl+C stop turn"]);
        compact.push("Esc back");
        if compact.join(ACTION_SEP).width() > width {
            compact.retain(|s| matches!(*s, "Enter steer" | "x interrupt"));
            compact.push("Esc");
            if compact.join(ACTION_SEP).width() > width {
                compact.retain(|s| *s != "x interrupt");
            }
        }
        ActionHints::parts(full, compact)
    }

    pub(super) fn approval_hint_text(
        &self,
        state: &PermissionCardState,
        width: usize,
        unavailable: bool,
        plan: Option<&super::approval_layout::ApprovalLayout>,
        nav: Option<&str>,
    ) -> String {
        let hint = approval_hints(
            state,
            width,
            unavailable,
            plan.is_some_and(|p| p.pageable()),
            plan.is_some_and(|p| p.has_details()),
            nav,
        );
        if state.focus == PermissionFocus::Overlay {
            let (label, text) = self.interrupted_editor().unwrap_or(("Editor", ""));
            let prefix = format!("{hint} · {label} ");
            if prefix.width() <= width {
                let (tail, _) =
                    crate::tui::input_box::edit_window(text, text.len(), width - prefix.width());
                return format!("{prefix}{tail}");
            }
        }
        hint
    }

    fn context_action_hints(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
    ) -> Option<ActionHints> {
        let hints = if let Some(state) = &self.permission {
            ActionHints::single(&self.approval_hint_text(
                state,
                width,
                permission_overlay::unavailable_hint(self).is_some(),
                self.approval_layout.as_ref(),
                None,
            ))
        } else if let Some(state) = &self.question {
            if state.is_editing_other() {
                ActionHints::new("Enter confirm · Esc back", "Esc back")
            } else if state.is_multi_select() {
                ActionHints::new(
                    "↑/↓ move · Space toggle · Enter submit · Esc cancel",
                    "Space toggle · Enter · Esc",
                )
            } else {
                ActionHints::new(
                    "↑/↓ select · 1-5 pick · Enter choose · Esc cancel",
                    "Enter choose · Esc",
                )
            }
        } else if self.overlays.is_open(OverlayKind::NewSessionConfirm) {
            ActionHints::new(
                "↑/↓ select · Enter choose · y stop and continue · n/Esc cancel",
                "y stop · Esc",
            )
        } else if self.overlays.session_confirm.is_some() {
            ActionHints::new(
                "↑/↓ select · Enter choose · y delete · n/Esc cancel",
                "y delete · Esc",
            )
        } else if let Some(state) = self.overlays.rewind.as_ref() {
            match state {
                _ if self.overlays.rewind_blocked() => {
                    ActionHints::new("↑/↓ select · Esc cancel", "Esc cancel")
                }
                RewindState::Picker { points, selected } => list_action_hints(
                    !points.is_empty(),
                    points.get(*selected).map(|_| "Enter review"),
                    "Esc cancel",
                ),
                RewindState::Confirm { .. } => ActionHints::new(
                    "↑/↓ select · Enter choose · y rewind · n/Esc cancel",
                    "y rewind · Esc",
                ),
            }
        } else if self.modal_is_open() {
            ActionHints::single("")
        } else if let Some(state) = self.overlays.copy.as_ref() {
            list_action_hints(
                !state.items.is_empty(),
                state.items.get(state.selected).map(|_| "Enter copy"),
                "Esc close",
            )
        } else if let Some(state) = self.overlays.subagents.as_ref() {
            if state.selection_invalidated {
                ActionHints::new(
                    "Selection removed · ↑/↓ select · Esc close",
                    "↑/↓ select · Esc",
                )
            } else if !self.subagents.is_empty() {
                ActionHints::new("↑/↓ select · Enter open · Esc close", "↑/↓ · Enter · Esc")
            } else {
                ActionHints::new("Esc close", "Esc")
            }
        } else if let Some(state) = self.overlays.effort.as_ref() {
            let action = state.levels.get(state.selected).map(|_| "Enter choose");
            list_action_hints(!state.levels.is_empty(), action, "Esc close")
        } else if self.overlays.fork.is_some() {
            let compact = [
                "↑/↓ · Space remember · Enter · Esc",
                "↑/↓ · Space · Enter · Esc",
                "↑/↓ Space Enter Esc",
                "Space Enter Esc",
                "Enter · Esc",
            ]
            .into_iter()
            .find(|hint| hint.width() <= width)
            .unwrap_or("Esc");
            ActionHints::new(
                "↑/↓ select · Space remember · Enter confirm · Esc cancel",
                compact,
            )
        } else if self.overlays.permissions.is_some() {
            list_action_hints(true, Some("Enter choose"), "Esc close")
        } else if let Some(rename) = &self.overlays.rename {
            if rename.buffer.trim().is_empty() {
                ActionHints::new("Esc cancel", "Esc")
            } else {
                ActionHints::new("Enter save · Esc cancel", "Enter save · Esc")
            }
        } else if let Some(history) = self.overlays.prompt_history.as_ref() {
            list_action_hints(
                history.match_count() > 0,
                history
                    .selected(&self.overlays.modal_list)
                    .map(|_| "Enter replace"),
                "Esc close",
            )
        } else if self.overlays.queue_focused() {
            self.queue_action_hints(width)
        } else if slash_open
            && (self.replace_pending
                || self.focus != Focus::Input
                || matches!(
                    self.root_history_notice(),
                    Some(crate::ui::HistoryNotice::Refreshing)
                ))
        {
            ActionHints::new("↑/↓ select · Tab complete · Esc close", "↑/↓ · Tab · Esc")
        } else if slash_open {
            if let Some(reason) = self
                .subagent_submit_blocker()
                .filter(|_| !self.subagent_draft_is_local())
            {
                return Some(ActionHints::new(
                    format!("↑/↓ select · Tab complete · {reason} · Esc close"),
                    format!("{reason} · Esc"),
                ));
            }
            ActionHints::new(
                "↑/↓ select · Tab complete · Enter run · Esc close",
                "↑/↓ · Tab · Enter · Esc",
            )
        } else if mention_open {
            if self.mention_hits.is_empty() {
                if self.mention_searching || self.replace_pending || self.focus != Focus::Input {
                    ActionHints::single("Esc close")
                } else if self.editing_queue.is_some() {
                    ActionHints::new("Enter save · Esc close", "Enter save · Esc")
                } else if let Some(reason) = self.subagent_submit_blocker() {
                    ActionHints::new(format!("{reason} · Esc close"), "Esc close")
                } else {
                    ActionHints::new("Enter submit · Esc close", "Enter submit · Esc")
                }
            } else if self.replace_pending {
                ActionHints::new("↑/↓ select · Esc close", "Esc")
            } else {
                ActionHints::new(
                    "↑/↓ select · Enter insert · Esc close",
                    "Enter insert · Esc",
                )
            }
        } else {
            return None;
        };
        Some(hints)
    }

    #[cfg(test)]
    pub(super) fn prepare_action_line(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
    ) -> Line<'static> {
        self.prepare_action_line_with_unread(
            width,
            slash_open,
            mention_open,
            self.transcript.unseen_agent_replies.len(),
        )
    }

    pub(super) fn prepare_action_line_with_unread(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
        unread: usize,
    ) -> Line<'static> {
        let hints = self
            .context_action_hints(width, slash_open, mention_open)
            .unwrap_or_else(|| {
                if self.focus == Focus::Scrollback {
                    self.scrollback_action_hints()
                } else {
                    self.composer_action_hints(unread)
                }
            });
        let hint = if hints.full.width() <= width {
            hints.full
        } else if hints.compact.width() <= width {
            hints.compact
        } else {
            truncate_ellipsis(hints.compact.split(ACTION_SEP).next().unwrap_or(""), width)
        };
        paint_action_hint(self.theme, &hint)
    }
}
