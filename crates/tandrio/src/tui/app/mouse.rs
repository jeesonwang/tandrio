use super::*;

impl TuiView {
    /// End a stale gesture without hitting the current frame or completing a selection.
    pub(crate) fn cancel_pointer_capture(&mut self) {
        self.rail_press = false;
        self.cancel_rail_control_arm();
        self.modal_pointer_capture = false;
        self.header_toggle_arm = None;
        self.pointer_dragged = false;
        self.input_drag = None;
        self.input_click_range = None;
        self.last_text_click = None;
        self.text_selection = None;
        self.permission_press = None;
        self.last_permission_click = None;
    }

    fn hover_rect(&self, point: Position) -> Option<Rect> {
        if let Some(agents) = self.overlays.agents.as_ref() {
            return agents.hover_rect(point);
        }
        if self.modal_is_open() {
            return self
                .geometry
                .modal_row_hits
                .iter()
                .find(|(_, r, _)| r.contains(point))
                .map(|(_, r, _)| *r);
        }
        self.geometry
            .card_layout
            .as_ref()?
            .row_hits
            .iter()
            .find(|(_, r)| r.contains(point))
            .map(|(_, r)| *r)
    }

    pub(super) fn note_pointer(&mut self, column: u16, row: u16) {
        let point = Position::new(column, row);
        if self
            .rail_control_arm
            .as_ref()
            .is_some_and(|arm| !arm.rect.contains(point))
        {
            self.cancel_rail_control_arm();
        }
        for button in [
            Some(self.geometry.cue_button),
            self.overlays.modal_chrome.close_button_rect,
        ]
        .into_iter()
        .flatten()
        {
            let was = self
                .pointer_position
                .is_some_and(|old| button.contains(old));
            if was != button.contains(point) {
                self.dirty = true;
            }
        }
        if self.pointer_position.and_then(|old| self.hover_rect(old)) != self.hover_rect(point) {
            self.dirty = true;
        }
        self.pointer_position = Some(point);
    }

