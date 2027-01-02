use super::super::card::{compact_edit_review, edit_preview_rows, ScreenLayout, EDIT_PREVIEW_ROWS};
use super::super::rail::activity::RailGroupKind;
use super::super::rail::{
    plan_rail, RailBlock, RailChanges, RailControl, RailFrame, RailInput, RailTodoMode,
};
use super::super::turn_status::ActivityCounts;
use super::super::TodoPalette;
use super::activity_rail::{paint_activity_group, placed, RailActivityPaint};
use super::frame_commit::FrameCommit;
use super::queue::QueuePresentation;
use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FrameOutcome {
    Painted,
    Resized(Rect),
    Skipped,
}

impl TuiView {
    fn prepare_follow_cue(&self, area: Rect) -> (Option<Line<'static>>, Rect) {
        let width = area.width as usize;
        let Some(label) = follow_cue_label(self.new_output, width) else {
            return (None, Rect::default());
        };
        let used = UnicodeWidthStr::width(label) as u16;
        let left = area.width.saturating_sub(used) / 2;
        let button = Rect::new(area.x.saturating_add(left), area.y, used, 1);
        let hovered = self
            .pointer_position
            .is_some_and(|point| button.contains(point));
        let line = centered_label_line(label, width, follow_cue_style(self.theme, hovered));
        (Some(line), button)
    }

    pub(super) fn draw_at(&mut self, now: Instant) -> io::Result<()> {
        self.poll_branch(now);
        self.poll_prompt_history();
        self.draw_frame(now)
    }

    pub(super) fn draw_frame(&mut self, now: Instant) -> io::Result<()> {
        self.draw_with_startup_card(now, None)
    }

    pub(crate) fn draw_with_startup_card(
        &mut self,
        now: Instant,
        mut startup: Option<&mut crate::tui::startup_trust::TrustCard>,
    ) -> io::Result<()> {
        let size = self.terminal.size();
        #[cfg(test)]
        let size = if std::mem::take(&mut self.fail_next_frame_size) {
            Err(io::Error::other("injected terminal size failure"))
        } else {
            size
        };
        // A failed size query returns before draw_for_area can invalidate the frame.
        let size = size.inspect_err(|_| {
            self.painted_slash = None;
            self.invalidate_unpainted_approval();
        })?;
        let mut area = Rect::new(0, 0, size.width, size.height);
        let mut retried = false;
        while let FrameOutcome::Resized(actual) =
            self.draw_for_area(now, startup.as_deref_mut(), area)?
        {
            // Let the next tick handle continuous resizing. The startup prompt
            // must actually be painted before its caller can accept input.
            if retried && startup.is_none() {
                break;
            }
            area = actual;
            retried = true;
        }
        Ok(())
    }

    /// Only painted frames may advance the displayed session state.
    pub(super) fn draw_for_area(
        &mut self,
        now: Instant,
        startup: Option<&mut crate::tui::startup_trust::TrustCard>,
        expected: Rect,
    ) -> io::Result<FrameOutcome> {
        if expected.is_empty() {
            self.invalidate_unpainted_frame();
            if let Some(card) = startup {
                card.clear_layout();
            }
            // Reset Ratatui's previous buffer even when the terminal is restored
            // to exactly the same size before the next draw.
            if (self.width, self.height) != (expected.width, expected.height) {
                self.terminal.resize(expected)?;
            }
            self.width = expected.width;
            self.height = expected.height;
            return Ok(FrameOutcome::Skipped);
        }
        // The backend can resize before we receive Event::Resize.
        if (self.width, self.height) != (expected.width, expected.height) {
            self.permission_text_selection = None;
        }
        self.width = expected.width;
        self.height = expected.height;
        self.consume_subagent_open_request();
        let hide_modals = self.permission.is_some()
            || self.question.is_some()
            || self.overlays.session_confirm.is_some()
            || self.overlays.rewind.is_some();
        // All painters, including history and the footer, read the same palette.
        // Restore the saved theme even when the terminal resizes or drawing fails.
        let saved_theme = self.theme;
        self.theme = self
            .overlays
            .modal_list
            .setting_picker
            .as_deref()
            .filter(|_| !hide_modals && self.overlays.settings.is_some())
            .and_then(settings_overlay::SettingPicker::preview_theme)
            .unwrap_or(saved_theme);
        let result = self.paint_for_area(now, startup, expected, hide_modals);
        self.theme = saved_theme;
        result
    }

