use super::*;

impl TuiView {
    pub(super) fn modal_card_open(&self) -> bool {
        self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.prompt_history.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.detail_list.is_some()
            || self.overlays.subagents.is_some()
            || self.overlays.agents.is_some()
            || self.overlays.model.is_some()
            || self.overlays.effort.is_some()
            || self.overlays.permissions.is_some()
            || self.overlays.fork.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.tasks.is_some()
            || self.overlays.changes.is_some()
    }

    pub(super) fn modal_overlay_open(&self) -> bool {
        self.modal_card_open() || self.overlays.queue_focused()
    }

    pub(super) fn card_slot_occupied(&self) -> bool {
        self.modal_card_open() || self.slash_card_open() || self.mention_card_open()
    }

    pub(super) fn queue_slot_occupied(&self) -> bool {
        self.modal_card_open() || !self.subagent_view_stack.is_empty()
    }

    pub(super) fn modal_toast_reserved(&self) -> bool {
        self.permission.is_none() && self.modal_is_open() && self.toast.is_some() && self.height > 0
    }

    pub(super) fn overlay_view_height(&self) -> u16 {
        // Modal notices share the bottom border with the popup. Rendering and
        // input must keep the same viewport while a notice is visible.
        self.height
    }

    pub(super) fn modal_input_hidden(&self) -> bool {
        self.modal_is_open()
            && self.overlays.agents.is_none()
            && (self.overlay_view_width() < 20 || self.overlay_view_height() < 6)
    }

    pub(super) fn overlay_area_for(&self, rail: Rect) -> Rect {
        let width = if rail.width > 0 { rail.x } else { self.width };
        Rect::new(0, 0, width.min(self.width), self.overlay_view_height())
    }

    pub(super) fn overlay_view_width(&self) -> u16 {
        self.overlay_area_for(self.geometry.rail_area).width
    }

    pub(super) fn queue_actions_visible(&self) -> bool {
        self.overlays.queue_visible > 0
            && self.overlays.queue.as_ref().is_some_and(|pane| {
                queue_overlay::can_review(
                    &self.queued,
                    pane.selected,
                    self.geometry.queue_list_area.width as usize,
                )
            })
    }

    pub(super) fn queue_selection_offscreen(&self) -> bool {
        let start = self.overlays.queue_scroll;
        let visible = self.overlays.queue_visible;
        visible > 0
            && self.overlays.queue.as_ref().is_some_and(|pane| {
                !(start..start.saturating_add(visible)).contains(&pane.selected)
            })
    }

    pub(super) fn can_show_follow_cue(&self) -> bool {
        !self.card_slot_occupied()
    }

    pub(super) fn interrupted_editor(&self) -> Option<(&'static str, &str)> {
        let overlays = &self.overlays;
        if let Some(rename) = &overlays.rename {
            return Some(("Rename", &rename.buffer));
        }
        if overlays.editing_setup() {
            // Keep URLs and skill instructions out of the approval footer.
            return Some(("Editing setup", ""));
        }
        if let Some(roles) = &overlays.agents {
            return roles.active_search().map(|query| ("Search", query));
        }
        if overlays.settings.is_some() {
            if let Some(picker) = &overlays.modal_list.setting_picker {
                return picker.active_editor();
            }
        }
        let searchable = overlays.settings.is_some()
            || overlays.help.is_some()
            || overlays.resume.is_some()
            || overlays.skills.is_some()
            || overlays.mcps.is_some()
            || overlays
                .model
                .as_ref()
                .is_some_and(model_overlay::ModelState::is_modal);
        (overlays.prompt_history.is_some() || (searchable && overlays.modal_list.search_active))
            .then_some(("Search", &overlays.modal_list.query))
    }

    pub(super) fn editing_permission_draft(&self) -> bool {
        self.permission
            .as_ref()
            .is_some_and(|state| state.focus == PermissionFocus::Composer)
    }

    pub(crate) fn composer_has_focus(&self) -> bool {
        self.focus == Focus::Input && !self.modal_overlay_open()
    }

    pub(super) fn root_history_notice(&self) -> Option<&crate::ui::HistoryNotice> {
        if self.active_subagent_view().is_none() {
            self.history_notice.as_ref()
        } else {
            None
        }
    }