    pub(super) fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        captured_at: Instant,
    ) -> Option<InputEvent> {
        if !matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::Up(MouseButton::Left)
                | MouseEventKind::Moved
        ) {
            self.last_text_click = None;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let dir = if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                let position = Position::new(mouse.column, mouse.row);
                // Wheel events belong to the surface under the pointer. A
                // centered dialog blocks the backdrop; a bottom card does not.
                if self.permission.is_none() && self.modal_is_open() {
                    if self.stale_settings_pointer(captured_at) {
                        return None;
                    }
                    if self
                        .overlays
                        .modal_chrome
                        .popup_area
                        .is_some_and(|area| area.contains(position))
                    {
                        self.handle_overlay_wheel_at(dir, Some(position));
                    }
                    return None;
                }
                if let Some(card) = self.geometry.card_layout.as_ref() {
                    if card.body.contains(position)
                        && self.permission.as_ref().is_some_and(|s| s.edit_preview)
                    {
                        // A one-row path viewport must not skip components.
                        permission_overlay::scroll(self, dir);
                        return None;
                    }
                    if card.outer.contains(position) && self.handle_overlay_wheel(dir) {
                        return None;
                    }
                }
                if !self.scroll_queue_at(mouse.column, mouse.row, dir)
                    && !self.scroll_todos_at(mouse.column, mouse.row, dir)
                    && !self.scroll_activity_group_at(position, dir.saturating_mul(3))
                    && (self.geometry.transcript_area.contains(position)
                        || self.geometry.rail_area.contains(position)
                        || (self.geometry.rail_area.width > 0
                            && position.x == self.geometry.transcript_area.right()))
                {
                    self.scroll_wheel_body(dir);
                }
                None
            }
            MouseEventKind::Moved => {
                self.note_pointer(mouse.column, mouse.row);
                permission_overlay::handle_hover(self, mouse.column, mouse.row);
                None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.input_click_range = None;
                if self.rail_press {
                    return None;
                }
                let pos = Position::new(mouse.column, mouse.row);
                if self.ignore_rail_press(pos) {
                    self.rail_press = true;
                    self.arm_rail_control(pos);
                    self.pointer_dragged = false;
                    self.header_toggle_arm = None;
                    return None;
                }
                self.rail_press = false;
                self.cancel_rail_control_arm();
                self.pointer_dragged = false;
                self.input_drag = None;
                self.header_toggle_arm = None;
                self.modal_pointer_capture = false;
                self.text_selection = None;
                self.permission_text_selection = None;
                if self.permission.is_some() {
                    self.begin_text_selection(mouse.column, mouse.row);
                    return permission_overlay::handle_click(self, pos, captured_at);
                }
                if self.overlays.session_confirm.is_some() || self.overlays.rewind.is_some() {
                    self.modal_pointer_capture = true;
                    return self.handle_click(pos, captured_at);
                }
                if self.modal_is_open() {
                    return self.handle_modal_click(mouse.column, mouse.row, captured_at);
                }
                if self.modal_card_open() {
                    // Keep ownership until release, even if the click or Esc
                    // closes the popup before the terminal sends mouse-up.
                    self.modal_pointer_capture = true;
                    return self.handle_click(pos, captured_at);
                }
                if (self.slash_card_open() || self.mention_card_open())
                    && self
                        .geometry
                        .card_layout
                        .as_ref()
                        .is_some_and(|layout| layout.outer.contains(pos))
                {
                    // File completion can close on mouse-down. Its release
                    // still belongs to the popup, not the covered tool row.
                    self.modal_pointer_capture = true;
                    return self.handle_click(pos, captured_at);
                }
                if self.geometry.queue_list_area.height < 3
                    && self.geometry.queue_list_area.contains(pos)
                {
                    self.overlay(OverlayCommand::Open(OverlayOpen::Queue));
                    return None;
                }
                if self.geometry.todo_list_area.height > 0
                    && self.geometry.todo_list_area.contains(pos)
                {
                    return None;
                }
                if self.geometry.input_area.contains(pos) {
                    self.overlays.unfocus_queue();
                    self.focus = Focus::Input;
                    self.cancel_esc_arm();
                    self.begin_input_drag(pos);
                    return None;
                }
                if self.overlays.queue_focused()
                    && !self.geometry.queue_list_area.contains(pos)
                    && !self.geometry.input_area.contains(pos)
                {
                    self.overlays.unfocus_queue();
                }
                if self.geometry.queue_list_area.contains(pos)
                    && !self
                        .geometry
                        .row_hits
                        .iter()
                        .any(|(_, rect)| rect.contains(pos))
                {
                    return None;
                }
                self.begin_text_selection(mouse.column, mouse.row);
                self.handle_click(pos, captured_at)
            }
            MouseEventKind::Drag(MouseButton::Left) if self.input_drag.is_some() => {
                self.pointer_dragged = true;
                self.update_input_drag(Position::new(mouse.column, mouse.row));
                None
            }
            MouseEventKind::Up(MouseButton::Left) if self.input_drag.is_some() => {
                self.finish_input_drag(Position::new(mouse.column, mouse.row), captured_at);
                self.pointer_dragged = false;
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.rail_press {
                    self.note_pointer(mouse.column, mouse.row);
                    return None;
                }
                if self.modal_pointer_capture
                    || (self.modal_is_open()
                        && self.permission.is_none()
                        && self.overlays.session_confirm.is_none()
                        && self.overlays.rewind.is_none())
                {
                    return None;
                }
                self.pointer_dragged = true;
                self.header_toggle_arm = None;
                if self.permission.is_some() {
                    self.permission_press = None;
                    self.last_permission_click = None;
                }
                self.update_text_selection(mouse.column, mouse.row);
                self.track_drag_scroll(Position::new(mouse.column, mouse.row), captured_at);
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.rail_press {
                    let event =
                        self.handle_rail_control_release(Position::new(mouse.column, mouse.row));
                    self.rail_press = false;
                    self.pointer_dragged = false;
                    self.header_toggle_arm = None;
                    return event;
                }
                if self.modal_pointer_capture {
                    self.modal_pointer_capture = false;
                    self.header_toggle_arm = None;
                    return None;
                }
                if self.modal_is_open()
                    && self.permission.is_none()
                    && self.overlays.session_confirm.is_none()
                    && self.overlays.rewind.is_none()
                {
                    self.header_toggle_arm = None;
                    return None;
                }
                self.finish_text_selection(mouse.column, mouse.row, captured_at);
                let permission_dragged = self
                    .permission_text_selection
                    .as_ref()
                    .is_some_and(|s| s.selection.is_some());
                let transcript_dragged =
                    self.pointer_dragged || self.transcript_selection().is_some();
                self.pointer_dragged = false;
                if transcript_dragged || permission_dragged {
                    self.header_toggle_arm = None;
                    if permission_dragged {
                        self.permission_press = None;
                        self.last_permission_click = None;
                    }
                    None
                } else {
                    let permission = permission_overlay::handle_release(
                        self,
                        Position::new(mouse.column, mouse.row),
                        captured_at,
                    );
                    if permission.is_some() {
                        self.header_toggle_arm = None;
                        permission
                    } else {
                        self.handle_header_release(mouse.column, mouse.row);
                        None
                    }
                }
            }
            _ => None,
        }
    }

    /// A left press on the rail is not a transcript gesture, unless a modal
    /// or an open card already owns that cell.
    pub(super) fn ignore_rail_press(&self, pos: Position) -> bool {
        let rail = self.geometry.rail_area;
        if rail.width == 0 || rail.height == 0 || !rail.contains(pos) {
            return false;
        }
        if self.modal_is_open()
            && self.permission.is_none()
            && self.overlays.session_confirm.is_none()
            && self.overlays.rewind.is_none()
        {
            return false;
        }
        if self
            .geometry
            .card_layout
            .as_ref()
            .is_some_and(|layout| layout.outer.contains(pos))
        {
            return false;
        }
        true
    }

    fn stale_settings_pointer(&self, captured_at: Instant) -> bool {
        if self.overlays.settings.is_none() {
            return false;
        }
        let list = &self.overlays.modal_list;
        let presented_at = list
            .setting_picker
            .as_ref()
            .map_or(list.settings_parent_presented_at, |picker| {
                picker.rows_presented_at
            });
        presented_at.is_none_or(|at| captured_at < at)
    }

    fn handle_modal_click(
        &mut self,
        col: u16,
        row: u16,
        captured_at: Instant,
    ) -> Option<InputEvent> {
        self.modal_pointer_capture = true;
        if self.stale_settings_pointer(captured_at) {
            return None;
        }
        self.overlays.reset_detail_scroll_on_input();
        let pos = Position::new(col, row);
        if self
            .overlays
            .modal_chrome
            .close_button_rect
            .is_some_and(|rect| rect.contains(pos))
        {
            self.close_modal();
            return None;
        }
        if self.overlays.resume.is_some() {
            if let Some([sessions_rect, headless_rect]) =
                self.overlays.modal_chrome.resume_tab_rects
            {
                if sessions_rect.contains(pos) {
                    self.overlays
                        .switch_resume_page(crate::ui::ResumePage::Sessions);
                    self.dirty = true;
                    return None;
                }
                if headless_rect.contains(pos) {
                    self.overlays
                        .switch_resume_page(crate::ui::ResumePage::Headless);
                    self.dirty = true;
                    return None;
                }
            }
        }
        if let Some(agents) = self.overlays.agents.as_mut() {
            if agents.handle_click(pos) {
                self.dirty = true;
                return None;
            }
        }
        if self
            .overlays
            .modal_chrome
            .search_bar_rect
            .is_some_and(|rect| rect.contains(pos))
        {
            self.overlays.modal_list.search_active = true;
            self.dirty = true;
            return None;
        }
        if self
            .overlays
            .modal_chrome
            .popup_area
            .is_some_and(|rect| rect.contains(pos))
        {
            if let Some(tasks) = self.overlays.tasks.as_mut() {
                if tasks.is_list_view() {
                    if let Some((idx, _, _)) = self
                        .geometry
                        .modal_row_hits
                        .iter()
                        .find(|(_, rect, _)| rect.contains(pos))
                    {
                        if *idx < tasks.tasks.len() {
                            tasks.selected = *idx;
                            self.dirty = true;
                        }
                    }
                }
                return None;
            }
            if let Some((idx, _, group_id)) = self
                .geometry
                .modal_row_hits
                .iter()
                .find(|(_, rect, _)| rect.contains(pos))
                .cloned()
            {
                if let Some(status) = self.overlays.detail_list.as_mut() {
                    status.selected = idx;
                    self.dirty = true;
                    return None;
                }
                if let Some(model) = self.overlays.model.as_mut() {
                    model.selected = idx;
                    self.overlays.modal_list.search_active = false;
                    self.dirty = true;
                    return None;
                }
                self.overlays.disarm_resume_delete();
                if let Some(picker) = self.overlays.modal_list.setting_picker.as_mut() {
                    picker.click_row(idx);
                    self.dirty = true;
                    return None;
                }
                self.overlays.modal_list.search_active = false;
                let already_selected = self.overlays.modal_list.selected == idx;
                self.overlays.modal_list.selected = idx;
                self.overlays.modal_list.fresh = false;
                self.overlays.sync_resume_selected_id();
                if already_selected {
                    if let Some(group_id) = group_id {
                        toggle_fold(&mut self.overlays.modal_list, &group_id);
                        self.overlays.modal_list.settings_parent_presented_at = None;
                    }
                }
                self.dirty = true;
            }
            return None;
        }
        self.close_modal();
        None
    }

    pub(super) fn scroll_modal_details(&mut self, delta: i32) -> bool {
        let page_step = self.overlay_page_step();
        let ctx = OverlayCtx {
            width: self.overlay_view_width(),
            height: self.overlay_view_height(),
            page_step,
            queued: &self.queued,
            cwd: &self.cwd,
            subagents: &self.subagents,
        };
        self.overlays.scroll_details(self.theme, delta, ctx)
    }

    #[cfg(test)]
    pub(super) fn handle_wheel(&mut self, dir: i32) {
        if !self.handle_overlay_wheel(dir) {
            self.scroll_wheel_body(dir);
        }
    }

    fn handle_overlay_wheel(&mut self, dir: i32) -> bool {
        self.handle_overlay_wheel_at(dir, None)
    }

    /// Original overlay wheel dispatch, shared by direct and pointer wheel input.
    /// Returning false lets the event reach an activity list or the transcript.
    fn handle_overlay_wheel_at(&mut self, dir: i32, pos: Option<Position>) -> bool {
        if self.permission.as_ref().is_some_and(|s| s.edit_preview) {
            self.scroll_edit_diff(dir.saturating_mul(3));
            return true;
        }
        if self.permission.is_some() {
            permission_overlay::scroll(self, dir.saturating_mul(3));
            return true;
        }
        if let Some(state) = self.overlays.session_confirm.as_mut() {
            session_confirm_overlay::move_selection(state, dir);
            return true;
        }
        if let Some(state) = self.overlays.rewind.as_mut() {
            rewind_overlay::move_selection(state, dir);
            return true;
        }
        if self.modal_is_open()
            && (self.overlay_view_width() < 20 || self.overlay_view_height() < 6)
        {
            return true;
        }
        if let Some(history) = &self.overlays.prompt_history {
            history.move_selection(&mut self.overlays.modal_list, dir as isize);
            return true;
        }
        if self.slash_card_open() {
            self.move_slash_by(dir);
            return true;
        }
        if self.mention_card_open() {
            self.move_mention_selection(dir);
            return true;
        }
        if self.scroll_modal_details(dir.saturating_mul(3)) {
            return true;
        }
        self.overlays.reset_detail_scroll_on_input();
        if let Some((state, visible_rows, total_rows)) = self.changes_viewport() {
            changes_overlay::scroll_by(state, dir, visible_rows, total_rows);
            self.dirty = true;
            return true;
        }
        if let Some(agents) = self.overlays.agents.as_mut() {
            agents.handle_wheel(pos, dir);
            self.dirty = true;
            return true;
        }
        if self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.detail_list.is_some()
            || self.overlays.subagents.is_some()
            || self.overlays.model.is_some()
            || self.overlays.effort.is_some()
            || self.overlays.permissions.is_some()
            || self.overlays.fork.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.tasks.is_some()
            || self.overlays.queue_focused()
        {
            self.sync_subagents_overlay();
            let page_step = if self.overlays.queue_focused() {
                self.overlays.queue_page_step()
            } else {
                self.overlay_page_step()
            };
            let ctx = OverlayCtx {
                width: self.overlay_view_width(),
                height: self.overlay_view_height(),
                page_step,
                queued: &self.queued,
                cwd: &self.cwd,
                subagents: &self.subagents,
            };
            self.overlays.move_selection(dir, ctx);
            if self.overlays.queue_focused() {
                self.overlays.reveal_queue();
            }
            return true;
        }
        false
    }

    fn scroll_wheel_body(&mut self, dir: i32) {
        if !self.subagent_view_stack.is_empty() {
            self.scroll_subagent_view(dir.saturating_mul(3));
            return;
        }
        self.scroll_by(dir.saturating_mul(3));
    }

    fn handle_click(&mut self, pos: Position, captured_at: Instant) -> Option<InputEvent> {
        if self.overlays.queue_painted() {
            if let Some(&(idx, _)) = self
                .geometry
                .row_hits
                .iter()
                .find(|(_, rect)| rect.contains(pos))
            {
                if !self.queued.is_empty() && idx < self.queued.len() {
                    self.invalidate_rail_frame();
                    if let Some(overlay) = self.overlays.queue.as_mut() {
                        overlay.selected = idx;
                        overlay.focused = true;
                    }
                    self.overlays.reveal_queue();
                    self.cancel_esc_arm();
                    self.focus = Focus::Input;
                    self.dirty = true;
                    return None;
                }
            }
        }
        if self.overlays.subagents.is_some() {
            self.sync_subagents_overlay();
        }
        if let Some(layout) = &self.geometry.card_layout {
            if layout.outer.contains(pos) {
                if let Some(overlay) = self.overlays.session_confirm.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        overlay.selected = idx.min(1);
                        self.dirty = true;
                    }
                } else if let Some(overlay) = self.overlays.rewind.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        match overlay {
                            RewindState::Picker { points, selected } => {
                                *selected = idx.min(points.len().saturating_sub(1));
                            }
                            RewindState::Confirm { selected, .. } => {
                                *selected = idx.min(1);
                            }
                        }
                        self.dirty = true;
                    }
                } else if let Some(overlay) = self.overlays.copy.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if !overlay.items.is_empty() && idx < overlay.items.len() {
                            overlay.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if let Some(overlay) = self.overlays.subagents.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if idx < overlay.rows {
                            overlay.select_index(&self.subagents, idx);
                            self.dirty = true;
                        }
                    }
                } else if let Some(overlay) = self.overlays.effort.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if !overlay.levels.is_empty() && idx < overlay.levels.len() {
                            overlay.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if let Some(overlay) = self.overlays.permissions.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if idx < permissions_overlay::PERMISSION_CHOICES.len() {
                            overlay.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if let Some(overlay) = self.overlays.fork.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        fork_overlay::click(overlay, idx);
                        self.dirty = true;
                    }
                } else if let Some(history) = self.overlays.prompt_history.as_ref() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if idx < history.match_count() {
                            self.overlays.modal_list.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if self.slash_card_open() {
                    let painted = self.painted_slash.as_ref()?;
                    // The backend can resize before its Resize event is dispatched.
                    let size = self.terminal.size().ok()?;
                    if captured_at < painted.presented_at
                        || painted.terminal_size != (size.width, size.height)
                        || painted.terminal_size != (self.width, self.height)
                        || painted.query != self.input.buffer()
                        || painted.subagent != self.active_subagent_view().is_some()
                        || painted.layout.outer != layout.outer
                    {
                        return None;
                    }
                    let entries = self.slash_entries();
                    if painted.entries != entries
                        || painted.layout.selected != self.input.slash_index()
                        || self.current_slash_layout(&entries).as_ref() != Some(&painted.layout)
                    {
                        return None;
                    }
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        let offsets = painted.layout.viewport_for(idx);
                        self.input.select_slash(idx);
                        self.update_slash_offsets(&entries, offsets);
                        self.dirty = true;
                    }
                } else if self.mention_card_open() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        self.complete_clicked_mention(idx);
                    }
                }
                return None;
            }
        }
        if self.modal_overlay_open() || self.slash_card_open() {
            return None;
        }
        if self.geometry.confirmation_area.contains(pos) {
            return None;
        }
        if self.geometry.cue_area.height > 0 && self.geometry.cue_area.contains(pos) {
            if self.geometry.cue_button.contains(pos) {
                self.return_to_bottom();
                self.dirty = true;
            }
            return None;
        }
        if self.geometry.input_area.contains(pos) {
            self.focus = Focus::Input;
            return None;
        }
        if let Some(&(target, _)) = self
            .geometry
            .header_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
        {
            let active_selection = if self.subagent_view_stack.is_empty() {
                self.selection
            } else {
                self.active_subagent_selection()
            };
            self.header_toggle_arm = (self.focus == Focus::Scrollback
                && active_selection == Some(target))
            .then_some(target);
            self.select_transcript_target(target);
            return None;
        }
        if let Some(&(target, _)) = self
            .geometry
            .body_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
        {
            self.select_transcript_target(target);
        }
        None
    }

    pub(super) fn select_transcript_target(&mut self, target: InteractionTarget) {
        self.focus = Focus::Scrollback;
        if self.subagent_view_stack.is_empty() {
            self.selection = Some(target);
            self.leave_follow_for_selection();
        } else {
            // The target is already under the pointer. Keyboard navigation's
            // reveal step would move a long child reply under a held mouse.
            self.set_child_selection(Some(target));
            self.leave_child_follow_for_selection();
        }
        self.dirty = true;
    }

    pub(super) fn handle_header_release(&mut self, col: u16, row: u16) {
        let armed = self.header_toggle_arm.take();
        let pos = Position::new(col, row);
        if self.modal_overlay_open()
            || self.slash_card_open()
            || self.geometry.confirmation_area.contains(pos)
            || (self.geometry.cue_area.height > 0 && self.geometry.cue_area.contains(pos))
            || self.geometry.input_area.contains(pos)
        {
            return;
        }
        let Some(&(target, _)) = self
            .geometry
            .header_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
        else {
            return;
        };
        self.focus = Focus::Scrollback;
        if self.subagent_view_stack.is_empty() {
            self.selection = Some(target);
        } else {
            self.set_child_selection(Some(target));
        }
        if armed == Some(target) {
            self.toggle_selected_collapsed();
        } else {
            if self.subagent_view_stack.is_empty() {
                self.leave_follow_for_selection();
            } else {
                self.leave_child_follow_for_selection();
            }
            self.dirty = true;
        }
    }
}