    fn paint_for_area(
        &mut self,
        now: Instant,
        startup: Option<&mut crate::tui::startup_trust::TrustCard>,
        expected: Rect,
        hide_modals: bool,
    ) -> io::Result<FrameOutcome> {
        let theme = self.theme;
        let decorations = theme.decorations();
        self.sync_queue_card_slot();
        self.sync_mention_list();
        self.discard_stale_task_toast();
        let old_column_width = self.geometry.transcript_area.width as usize;
        let previous_scroll = (self.scroll, self.anchor);
        let previous_stack = self.frame_stack_cols;
        let visible_anchor = if self.follow {
            None
        } else {
            self.first_content_line(self.scroll, self.page as usize)
                .and_then(|line| self.scrollback.anchor_at(line))
                .or(self.anchor)
        };
        let slash_open = self.slash_card_open();
        let mention_open = self.mention_card_open();
        let subagent_active = self.active_subagent_view().is_some();
        let slash_entries = if slash_open {
            self.slash_entries()
        } else {
            Vec::new()
        };
        let completion_limit = if self.height <= 20 {
            self.height.saturating_sub(9).clamp(1, 5) as usize
        } else {
            MAX_BODY_ROWS
        };
        let mention_rows = if mention_open {
            self.mention_hits.len().max(1).min(completion_limit)
        } else {
            0
        };
        let OverlayLayout {
            prompt_history_rows,
            copy_rows,
            effort_rows,
            permissions_rows,
            fork_rows,
            rename_rows,
            rewind_rows,
            session_confirm_rows,
        } = self.overlays.layout();
        let ghost = self.composer_ghost(slash_open);
        let footer_width = self.content_cols();
        // Probe the maximum overlay only for Commands. The final column width
        // determines how many rows its descriptions actually need.
        let slash_rows = if self.question.is_some() {
            slash_entries.len().min(completion_limit)
        } else if slash_entries.is_empty() {
            0
        } else {
            MAX_BODY_ROWS
        };
        let fixed_slash_rows = slash_rows
            .max(prompt_history_rows)
            .max(rewind_rows)
            .max(session_confirm_rows)
            .max(copy_rows)
            .max(effort_rows)
            .max(permissions_rows)
            .max(fork_rows)
            .max(rename_rows)
            .max(mention_rows);
        let card_header_rows = if self.overlays.prompt_history.is_some() {
            prompt_history_overlay::SEARCH_HEADER_ROWS
        } else {
            0
        };
        let card_footer_rows = if self
            .overlays
            .subagents
            .as_ref()
            .is_some_and(|state| state.selection_invalidated)
        {
            1
        } else {
            0
        };
        let measure = FrameMeasure {
            expand_toast: startup.is_none()
                && !self.card_slot_occupied()
                && !self.overlays.queue_focused(),
            now,
            footer_width,
            fixed_slash_rows,
            card_header_rows,
            card_footer_rows,
            ghost: &ghost,
        };
        // A resize may already have opened the list, including in the rail.
        // Don't let the hint itself keep the list compact at the breakpoint.
        let hint = self.take_todo_expansion_hint();
        // First measure without the inline copy. Otherwise its own height could
        // prevent a short edit from ever fitting after a resize.
        let root_edit = self.permission.as_mut().and_then(|card| {
            let id = card.root_edit_entry?;
            let visible = card.root_edit_visible.as_mut()?;
            Some((id, std::mem::replace(visible, true)))
        });
        let mut pass = self.open_rail_or_full(measure);
        if let Some(hint) = hint.filter(|_| {
            !self.todos.is_empty()
                && pass.screen.todo_list.height < 3
                && !pass
                    .rail_frame
                    .as_ref()
                    .is_some_and(|rail| rail.todo == RailTodoMode::Card)
        }) {
            self.toast = Some(hint);
            pass = self.open_rail_or_full(measure);
        }
        let modal_toast = self.modal_toast_reserved();
        let mut width_changed = self.sync_frame_transcript(&pass, old_column_width, visible_anchor);
        if let Some((id, previously_visible)) = root_edit {
            let page = pass.screen.transcript.height as usize;
            let (offset, _) = self.transcript_offsets(page);
            // Sticky headers cover the beginning of the content window.
            let visible = self.first_content_line(offset, page).is_some_and(|first| {
                self.scrollback
                    .tool_display_fully_visible(id, first..offset + page)
            });
            let card = self.permission.as_mut().expect("measured root edit");
            card.root_edit_visible = Some(visible);
            if visible != previously_visible {
                self.invalidate_permission_input();
                self.permission_text_selection = None;
            }
            if !visible {
                let inline = self.open_rail_or_full(measure);
                // Changing card height may also suppress the rail. Only a change of
                // column width requires rebuilding the wrapped transcript.
                if pass.column_width != inline.column_width {
                    (self.scroll, self.anchor) = previous_scroll;
                    width_changed =
                        self.sync_frame_transcript(&inline, old_column_width, visible_anchor);
                } else if let Some(anchor) = visible_anchor {
                    self.restore_visible_anchor(anchor, inline.screen.transcript.height as usize);
                }
                pass = inline;
            }
        }
        self.rail_budget_height = pass.rail_budget_height;
        self.rail_layout_suppressed = pass.rail_layout_suppressed;
        let reflow_anchor =
            visible_anchor.filter(|_| width_changed || self.page != pass.screen.transcript.height);
        // Only the accepted width may decide the cue. A candidate uses neither
        // the old wrapped line count nor the previous frame's cue allocation.
        let cue_active = self.allocate_follow_cue(&mut pass);
        let FramePass {
            mut approval,
            mut screen,
            toast_wrap,
            status_line,
            rail_frame,
            ..
        } = pass;
        if let Some(anchor) = visible_anchor.filter(|_| {
            width_changed || self.page != screen.transcript.height || reflow_anchor.is_some()
        }) {
            self.restore_visible_anchor(anchor, screen.transcript.height as usize);
        }
        // The rail has its own separator. Keep one left-column cell for the
        // message outline so selection cannot overwrite text or that separator.
        if screen.rail.width > 0 {
            screen.transcript.width = screen.transcript.width.saturating_sub(1);
        }
        self.position_card(&mut screen);
        let slash = self.layout_slash(&screen, &slash_entries);
        if let Some(layout) = &slash {
            screen.card = layout.outer;
        }
        // Use the last screen row only as a fallback if the popup has no usable border.
        let toast_area = if modal_toast {
            Rect::new(
                screen.input.x,
                self.height.saturating_sub(1),
                screen.input.width,
                1,
            )
        } else {
            screen.toast
        };
        let overlay_area = self.overlay_area_for(screen.rail);
        let previous_queue_area = self.geometry.queue_list_area;
        self.geometry.queue_list_area = screen.queue_list;
        let cue_visible = screen.cue.height > 0 && cue_active && self.can_show_follow_cue();
        let footer_status_line = if screen.footer.height >= 2 {
            Some(self.prepare_status_line(footer_width))
        } else {
            None
        };
        let permission_text =
            super::super::permission_label(self.bypass, self.accept_edits, self.auto_approve);
        let mode_style =
            permission_mode_style(theme, self.bypass, self.accept_edits, self.auto_approve);
        let (cue_line, cue_button) = if cue_visible {
            self.prepare_follow_cue(screen.cue)
        } else {
            (None, Rect::default())
        };
        let max_input_rows = screen.input.height.saturating_sub(2).clamp(1, 6) as usize;
        let input_inner = if screen.input.height >= 2 {
            screen.input.width.saturating_sub(2) as usize
        } else {
            screen.input.width.max(1) as usize
        };
        let input_layout = self.layout_composer(input_inner, max_input_rows, &ghost);
        let page = screen.transcript.height;
        let total = self.scrollback.total_lines();
        let (offset, follow_off) = self.transcript_offsets(page as usize);
        let child_open = !self.subagent_view_stack.is_empty();
        let watermark = decorations.watermark.filter(|_| {
            !child_open
                && startup.is_none()
                && self.transcript.entries().is_empty()
                && !self.turn_status.animation_active()
                && !slash_open
                && !mention_open
                && !self.modal_overlay_open()
        });
        self.visible_running_agent = !child_open
            && self.scrollback.refresh_running_agents(
                offset,
                page as usize,
                self.agent_frame,
                chrono::Local::now(),
            );
        let slots = if child_open {
            Vec::new()
        } else {
            self.transcript_slots(offset, page as usize)
        };
        // Forecast the footer count without consuming replies before the flush.
        let unread = &self.transcript.unseen_agent_replies;
        let remaining_replies =
            if !child_open && startup.is_none() && !self.card_slot_occupied() && !unread.is_empty()
            {
                let mut remaining = unread.clone();
                for hit in slots
                    .iter()
                    .filter_map(|slot| slot.line().and_then(|line| self.scrollback.line_hit(line)))
                    .filter(|hit| hit.interactive_header)
                {
                    if let InteractionTarget::Member(id) = hit.target {
                        remaining.retain(|unseen| *unseen != id);
                    }
                }
                Some(remaining)
            } else {
                None
            };
        let unread_count = remaining_replies.as_ref().map_or(unread.len(), Vec::len);
        let mut transcript_lines = if child_open && page > 0 {
            self.child_transcript_lines(page as usize, screen.transcript.width as usize)
        } else if page > 0 {
            self.visible_transcript_lines(&slots)
        } else {
            Vec::new()
        };
        if !child_open {
            while transcript_lines.len() < page as usize {
                transcript_lines.push(pad_line_to_width(
                    Line::default(),
                    screen.transcript.width as usize,
                ));
            }
        }
        let selection_highlights = if let Some(child) = self.active_subagent_view() {
            self.selection_highlights(&child.selection_slots(page as usize))
        } else {
            self.selection_highlights(&slots)
        };

        let permission_hint = approval.as_ref().and_then(|plan| {
            if self.permission.as_ref().is_some_and(|s| s.edit_preview)
                && !self.has_diff_viewport(screen.transcript.height)
            {
                Some("Resize")
            } else {
                permission_overlay::layout_hint(self, &plan.layout, &plan.body.action)
            }
        });
        let card = self.prepare_card(
            &screen,
            screen.card.width.saturating_sub(2) as usize,
            slash.as_ref(),
            &slash_entries,
            mention_open,
            approval.as_ref(),
            permission_hint.is_some(),
        );

        let QueuePresentation {
            lines: queue_list_lines,
            row_hits: queue_row_hits,
        } = self.prepare_queue_list(&screen);
        let subagent_target_path = self
            .active_subagent_view()
            .map(|view| view.agent_path.clone());
        let subagent_cancel_status = self.subagent_cancel_status_line();
        let confirming = self.permission.is_none()
            && (self.overlays.session_confirm.is_some()
                || matches!(self.overlays.rewind, Some(RewindState::Confirm { .. })));
        let confirmation_visible = confirming
            && card.layout.as_ref().is_some_and(|layout| {
                layout
                    .row_hits
                    .iter()
                    .any(|(index, area)| *index == 0 && !area.is_empty())
            });
        let picker_open = self.overlays.permissions.is_some() && !hide_modals && startup.is_none();
        let picker_visible = picker_open
            && card
                .layout
                .as_ref()
                .is_some_and(|layout| !layout.row_hits.is_empty());
        let action_area = Rect::new(
            screen.footer.x,
            screen
                .footer
                .y
                .saturating_add(u16::from(screen.footer.height >= 2)),
            screen.footer.width,
            screen.footer.height.min(1),
        );
        let mut approval_hint = None;
        let mut approval_entry = None;
        let mut approval_title = String::new();
        if let (Some(state), Some(plan), Some(layout)) =
            (&self.permission, approval.as_mut(), card.layout.as_ref())
        {
            use super::permission_navigation::{approval_chrome, approval_header_budget};
            // Keyboard navigation remains available even without a visible label.
            let target = self
                .approval_target()
                .filter(|_| startup.is_none() && !layout.outer.is_empty());
            let shown = target
                .as_ref()
                .filter(|_| self.height >= 7 && self.width >= 20);
            plan.body_available = permission_hint.is_none();
            if permission_hint.is_some() {
                plan.title = self.approval_heading(layout, permission_hint);
                plan.page_label.clear();
                plan.budget = approval_header_budget(
                    &plan.title,
                    layout.header.width as usize,
                    shown,
                    state.pending_count,
                );
            }
            let budget = &plan.budget;
            let nav = budget.label.filter(|_| budget.footer_nav);
            let hint = self.approval_hint_text(
                state,
                action_area.width as usize,
                permission_hint.is_some(),
                Some(plan),
                nav,
            );
            if nav.is_some() && (action_area.is_empty() || !hint.contains("F6 ")) {
                let fallback =
                    approval_header_budget(&plan.title, layout.header.width as usize, shown, 0);
                if !fallback.footer_nav {
                    plan.page_label.clear();
                    plan.budget = fallback;
                }
            }
            let title = format!("{}{}", plan.title, plan.page_label);
            let chrome = approval_chrome(&title, layout.header, &hint, action_area, &plan.budget);
            plan.finish_selection(&card.permission_footer_rows, &chrome.title);
            approval_hint = Some(hint);
            approval_title = chrome.title;
            approval_entry = target.and_then(|target| self.approval_entry(target, chrome.nav_rect));
        }
        // A copy notice can move a released selection with the whole card.
        // A pending count can reflow the rows even in the same rectangle.
        if let Some(frozen) = self.permission_text_selection.as_mut() {
            if let Some(plan) = approval.as_ref().filter(|plan| {
                let area = plan.layout.outer;
                frozen.area.x == area.x
                    && frozen.area.width == area.width
                    && frozen.area.height == area.height
                    && (!frozen.held || frozen.area.y == area.y)
                    && frozen.omissions == plan.omissions
                    && plan.sync_selection_lines(&mut frozen.lines)
            }) {
                frozen.area = plan.layout.outer;
            } else {
                self.permission_text_selection = None;
            }
        }
        let permission_selection_highlights = permission_overlay::selection_highlights(self);
        let action_line = if startup.is_some() || screen.footer.height == 0 {
            None
        } else if let Some(hint) = approval_hint {
            Some(super::chrome::paint_action_hint(theme, &hint))
        } else if picker_open && !picker_visible {
            let hint = if card
                .layout
                .as_ref()
                .is_none_or(|layout| layout.body.is_empty() || layout.body.width < 6)
            {
                "Resize"
            } else if footer_width >= "Esc close".len() {
                "Esc close"
            } else {
                "Esc"
            };
            Some(Line::styled(
                hint,
                Style::default().fg(rgb(theme.colors().muted)),
            ))
        } else if confirming && !confirmation_visible {
            Some(Line::styled(
                "Resize · Esc cancel",
                Style::default().fg(rgb(theme.colors().muted)),
            ))
        } else {
            Some(self.prepare_action_line_with_unread(
                footer_width,
                slash_open,
                mention_open,
                unread_count,
            ))
        };

        let actions_visible = action_line.is_some();
        let question_visible = self.permission.is_none()
            && startup.is_none()
            && card
                .layout
                .as_ref()
                .is_some_and(|layout| !layout.body.is_empty());
        let overlay: Vec<Line<'static>> = Vec::new();
        let input_focused = self.composer_has_focus() || self.editing_permission_draft();
        let input_highlights = self.input_highlights(&input_layout);
        let input_lines = input_layout.lines;
        let cursor_row = input_layout.cursor_row;
        let cursor_col = input_layout.cursor_col;
        debug_assert!(screen.heights_sum() <= self.height);
        let permission_guidance_active = self
            .permission
            .as_ref()
            .is_some_and(|state| state.guidance_active);
        let editing_behind_permission = self
            .permission
            .as_ref()
            .is_some_and(|state| state.focus != PermissionFocus::Review);
        let permission_choices_visible = card.is_permission
            && startup.is_none()
            && !permission_guidance_active
            && !editing_behind_permission
            && card
                .layout
                .as_ref()
                .is_some_and(|layout| !layout.row_hits.is_empty());
        let card_layout = card.layout.clone();
        let guidance_cursor_col = self.permission.as_ref().and_then(|state| {
            let width = card
                .layout
                .as_ref()
                .map(|c| c.footer.width as usize)
                .unwrap_or(0);
            permission_overlay::guidance_cursor_col(state, width)
        });
        let draw_status = if screen.status.height > 0 {
            status_line
        } else {
            None
        };
        let draw_toast = if toast_area.height > 0 {
            self.toast.as_ref().map(|toast| {
                toast.lines(
                    theme,
                    toast_area.width as usize,
                    toast_area.height as usize,
                    toast_wrap,
                )
            })
        } else {
            None
        };
        let box_cells = if child_open {
            Vec::new()
        } else {
            self.message_selection_box_cells(&slots, screen.transcript)
        };
        let mut chrome = if self.modal_is_open() {
            std::mem::take(&mut self.overlays.modal_chrome)
        } else {
            Default::default()
        };
        let pointer_position = self.pointer_position;
        let mut modal_list = std::mem::take(&mut self.overlays.modal_list);
        let mut modal_row_hits = Vec::new();
        let help_session = self
            .overlays
            .help
            .as_ref()
            .map(|state| state.session_id.clone());
        let draw_help = help_session.is_some() && !hide_modals;
        let settings_snapshot = self.overlays.settings.clone();
        let draw_settings = settings_snapshot.is_some() && !hide_modals;
        let skills_state = self.overlays.skills.clone();
        let draw_skills = skills_state.is_some() && !hide_modals;
        let skills_cwd = self.cwd.clone();
        let skills_home = dirs::home_dir();
        let skill_user_dir = self.skill_user_dir.as_deref();
        let config_path = self.config_path.as_deref();
        let mcps_state = self.overlays.mcps.clone();
        let draw_mcps = mcps_state.is_some() && !hide_modals;
        let resume_state = self.overlays.resume.clone();
        let draw_resume = resume_state.is_some() && !hide_modals;
        let tasks_state = self.overlays.tasks.clone();
        let draw_tasks = tasks_state.is_some() && !hide_modals;
        let tasks_sync_out = draw_tasks.then(|| std::sync::Arc::new(std::sync::Mutex::new(None)));
        let tasks_sync_in = tasks_sync_out.clone();
        let resume_cwd = self.cwd.clone();
        let resume_home = dirs::home_dir();
        let resume_now = SystemTime::now();
        let todo_hit = match rail_frame.as_ref() {
            Some(frame) if frame.todo_rows > 0 => {
                placed(frame.todo_area, rail_content_rect(screen.rail))
            }
            _ => screen.todo_list,
        };
        self.rail_todo_summary = rail_frame
            .as_ref()
            .is_some_and(|frame| frame.todo == RailTodoMode::Summary);
        if !self.todo_hidden && !self.rail_todo_summary && todo_hit.height > 0 {
            let current = if self.todo_scroll_manual {
                self.todo_scroll
            } else {
                self.todos
                    .iter()
                    .position(|item| item.status == tools::TodoStatus::InProgress)
                    .unwrap_or(0)
            };
            self.todo_scroll = clamp_todo_scroll_in(
                self.todos.len(),
                visible_todo_count(todo_hit.height),
                current,
            );
        }
        let palette = todo_palette(theme);
        let rail_now_ms = chrono::Utc::now().timestamp_millis();
        let rail_ctx = RailPaintCtx {
            todos: &self.todos,
            palette,
            scroll: self.todo_scroll,
            tick: self.animation_tick,
            now_ms: rail_now_ms,
            theme,
        };
        let mut rail_paint = rail_frame
            .as_ref()
            .map(|frame| rail_content_lines(frame, screen.rail, &rail_ctx))
            .unwrap_or_default();
        let rail_obscured = self.modal_card_open();
        if rail_obscured {
            rail_paint.controls.clear();
            rail_paint.lists.clear();
            rail_paint.running_cells.clear();
            rail_paint.has_elapsed_rows = false;
        }
        let rail_task_demand = rail_frame.as_ref().is_some_and(|frame| {
            frame.activity_groups().any(|plan| {
                plan.kind == RailGroupKind::BackgroundTasks
                    && plan.expanded
                    && (placed(plan.list, rail_content_rect(screen.rail)).height > 0
                        || placed(plan.status_area, rail_content_rect(screen.rail)).height > 0)
            })
        }) && !rail_obscured;
        let paint_rail =
            !rail_paint.lines.is_empty() && screen.rail.width > 0 && screen.rail.height > 0;
        let rail_area = screen.rail;
        let rail_lines = std::mem::take(&mut rail_paint.lines);
        let todo_lines = if rail_frame.as_ref().is_some_and(|frame| frame.todo_rows > 0)
            || screen.todo_list.height == 0
        {
            Vec::new()
        } else if self.todo_hidden {
            render_todo_summary(&self.todos, screen.todo_list.width as usize, palette)
        } else {
            render_todo_list_in(&self.todos, screen.todo_list, palette, self.todo_scroll)
        };

        let modal_notice = self.toast.as_ref().filter(|_| modal_toast);
        let changes_loading_new_turn = self.changes_loading_for_new_turn();
        let changes_turn_scope = self.changes_turn_scope();
        let changes_in_subagent = !self.subagent_view_stack.is_empty();
        let changes_snapshot = &self.changes;
        let changes_parent_id = self.bound_changes_session.as_str();
        let changes_parent_name = self.bound_changes_parent_name.as_deref();
        let show_list_modal = self.modal_is_open() && !hide_modals;
        let changes_state = self.overlays.changes.as_mut().filter(|_| !hide_modals);
        let detail_list_state = self.overlays.detail_list.as_mut().filter(|_| !hide_modals);
        let model_state = self.overlays.model.as_mut().filter(|_| !hide_modals);
        let agents_state = self.overlays.agents.as_mut().filter(|_| !hide_modals);
        let mut resized = None;
        let draw_result = self.terminal.try_draw({
            let resized = &mut resized;
            let chrome = &mut chrome;
            let modal_list = &mut modal_list;
            let modal_row_hits = &mut modal_row_hits;
            move |f| {
                let area = f.area();
                if area != expected {
                    // Abort before any widget writes or Ratatui flushes an outdated frame.
                    *resized = Some(area);
                    return Err(io::ErrorKind::Interrupted.into());
                }
                chrome.pointer_position = pointer_position;
                chrome.available_area = Some(overlay_area);
                chrome.composer_area = screen.input;
                let paint = theme_paint(theme);
                let clear_bg = match paint.screen_bg {
                    Some(color) => rgb(color),
                    None => Color::Reset,
                };
                let clear_fg = match paint.body_fg {
                    Some(color) => rgb(color),
                    None => Color::Reset,
                };
                let clear_style = Style::default().bg(clear_bg).fg(clear_fg);
                f.render_widget(Block::default().style(clear_style), area);
                let trans_a = screen.transcript;
                let overlay_a = screen.confirmation;
                let cue_a = screen.cue;
                let toast_a = toast_area;
                let status_a = screen.status;
                let input_a = screen.input;
                let footer_a = screen.footer;

                if trans_a.height > 0 {
                    f.render_widget(Paragraph::new(transcript_lines), trans_a);
                    if let Some(watermark) = watermark {
                        watermark.paint(f.buffer_mut(), trans_a);
                    }
                    render_text_selection(f, trans_a, &selection_highlights);
                }
                if !box_cells.is_empty() {
                    let buf = f.buffer_mut();
                    for (x, y, ch) in &box_cells {
                        if buf.area().contains(Position::new(*x, *y)) {
                            let cell = &mut buf[(*x, *y)];
                            cell.set_symbol(ch);
                            cell.set_fg(rgb(paint.palette.border_focus));
                            cell.modifier = Modifier::empty();
                        }
                    }
                }
                if overlay_a.height > 0 && !overlay.is_empty() {
                    f.render_widget(Paragraph::new(overlay), overlay_a);
                }
                if let Some(cue_line) = cue_line {
                    f.render_widget(Paragraph::new(cue_line), cue_a);
                }
                if let Some(status_line) = draw_status {
                    let status_row = Rect {
                        x: status_a.x,
                        y: status_a.bottom().saturating_sub(1),
                        width: status_a.width,
                        height: 1,
                    };
                    f.render_widget(Paragraph::new(status_line), status_row);
                }
                let todo_a = screen.todo_list;
                if todo_a.height > 0 {
                    f.render_widget(Paragraph::new(todo_lines), todo_a);
                }
                let queue_a = screen.queue_list;
                if queue_a.height > 0 && !queue_list_lines.is_empty() {
                    f.render_widget(Paragraph::new(queue_list_lines), queue_a);
                }
                if input_a.height > 0 {
                    let border_style = if subagent_target_path.is_some() {
                        let color = if input_focused {
                            paint.palette.border_focus
                        } else {
                            paint.palette.border
                        };
                        Style::default().fg(rgb(color))
                    } else {
                        mode_style.unwrap_or_else(|| {
                            let color = if input_focused {
                                paint.palette.border_focus
                            } else {
                                paint.palette.border
                            };
                            Style::default().fg(rgb(color))
                        })
                    };
                    let mut block = Block::default().border_style(border_style);
                    if input_a.height >= 2 {
                        block = block.borders(Borders::ALL).border_type(BorderType::Rounded);
                        let label_budget = (input_a.width as usize).saturating_sub(5);
                        if let Some(target_path) = subagent_target_path.as_deref() {
                            if label_budget > 0 {
                                let target_label = super::chrome::subagent_composer_target_label(
                                    target_path,
                                    label_budget,
                                );
                                if !target_label.is_empty() {
                                    block = block.title_top(
                                        Line::from(vec![
                                            Span::styled("─ ", border_style),
                                            Span::styled(
                                                target_label,
                                                Style::default().fg(rgb(paint.palette.dim)),
                                            ),
                                            Span::styled(" ", border_style),
                                        ])
                                        .left_aligned(),
                                    );
                                }
                                if let Some(cancel_label) = subagent_cancel_status {
                                    let label = truncate_ellipsis(cancel_label, label_budget);
                                    block = block.title_bottom(
                                        Line::from(vec![
                                            Span::styled(" ", border_style),
                                            Span::styled(
                                                label,
                                                Style::default().fg(rgb(paint.palette.dim)),
                                            ),
                                            Span::styled(" ─", border_style),
                                        ])
                                        .right_aligned(),
                                    );
                                }
                            }
                        } else if label_budget > 0 {
                            if let Some(badge) = decorations
                                .composer_badge
                                .filter(|badge| badge.width() <= label_budget)
                            {
                                block = block.title_top(
                                    Line::styled(format!(" {badge} ─"), border_style)
                                        .right_aligned(),
                                );
                            }
                            let label = truncate_ellipsis(permission_text, label_budget);
                            let label_style = mode_style
                                .unwrap_or_else(|| Style::default().fg(rgb(paint.palette.dim)));
                            block = block.title_bottom(
                                Line::from(vec![
                                    Span::styled(" ", border_style),
                                    Span::styled(label, label_style),
                                    Span::styled(" ─", border_style),
                                ])
                                .right_aligned(),
                            );
                        }
                    }
                    f.render_widget(
                        Paragraph::new(input_lines)
                            .style(Style::default().fg(clear_fg))
                            .block(block),
                        input_a,
                    );
                    if input_focused && startup.is_none() && input_a.height >= 2 {
                        let inner = input_a.inner(Margin::new(1, 1));
                        render_text_selection(f, inner, &input_highlights);
                        if inner.width > 0 && inner.height > 0 {
                            let x = inner
                                .x
                                .saturating_add(cursor_col)
                                .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
                            let y = inner
                                .y
                                .saturating_add(cursor_row)
                                .min(inner.y.saturating_add(inner.height.saturating_sub(1)));
                            f.set_cursor_position(Position::new(x, y));
                        }
                    }
                }
                if let Some(footer_status_line) = footer_status_line {
                    f.render_widget(
                        Paragraph::new(footer_status_line),
                        Rect {
                            x: footer_a.x,
                            y: footer_a.y,
                            width: footer_a.width,
                            height: 1,
                        },
                    );
                }
                if paint_rail {
                    let separator = vec![
                        Line::from(Span::styled(
                            "│",
                            Style::default().fg(rgb(paint.palette.dim))
                        ));
                        rail_area.height as usize
                    ];
                    f.render_widget(
                        Paragraph::new(separator),
                        Rect::new(rail_area.x, rail_area.y, 1, rail_area.height),
                    );
                    let content = rail_content_rect(rail_area);
                    if content.width > 0 {
                        f.render_widget(Paragraph::new(rail_lines), content);
                    }
                }
                if let Some(action_line) = action_line {
                    f.render_widget(Paragraph::new(action_line), action_area);
                }
                if let Some(layout) = card.layout.as_ref() {
                    if card.is_permission {
                        render_permission_card(
                            theme,
                            f,
                            layout,
                            &card.header_lines,
                            &card.body_lines,
                            &card.permission_footer_rows,
                            &approval_title,
                        );
                        if let Some(col) = guidance_cursor_col {
                            if layout.footer.height > 0 && layout.footer.width > 0 {
                                let x = layout
                                    .footer
                                    .x
                                    .saturating_add(col)
                                    .min(layout.footer.right().saturating_sub(1));
                                let y = layout.footer.bottom().saturating_sub(1);
                                f.set_cursor_position(Position::new(x, y));
                            }
                        }
                        if permission_hint.is_some() {
                            let area = if layout.header.height > 0 {
                                layout.header
                            } else {
                                layout.outer
                            };
                            let pad = " ".repeat(
                                (area.width as usize).saturating_sub(approval_title.width()),
                            );
                            f.render_widget(
                                Paragraph::new(format!("{approval_title}{pad}")).style(
                                    Style::default()
                                        .fg(rgb(paint.palette.fg))
                                        .bg(rgb(paint.palette.permission_bg)),
                                ),
                                Rect::new(area.x, area.y, area.width, 1),
                            );
                        }
                    } else {
                        render_card(theme, f, layout, &card);
                        if let Some(query) = card.search_query.as_deref() {
                            if layout.header.height > 0 && layout.header.width > 0 {
                                let search_rect = Rect::new(
                                    layout.header.x,
                                    layout.header.y,
                                    layout.header.width,
                                    1,
                                );
                                crate::tui::modal_window::paint_search_bar(
                                    theme,
                                    f,
                                    search_rect,
                                    query,
                                    true,
                                );
                                if layout.header.height >= 2 {
                                    let divider_rect = Rect::new(
                                        layout.header.x,
                                        layout.header.y + 1,
                                        layout.header.width,
                                        1,
                                    );
                                    crate::tui::modal_window::paint_search_divider(
                                        theme,
                                        f.buffer_mut(),
                                        divider_rect,
                                    );
                                }
                            }
                        }
                        if let Some(thumb) = card.scrollbar {
                            paint_overlay_scrollbar(theme, f, layout.body, thumb);
                        }
                        if let Some(col) = card.rename_cursor_col {
                            if layout.body.height > 0 && layout.body.width > 0 {
                                let x = layout
                                    .body
                                    .x
                                    .saturating_add(col)
                                    .min(layout.body.right().saturating_sub(1));
                                f.set_cursor_position(Position::new(x, layout.body.y));
                            }
                        }
                        if let Some((row, col)) = card.body_cursor_pos {
                            if layout.body.height > 0 && layout.body.width > 0 {
                                let x = layout
                                    .body
                                    .x
                                    .saturating_add(col)
                                    .min(layout.body.right().saturating_sub(1));
                                let y = layout
                                    .body
                                    .y
                                    .saturating_add(row)
                                    .min(layout.body.bottom().saturating_sub(1));
                                f.set_cursor_position(Position::new(x, y));
                            }
                        }
                    }
                }
                if let Some((area, highlights)) = permission_selection_highlights.as_ref() {
                    render_text_selection(f, *area, highlights);
                }
                if let Some(state) = detail_list_state {
                    detail_list_overlay::draw(theme, f, chrome, modal_row_hits, state);
                }
                if let Some(state) = model_state {
                    model_overlay::draw(theme, f, chrome, modal_list, modal_row_hits, state);
                }
                if let Some(agents) = agents_state {
                    agents.draw(theme, f, chrome);
                }
                if draw_help {
                    if let Some(session_id) = help_session.as_deref() {
                        help_overlay::render(
                            theme,
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            session_id,
                        );
                    }
                }
                if draw_settings {
                    if let Some(snapshot) = settings_snapshot.as_ref() {
                        settings_overlay::render(
                            theme,
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            snapshot,
                        );
                    }
                }
                if draw_skills {
                    if let Some(overlay) = skills_state.as_ref() {
                        skills_overlay::render(
                            theme,
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            overlay,
                            &skills_overlay::SkillPaths {
                                cwd: &skills_cwd,
                                home: skills_home.as_deref(),
                                user_dir: skill_user_dir,
                            },
                        );
                    }
                }
                if draw_mcps {
                    if let Some(overlay) = mcps_state.as_ref() {
                        mcps_overlay::render(
                            theme,
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            overlay,
                            config_path,
                        );
                    }
                }
                if draw_resume {
                    if let Some(state) = resume_state.as_ref() {
                        resume_overlay::render(
                            theme,
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            state,
                            resume_overlay::ResumeRenderContext {
                                cwd: &resume_cwd,
                                home: resume_home.as_deref(),
                                now: resume_now,
                            },
                        );
                    }
                }
                if draw_tasks {
                    if let Some(state) = tasks_state.as_ref() {
                        tasks_overlay::render(theme, f, chrome, modal_row_hits, state);
                        if let Some(slot) = tasks_sync_in.as_ref() {
                            if let Ok(mut guard) = slot.lock() {
                                *guard = Some(state.render_scroll_state());
                            }
                        }
                    }
                }
                if let Some(state) = changes_state {
                    changes_overlay::render(
                        theme,
                        f,
                        chrome,
                        state,
                        changes_overlay::ChangesRenderContext {
                            snapshot: changes_snapshot,
                            loading_new_turn: changes_loading_new_turn,
                            turn_scope: changes_turn_scope,
                            parent_session_id: changes_parent_id,
                            parent_session_name: changes_parent_name,
                            in_subagent: changes_in_subagent,
                        },
                    );
                }
                if !hide_modals {
                    if let Some(point) = chrome.pointer_position {
                        let hovered = if show_list_modal {
                            modal_row_hits
                                .iter()
                                .find(|(_, rect, _)| rect.contains(point))
                                .map(|(_, rect, _)| *rect)
                        } else {
                            card.layout.as_ref().and_then(|layout| {
                                layout
                                    .row_hits
                                    .iter()
                                    .find(|(_, rect)| rect.contains(point))
                                    .map(|(_, rect)| *rect)
                            })
                        };
                        if let Some(rect) = hovered {
                            crate::tui::modal_window::highlight_hover(theme, f.buffer_mut(), rect);
                        }
                    }
                }
                if let Some(mut toast_lines) = draw_toast {
                    let mut area = toast_a;
                    if let Some((toast, popup)) = modal_notice
                        .zip(chrome.popup_area)
                        .filter(|(_, popup)| popup.width >= 6 && popup.height >= 2)
                    {
                        // Keep notices in the modal chrome, outside its list
                        // and shortcut hit areas. Refit the detail hint to the
                        // actual popup width, including compact empty states.
                        area = Rect::new(popup.x + 1, popup.bottom() - 1, popup.width - 2, 1);
                        let mut toast_line =
                            toast.line(theme, area.width.saturating_sub(2) as usize);
                        toast_line.spans.insert(0, Span::raw(" "));
                        toast_line.spans.push(Span::raw(" "));
                        toast_lines = vec![toast_line];
                    }
                    f.render_widget(Paragraph::new(toast_lines), area);
                }
                if let Some(card) = startup {
                    card.render(theme, f);
                }
                Ok(())
            }
        });
        if let Err(error) = draw_result {
            self.overlays.modal_chrome = chrome;
            self.overlays.modal_list = modal_list;
            self.geometry.queue_list_area = previous_queue_area;
            self.frame_stack_cols = previous_stack;
            // A speculative reflow changes how offsets map to text. Restore the
            // cache first so the next attempt reads the original anchor.
            if width_changed && old_column_width > 0 && !self.follow {
                self.sync_scrollback_at_width(old_column_width);
            }
            (self.scroll, self.anchor) = previous_scroll;
            self.invalidate_unpainted_frame();
            return match resized {
                Some(actual) => Ok(FrameOutcome::Resized(actual)),
                None => Err(error),
            };
        }
        self.note_confirmation_frame(confirming && card_layout.is_some(), confirmation_visible);
        if let Some(picker) = self.overlays.permissions.as_mut() {
            picker.note_frame(card_layout.as_ref().filter(|_| picker_visible));
        }
        if let Some(question) = self.question.as_mut() {
            question.note_frame(question_visible);
        }
        if self.permission.is_some() && self.geometry.card_layout != card_layout {
            self.invalidate_permission_input();
        }
        if let Some(state) = self.permission.as_mut() {
            if permission_hint.is_none() && permission_choices_visible {
                state.actions_presented_at.get_or_insert_with(Instant::now);
            } else {
                state.actions_presented_at = None;
            }
        }
        self.geometry.input_area = screen.input;
        self.commit_queue_selection(&queue_row_hits);
        if self.queue_interrupt_valid()
            && actions_visible
            && screen.footer.width >= 18
            && self.geometry.queue_selection.is_some()
        {
            if let Some(pending) = self.queue_interrupt.as_mut() {
                pending.presented_at.get_or_insert_with(Instant::now);
            }
        } else {
            self.queue_interrupt = None;
        }
        self.geometry.row_hits = queue_row_hits;
        let tasks_sync = tasks_sync_out.and_then(|slot| slot.lock().ok().and_then(|guard| *guard));
        let toast_visible = toast_area.height > 0;
        self.painted_slash = slash.map(|layout| {
            let query = self.input.buffer();
            self.slash_viewport
                .update(query, subagent_active, &slash_entries, layout.viewport);
            // A queued click survives a selection-only repaint, but not a change
            // to which command the painted rectangles identify.
            let terminal_size = (self.width, self.height);
            let presented_at = self
                .painted_slash
                .as_ref()
                .filter(|old| {
                    old.terminal_size == terminal_size
                        && old.query == query
                        && old.subagent == subagent_active
                        && old.entries == slash_entries
                        && self
                            .geometry
                            .card_layout
                            .as_ref()
                            .zip(card_layout.as_ref())
                            .is_some_and(|(old, new)| old.row_hits == new.row_hits)
                })
                .map_or_else(Instant::now, |old| old.presented_at);
            SlashSnapshot {
                presented_at,
                terminal_size,
                query: query.to_owned(),
                subagent: subagent_active,
                entries: slash_entries,
                layout,
            }
        });
        if !slash_open {
            self.reset_slash_viewport();
        }
        self.commit_frame(FrameCommit {
            chrome,
            modal_list,
            modal_row_hits,
            screen,
            cue_visible,
            cue_button,
            card_layout,
            approval_layout: approval.filter(|plan| !plan.layout.outer.is_empty()),
            approval_entry,
            offset,
            page,
            total,
            remaining_replies,
            follow_off,
            tasks_sync,
            rail_paint,
            rail_task_demand,
            rail_scrolls: rail_frame
                .as_ref()
                .map(|frame| {
                    frame
                        .activity_groups()
                        .map(|plan| (plan.kind, plan.visible.start))
                        .collect()
                })
                .unwrap_or_default(),
            todo_hit,
        });
        self.geometry.input_stops = input_layout.stops;
        self.update_toast_visibility(toast_visible, now);
        Ok(FrameOutcome::Painted)
    }