    pub(super) fn question_help_available(&self) -> bool {
        self.input.is_empty() && !self.modal_overlay_open()
    }

    pub(super) fn queue_review_available(&self) -> bool {
        self.subagent_view_stack.is_empty()
            && self.composer_has_focus()
            && self.input.buffer().trim().is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
            && !self.slash_card_open()
            && !self.mention_card_open()
            && !self.queued.is_empty()
    }

    pub(super) fn sync_queue_card_slot(&mut self) {
        self.restore_queue_if_pending();
    }

    pub(super) fn auto_show_unfocused_queue(&mut self) {
        let n = self.queued.len();
        if n == 0 {
            return;
        }
        self.overlays.queue = Some(QueueState {
            selected: n - 1,
            focused: false,
        });
        self.overlays.queue_yielded = false;
        self.overlays.queue_prev_len = n;
    }

    pub(super) fn restore_queue_if_pending(&mut self) {
        if self.queued.is_empty() || self.queue_slot_occupied() {
            return;
        }
        if self.overlays.queue.is_some() {
            self.overlays.restore_yielded_queue();
        } else if self.overlays.queue_prev_len > 0 {
            self.auto_show_unfocused_queue();
        }
    }

    pub(super) fn overlay_page_step(&self) -> i32 {
        if self.modal_is_open()
            && (self.overlays.detail_list.is_some() || self.overlays.model.is_some())
        {
            if let Some(body) = self.overlays.modal_chrome.picker_viewport {
                return i32::from(body.height.max(1));
            }
        }
        self.geometry
            .card_layout
            .as_ref()
            .map(|c| c.body.height as i32)
            .unwrap_or(MAX_BODY_ROWS as i32)
            .max(1)
    }

    pub(super) fn mcps_or_skills_open(&self) -> bool {
        self.overlays.mcps.is_some() || self.overlays.skills.is_some()
    }

    pub(super) fn modal_is_open(&self) -> bool {
        self.overlays.detail_list.is_some()
            || self
                .overlays
                .model
                .as_ref()
                .is_some_and(model_overlay::ModelState::is_modal)
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.tasks.is_some()
            || self.overlays.agents.is_some()
            || self.overlays.changes.is_some()
    }

    pub(super) fn close_modal(&mut self) {
        if self.overlays.prompt_history.take().is_some() {
            self.overlays.modal_list = crate::tui::modal_list::ModalListState::new();
        }
        if let Some(state) = &self.overlays.detail_list {
            self.overlays.close(state.overlay_kind());
        }
        self.overlays.close(OverlayKind::Model);
        self.overlays.close(OverlayKind::Help);
        self.overlays.close(OverlayKind::Settings);
        self.overlays.close(OverlayKind::Mcps);
        self.overlays.close(OverlayKind::Skills);
        self.overlays.close(OverlayKind::Resume);
        self.overlays.close(OverlayKind::Tasks);
        self.overlays.close(OverlayKind::Agents);
        self.overlays.close(OverlayKind::Changes);
        self.geometry.modal_row_hits.clear();
        self.sync_queue_card_slot();
        self.dirty = true;
    }

    pub(crate) fn active_foreground_bash_count(&self) -> usize {
        match self.subagent_view_stack.last() {
            Some(view) if view.live => view.active_spawned_foreground_bashes.len(),
            Some(_) => 0,
            None => self.active_spawned_foreground_bashes.len(),
        }
    }

    pub(crate) fn can_ctrl_b_background(&self) -> bool {
        if self.modal_overlay_open() || self.permission.is_some() {
            return false;
        }
        if self.focus != Focus::Input {
            return false;
        }
        if self.slash_card_open() || self.mention_card_open() {
            return false;
        }
        if self.editing_queue.is_some() {
            return false;
        }
        if !self.input.is_empty() {
            return false;
        }
        if let Some(view) = self.subagent_view_stack.last() {
            if !view.live
                || self
                    .subagents
                    .iter()
                    .find(|row| view.matches_snapshot(row))
                    .is_some_and(|row| !row.can_background_bash)
            {
                return false;
            }
        }
        self.active_foreground_bash_count() > 0
    }
}