    fn candidate_stack_width(&self) -> Option<usize> {
        if self.plan_rail_at(u16::MAX).closed {
            return None;
        }
        let pad = outer_hpad(self.width);
        let inner = self.width.saturating_sub(pad.saturating_mul(2));
        let stack = inner.saturating_sub(30);
        if stack < 44 {
            None
        } else {
            Some(usize::from(stack))
        }
    }

    pub(super) fn plan_rail_at(&self, height: u16) -> RailFrame {
        self.plan_rail_with(height, &self.running)
    }

    fn plan_rail_with(&self, height: u16, running: &[tools::RunningTaskSnapshot]) -> RailFrame {
        plan_rail(&RailInput {
            height,
            todo_hidden: self.todo_hidden,
            subagents: &self.subagents,
            todos: &self.todos,
            changes: &self.changes,
            running,
            subagent_group: &self.rail_subagent_group,
            task_group: &self.rail_task_group,
            task_snapshot: self.rail_task_snapshot.as_ref(),
        })
    }

    pub(super) fn replace_running_tasks(&mut self, tasks: &[tools::RunningTaskSnapshot]) {
        if self.running == tasks {
            return;
        }
        // The status row shows the live count even when the rail is hidden or cached.
        let changed = self.running.len() != tasks.len()
            || self.running_paint_key(&self.running) != self.running_paint_key(tasks);
        self.running = tasks.to_vec();
        self.dirty |= changed;
    }

    fn activity_counts(&self) -> ActivityCounts {
        // Snapshots are sorted by path. Use the last row per path, as the rail does.
        let subagents = self
            .subagents
            .chunk_by(|a, b| a.canonical_path == b.canonical_path)
            .filter_map(|group| group.last())
            .filter(|row| {
                row.canonical_path != "/root"
                    && matches!(
                        row.status,
                        tools::AgentStatus::PendingInit | tools::AgentStatus::Running
                    )
            })
            .count();
        ActivityCounts {
            subagents,
            tasks: self.running.len() + self.child_tasks.len(),
        }
    }

    fn width_allows_rail(&self) -> bool {
        let pad = outer_hpad(self.width);
        let inner = self.width.saturating_sub(pad.saturating_mul(2));
        inner.saturating_sub(30) >= 44
    }

    fn running_paint_key(&self, running: &[tools::RunningTaskSnapshot]) -> RunningPaintKey {
        if !self.width_allows_rail() || self.rail_layout_suppressed {
            return RunningPaintKey::Hidden;
        }
        let height = if self.rail_budget_height > 0 {
            self.rail_budget_height
        } else {
            self.height.max(1)
        };
        RunningPaintKey::Planned(self.plan_rail_with(height, running))
    }

    fn allocate_follow_cue(&self, pass: &mut FramePass) -> bool {
        let cue_active = self.subagent_view_stack.is_empty()
            && !self.follow
            && (self.new_output
                || self.scrollback.last_content_end()
                    > self
                        .scroll
                        .saturating_add(pass.screen.transcript.height as usize));
        pass.request.cue = cue_active && self.permission.is_none();
        if pass.request.cue {
            pass.screen = self.allocate_status_and_queue(&pass.request);
        }
        cue_active
    }

    fn composer_ghost(&self, slash_open: bool) -> String {
        let subagent_active = self.active_subagent_view().is_some();
        let buffer = self.input.buffer();
        let cursor = self.input.cursor().min(buffer.len());
        if self.input.has_pending_continuation() {
            String::new()
        } else if slash_open {
            self.input
                .selected_slash()
                .map(|entry| slash_ghost(buffer, entry.command(), entry.ghost()))
                .unwrap_or_default()
        } else {
            slash_argument_ghost_for_scope(buffer, cursor, subagent_active)
        }
    }

    fn position_card(&self, screen: &mut ScreenLayout) {
        // Measure the backdrop with its cue and queue intact so opening a
        // picker never scrolls history. Only the visible rows below the
        // picker should separate it from the composer.
        if self.permission.is_none() && screen.card.height > 0 && screen.transcript.height > 0 {
            if self.overlays.queue_yielded {
                for band in [&mut screen.toast, &mut screen.status, &mut screen.todo_list] {
                    band.y += screen.queue_list.height;
                }
                screen.queue_list = Rect::default();
            }
            // The toast band starts just after the hidden follow cue, even
            // when no toast is present.
            screen.card.y = screen.toast.y.saturating_sub(screen.card.height);
        }
    }

    fn layout_slash(
        &self,
        screen: &ScreenLayout,
        entries: &[SlashEntryView],
    ) -> Option<SlashLayout> {
        if entries.is_empty() || self.question.is_some() {
            return None;
        }
        slash_menu::layout(
            entries,
            screen.card,
            screen.mode == LayoutMode::SlashTiny,
            self.input.slash_index(),
            self.slash_offsets(entries),
        )
    }

    /// Measure live input without consuming hints or publishing speculative geometry.
    pub(super) fn current_slash_layout(&self, entries: &[SlashEntryView]) -> Option<SlashLayout> {
        if entries.is_empty() || self.width == 0 || self.height == 0 {
            return None;
        }
        let ghost = self.composer_ghost(true);
        let mut pass = self.open_rail_or_full(FrameMeasure {
            fixed_slash_rows: MAX_BODY_ROWS,
            ..self.input_measure(&ghost)
        });
        self.allocate_follow_cue(&mut pass);
        self.position_card(&mut pass.screen);
        self.layout_slash(&pass.screen, entries)
    }

    fn input_measure<'a>(&self, ghost: &'a str) -> FrameMeasure<'a> {
        FrameMeasure {
            expand_toast: false,
            now: Instant::now(),
            footer_width: self.content_cols(),
            fixed_slash_rows: 0,
            card_header_rows: 0,
            card_footer_rows: 0,
            ghost,
        }
    }

    /// Bypass only the completed-reply preference. The composer, queue and
    /// jump cue can still force a one-row list even after Ctrl+T.
    pub(super) fn stacked_todos_can_expand(&self) -> bool {
        let measure = self.input_measure("");
        let mut trial = self.allocate_frame(
            &measure,
            measure.footer_width,
            0,
            todo_list_rows(&self.todos),
        );
        self.allocate_follow_cue(&mut trial);
        trial.screen.todo_list.height >= 3
    }

    /// Use the same final frame allocation for permission input and painting,
    /// including a resize received before the next frame is drawn.
    pub(crate) fn permission_layout(&self) -> Option<(CardLayout, std::ops::Range<usize>)> {
        let state = self.permission.as_ref()?;
        let buffer = self.input.buffer();
        let cursor = self.input.cursor().min(buffer.len());
        let ghost =
            slash_argument_ghost_for_scope(buffer, cursor, self.active_subagent_view().is_some());
        let pass = self.open_rail_or_full(self.input_measure(&ghost));
        // The path can fit even when the card covers every row of the diff.
        // A child transcript also needs its header before any content fits.
        if state.edit_preview && !self.has_diff_viewport(pass.screen.transcript.height) {
            return None;
        }
        let plan = pass.approval?;
        Some((plan.layout, plan.body.action))
    }

    fn transcript_offsets(&self, page: usize) -> (usize, usize) {
        let follow = self.transcript_follow_offset(page);
        let offset = if self.follow {
            follow
        } else {
            self.scroll
                .min(self.scrollback.total_lines().saturating_sub(page))
        };
        (offset, follow)
    }

    fn sync_frame_transcript(
        &mut self,
        pass: &FramePass,
        old_column_width: usize,
        visible_anchor: Option<ScrollAnchor>,
    ) -> bool {
        self.frame_stack_cols = Some(pass.column_width);
        self.sync_scrollback();
        let width_changed = old_column_width != self.transcript_column_width();
        if let Some(anchor) =
            visible_anchor.filter(|_| width_changed || self.page != pass.screen.transcript.height)
        {
            self.restore_visible_anchor(anchor, pass.screen.transcript.height as usize);
        }
        width_changed
    }

    fn open_rail_or_full(&self, measure: FrameMeasure<'_>) -> FramePass {
        let mut pass = self.measure_panels(&measure);
        // A pinned prompt and gap, two reply lines, then Worked and its
        // surrounding gaps. Focus and completion overlays must not change
        // the list height underneath the reader.
        const REPLY_ROWS: u16 = 2 + 2 + 3;
        if pass.screen.todo_list.height > 1
            && pass.screen.transcript.height < REPLY_ROWS
            && self.permission.is_none()
            && self
                .completed_reply_id()
                .is_some_and(|id| self.todo_expanded_for_reply != Some(id))
        {
            pass.request.todo_list_rows = 1;
            pass.screen = self.allocate_status_and_queue(&pass.request);
        }
        let Some(edit) = self.permission.as_ref().filter(|state| state.edit_preview) else {
            return pass;
        };
        // Measure the uncovered viewport before restoring scroll anchors. The
        // same pass is used for painting, hit testing and approval validation.
        let preview_rows =
            |screen: &ScreenLayout| screen.card.y.saturating_sub(screen.transcript.y);
        // Keep the rows recovered by the combined heading, inline status
        // and shorter choices available to the diff at the existing split.
        let recovered = pass.approval.as_ref().map_or(0, |plan| {
            // Count the legacy guide's marker and number at the old split boundary.
            const LEGACY_GUIDE_ROW_WIDTH: u16 = 46;
            let compact_guide = pass.screen.rail.width > 0
                && edit.can_guide
                && !edit.guidance_active
                && plan.layout.footer.width < LEGACY_GUIDE_ROW_WIDTH;
            u16::from(compact_guide)
                + u16::from(plan.tool_line.is_none())
                + u16::from(plan.body.rows.first().is_some_and(|row| {
                    row.part == permission_overlay::ApprovalPart::Path && !row.omit.is_empty()
                }))
        });
        let preview_budget = EDIT_PREVIEW_ROWS + recovered;
        if preview_rows(&pass.screen) < preview_budget
            && (pass.screen.rail.width > 0 || pass.screen.todo_list.height > 0)
        {
            pass = self.allocate_frame(&measure, measure.footer_width, 0, 0);
            pass.rail_layout_suppressed = true;
        }
        pass.screen.transcript.height = preview_rows(&pass.screen);
        if pass.screen.transcript.height < EDIT_PREVIEW_ROWS
            && edit.focus == PermissionFocus::Review
            && !edit.guidance_active
            && self.input.is_empty()
            && self.input.image_spans().is_empty()
            && pass.request.queue_list_rows == 0
            && pass.request.toast_rows == 0
        {
            if let Some(compact) = compact_edit_review(&pass.request) {
                pass.screen = compact;
                pass.approval = self.plan_approval(pass.screen.card);
            }
        } else if !self.has_diff_viewport(pass.screen.transcript.height)
            && edit.root_edit_visible != Some(true)
            && !edit.inline_edit.is_empty()
        {
            // Keep the composer and panels intact. Page the inline diff in
            // the remaining card space under the same minimum as compact review.
            let screen = &mut pass.screen;
            let available = screen.card.bottom().saturating_sub(screen.transcript.y);
            if let Some(rows) = edit_preview_rows(&pass.request, available) {
                let shift = rows - screen.transcript.height;
                screen.transcript.height = rows;
                screen.card.y += shift;
                screen.card.height -= shift;
                pass.approval = self.plan_approval(screen.card);
            }
        }
        pass
    }

    fn measure_panels(&self, measure: &FrameMeasure<'_>) -> FramePass {
        let todo_rows = self.todo_list_row_budget();
        let Some(stack) = self.candidate_stack_width() else {
            return self.allocate_frame(measure, measure.footer_width, 0, todo_rows);
        };
        let mut trial = self.allocate_frame(measure, stack, 30, 0);
        let planned = self.plan_rail_at(trial.screen.rail.height);
        trial.rail_budget_height = trial.screen.rail.height;
        if trial.screen.mode == LayoutMode::Normal && !planned.closed && trial.screen.rail.width > 0
        {
            return FramePass {
                rail_frame: Some(planned),
                ..trial
            };
        }
        FramePass {
            rail_budget_height: trial.rail_budget_height,
            rail_layout_suppressed: trial.screen.mode != LayoutMode::Normal,
            ..self.allocate_frame(measure, measure.footer_width, 0, todo_rows)
        }
    }

    fn allocate_status_and_queue(&self, request: &LayoutRequest) -> ScreenLayout {
        let screen = allocate_screen(request.clone());
        // An idle activity summary may yield its row to a focused queue. Keep it
        // when even the extra row would not make a message visible.
        if request.queue_focused
            && request.queue_list_rows > 0
            && screen.status.height > 0
            && !self.turn_status.animation_active()
            && queue_overlay::visible_item_count(self.queued.len(), true, screen.queue_list.height)
                == 0
        {
            let without_summary = allocate_screen(LayoutRequest {
                status: false,
                ..request.clone()
            });
            if queue_overlay::visible_item_count(
                self.queued.len(),
                true,
                without_summary.queue_list.height,
            ) > 0
            {
                return without_summary;
            }
        }
        screen
    }

    fn allocate_frame(
        &self,
        measure: &FrameMeasure<'_>,
        column_width: usize,
        rail_cols: u16,
        todo_rows: u16,
    ) -> FramePass {
        let agents_rows = if self.overlays.subagents.is_some() {
            subagents_overlay::render_lines(
                self.theme,
                &self.subagents,
                column_width.saturating_sub(2).max(1),
            )
            .len()
        } else {
            0
        };
        let permission_footer_lines = if let Some(state) = &self.permission {
            state
                .footer_row_owners(self.theme, permission_content_width(column_width))
                .len() as u16
        } else {
            1
        };
        let permission_metrics = self.measure_approval(permission_content_width(column_width));
        let estimated = self.layout_composer(column_width.saturating_sub(2), 6, measure.ghost);
        // Preserve the transcript height across agents. Only the child's header
        // may pair an activity and elapsed time with the child's stop shortcut.
        // Keep the idle activity counts in both views so switching to a child
        // cannot move the parent's scroll position by one row.
        let status_line =
            if !self.subagent_view_stack.is_empty() && self.turn_status.animation_active() {
                let label = if self.subagent_view_stack.len() == 1 {
                    "Parent session active"
                } else {
                    "Root session active"
                };
                Some(Line::styled(
                    truncate_ellipsis(label, column_width),
                    Style::default().fg(rgb(self.theme.colors().dim)),
                ))
            } else {
                self.turn_status.line_for_theme(
                    measure.now,
                    column_width,
                    self.used_tokens,
                    self.theme,
                    self.activity_counts(),
                )
            };
        let (q_header_rows, q_body_rows, q_footer_rows) = if self.permission.is_none() {
            if let Some(q) = &self.question {
                let content_w = column_width.saturating_sub(2).max(1);
                let header_rows = q.header_lines(content_w).len() as u16;
                let (body_lines, _, _) = q.render_body(self.theme, content_w);
                (header_rows, body_lines.len().max(1), 1u16)
            } else {
                (0, 0, 0)
            }
        } else {
            (0, 0, 0)
        };
        // Use the candidate stack width, which excludes the rail. The
        // accepted pass owns the same wrapped rows for layout and paint.
        let toast_wrap = self
            .toast
            .as_ref()
            .filter(|_| measure.expand_toast && self.height >= 10)
            .map(|toast| toast.wrap_error(column_width))
            .unwrap_or_default();
        let mut request = LayoutRequest {
            width: self.width.max(1),
            height: self.height,
            permission: self.permission.is_some(),
            permission_metrics,
            permission_footer_lines,
            reserve_permission_body: self
                .permission
                .as_ref()
                .is_some_and(|state| state.mcp_display.is_some()),
            question: self.permission.is_none() && self.question.is_some(),
            slash_rows: measure.fixed_slash_rows.max(agents_rows).max(q_body_rows),
            completion: self.slash_card_open() || self.mention_card_open(),
            card_header_rows: measure.card_header_rows.max(q_header_rows),
            card_footer_rows: measure.card_footer_rows.max(q_footer_rows),
            confirmation: false,
            cue: false,
            toast_rows: if self.toast.is_some() {
                toast_wrap.len().clamp(1, notifications::MAX_ERROR_ROWS) as u16
            } else {
                0
            },
            toast_urgent: self.toast.as_ref().is_some_and(Toast::urgent),
            status: status_line.is_some(),
            todo_list_rows: todo_rows,
            queue_list_rows: if !self.subagent_view_stack.is_empty() {
                0
            } else if self.permission.is_some() {
                self.overlays.queue_list_rows(self.queued.len())
            } else {
                self.overlays
                    .queue
                    .as_ref()
                    .map(|pane| queue_overlay::list_height(self.queued.len(), pane.focused))
                    .unwrap_or(0)
            },
            queue_focused: if !self.subagent_view_stack.is_empty() {
                false
            } else if self.permission.is_some() {
                self.overlays.queue_focused()
            } else {
                self.overlays
                    .queue
                    .as_ref()
                    .is_some_and(|pane| pane.focused)
            },
            input_content_rows: estimated.lines.len() as u16,
            rail_cols,
        };
        let mut screen = self.allocate_status_and_queue(&request);
        let mut approval = self.plan_approval(screen.card);
        if let Some(plan) = &mut approval {
            let final_metrics = plan.metrics();
            if final_metrics.body_lines < permission_metrics.body_lines {
                // A smaller minimum can restore the rail. Only reuse the trial
                // rows when their column width still matches the final card.
                request.permission_metrics = final_metrics;
                screen = self.allocate_status_and_queue(&request);
                if screen.card != plan.layout.outer {
                    approval = self.plan_approval(screen.card);
                }
            }
        }
        FramePass {
            screen,
            toast_wrap,
            request,
            status_line,
            rail_frame: None,
            approval,
            column_width,
            rail_budget_height: 0,
            rail_layout_suppressed: false,
        }
    }
}

#[derive(Clone, Copy)]
struct FrameMeasure<'a> {
    expand_toast: bool,
    now: Instant,
    footer_width: usize,
    fixed_slash_rows: usize,
    card_header_rows: u16,
    card_footer_rows: u16,
    ghost: &'a str,
}

struct FramePass {
    toast_wrap: Vec<String>,
    approval: Option<super::approval_layout::ApprovalLayout>,
    screen: ScreenLayout,
    request: LayoutRequest,
    status_line: Option<Line<'static>>,
    rail_frame: Option<RailFrame>,
    column_width: usize,
    rail_budget_height: u16,
    rail_layout_suppressed: bool,
}

#[derive(PartialEq, Eq)]
enum RunningPaintKey {
    Hidden,
    Planned(RailFrame),
}

enum RailPiece<'a> {
    Activity(&'a super::super::rail::RailActivityGroupPlan),
    Changes(RailChanges),
    Todo,
}

fn rail_pieces(frame: &RailFrame) -> Vec<RailPiece<'_>> {
    let mut pieces = Vec::new();
    let mut changes = None;
    let mut running = None;
    for block in &frame.blocks {
        match block {
            RailBlock::Subagents(plan) => pieces.push(RailPiece::Activity(plan)),
            RailBlock::Changes(badge) => changes = Some(*badge),
            RailBlock::Running(plan) => running = Some(plan),
        }
    }
    if frame.todo_rows > 0 {
        pieces.push(RailPiece::Todo);
    }
    if let Some(lines) = changes {
        pieces.push(RailPiece::Changes(lines));
    }
    if let Some(lines) = running {
        pieces.push(RailPiece::Activity(lines));
    }
    pieces
}

fn rail_content_rect(rail: Rect) -> Rect {
    // One separator cell, then one gutter on each side of the content.
    if rail.width <= 3 || rail.height == 0 {
        return Rect::default();
    }
    Rect::new(
        rail.x.saturating_add(2),
        rail.y,
        rail.width - 3,
        rail.height,
    )
}

struct RailPaintCtx<'a> {
    todos: &'a [tools::TodoItem],
    palette: TodoPalette,
    scroll: usize,
    tick: u64,
    now_ms: i64,
    theme: ThemePreference,
}

fn rail_content_lines(frame: &RailFrame, rail: Rect, ctx: &RailPaintCtx<'_>) -> RailActivityPaint {
    let width = usize::from(rail_content_rect(rail).width);
    if width == 0 || rail.height == 0 || frame.closed {
        return RailActivityPaint::default();
    }
    let mut paint = RailActivityPaint::default();
    let mut rows = Vec::with_capacity(frame.occupied_rows());
    for (index, piece) in rail_pieces(frame).iter().enumerate() {
        if index > 0 && frame.separate_blocks {
            rows.push(Line::default());
        }
        match piece {
            RailPiece::Activity(plan) => {
                let group = paint_activity_group(
                    plan,
                    rail_content_rect(rail),
                    ctx.tick,
                    ctx.now_ms,
                    ctx.theme,
                );
                rows.extend(group.lines);
                paint.controls.extend(group.controls);
                paint.lists.extend(group.lists);
                paint.running_cells.extend(group.running_cells);
                paint.has_elapsed_rows |= group.has_elapsed_rows;
            }
            RailPiece::Changes(changes) => {
                paint_changes(ctx.theme, &mut rows, *changes, width);
                let rect = placed(frame.changes_area, rail_content_rect(rail));
                if rect.width > 0 && rect.height > 0 {
                    paint.controls.push((RailControl::OpenChanges, rect));
                }
            }
            RailPiece::Todo => {
                let lines = match frame.todo {
                    RailTodoMode::Summary => render_todo_summary(ctx.todos, width, ctx.palette),
                    RailTodoMode::Card => render_todo_list_in(
                        ctx.todos,
                        Rect::new(0, 0, width as u16, frame.todo_rows),
                        ctx.palette,
                        ctx.scroll,
                    ),
                    RailTodoMode::Absent | RailTodoMode::LeftStack => Vec::new(),
                };
                rows.extend(lines);
            }
        }
    }
    let height = usize::from(rail.height);
    if rows.len() > height {
        rows.truncate(height);
    }
    while rows.len() < height {
        rows.push(Line::default());
    }
    paint.lines = rows;
    paint
}

fn paint_changes(
    theme: ThemePreference,
    rows: &mut Vec<Line<'static>>,
    changes: RailChanges,
    width: usize,
) {
    let colors = theme.colors();
    let (files, totals, bordered) = match changes {
        RailChanges::Badge {
            files,
            totals,
            bordered,
        } => (files, totals, bordered),
        RailChanges::Status(text) => {
            rows.push(Line::from(Span::styled(
                text,
                Style::default().fg(rgb(colors.fg)),
            )));
            return;
        }
    };

    let label = format!("🗋 {files} • ");
    let (added, removed, insert_color, delete_color) = match totals {
        Some((added, removed)) => (
            format!("+{added}"),
            format!("-{removed}"),
            colors.diff_insert,
            colors.diff_delete,
        ),
        None => ("+?".into(), "-?".into(), colors.muted, colors.muted),
    };
    let border_width = if bordered { 4 } else { 0 };
    let count_width = width.saturating_sub(border_width + label.width() + 1);
    let added_width = added
        .len()
        .min(count_width - removed.len().min(count_width / 2));
    let removed_width = count_width - added_width;
    let mut line = Line::from(vec![
        Span::styled(label, Style::default().fg(rgb(colors.fg))),
        Span::styled(
            truncate_ellipsis(&added, added_width),
            Style::default().fg(rgb(insert_color)),
        ),
        Span::raw(" "),
        Span::styled(
            truncate_ellipsis(&removed, removed_width),
            Style::default().fg(rgb(delete_color)),
        ),
    ]);
    if bordered {
        let border_style = Style::default().fg(rgb(colors.border_muted));
        let edge = "─".repeat(line.width() + 2);
        rows.push(Line::from(Span::styled(format!("╭{edge}╮"), border_style)));
        line.spans.insert(0, Span::styled("│ ", border_style));
        line.spans.push(Span::styled(" │", border_style));
        rows.push(line);
        rows.push(Line::from(Span::styled(format!("╰{edge}╯"), border_style)));
    } else {
        rows.push(line);
    }
}
