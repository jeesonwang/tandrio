use super::super::card::ScreenLayout;
use super::super::modal_list::ModalListState;
use super::super::modal_window::ModalWindowState;
use super::*;

pub(super) struct FrameCommit {
    pub(super) chrome: ModalWindowState,
    pub(super) modal_list: ModalListState,
    pub(super) modal_row_hits: Vec<(usize, Rect, Option<String>)>,
    pub(super) screen: ScreenLayout,
    pub(super) cue_visible: bool,
    pub(super) cue_button: Rect,
    pub(super) card_layout: Option<CardLayout>,
    pub(super) approval_layout: Option<super::approval_layout::ApprovalLayout>,
    pub(super) approval_entry: Option<super::permission_navigation::ApprovalEntry>,
    pub(super) offset: usize,
    pub(super) page: u16,
    pub(super) total: usize,
    pub(super) remaining_replies: Option<Vec<EntryId>>,
    pub(super) follow_off: usize,
    pub(super) tasks_sync: Option<(usize, usize)>,
    pub(super) rail_paint: super::activity_rail::RailActivityPaint,
    pub(super) rail_task_demand: bool,
    pub(super) rail_scrolls: Vec<(super::super::rail::activity::RailGroupKind, usize)>,
    pub(super) todo_hit: Rect,
}

impl TuiView {
    /// A confirmation belongs to the exact card that was painted, including
    /// the target chosen in the rewind picker.
    pub(super) fn note_confirmation_frame(&mut self, card_visible: bool, action_visible: bool) {
        let (selected, paint) = if let Some(confirm) = self.overlays.session_confirm.as_mut() {
            (confirm.selected, &mut confirm.paint)
        } else if let Some(RewindState::Confirm {
            selected, paint, ..
        }) = self.overlays.rewind.as_mut()
        {
            (*selected, paint)
        } else {
            return;
        };
        if !card_visible {
            *paint = Default::default();
            return;
        }
        let now = Instant::now();
        paint.card_at.get_or_insert(now);
        paint.action_at = action_visible.then(|| paint.action_at.unwrap_or(now));
        paint.selected_at =
            (action_visible && selected == 0).then(|| paint.selected_at.unwrap_or(now));
    }

    /// Revoke activation and demand immediately, retaining committed geometry
    /// and the rail gesture capture until its release.
    pub(super) fn invalidate_rail_frame(&mut self) {
        self.cancel_rail_control_arm();
        self.rail_frame_valid = false;
        self.rail_task_demand = false;
        self.rail_running_cells.clear();
        self.rail_has_elapsed_rows = false;
    }

    pub(crate) fn invalidate_permission_input(&mut self) {
        self.invalidate_approval_entry();
        self.permission_press = None;
        self.last_permission_click = None;
        if let Some(state) = self.permission.as_mut() {
            state.actions_presented_at = None;
        }
    }

    // Guidance transitions keep the active prompt bound to the editor so
    // queued typing is safe, but its previous page and mouse map are stale.
    pub(crate) fn invalidate_approval_layout(&mut self) {
        self.invalidate_permission_input();
        self.approval_layout = None;
        self.permission_text_selection = None;
        if let Some(state) = &mut self.permission {
            state.hovered = None;
            self.note_approval_reflow();
            self.geometry.card_layout = None;
            self.dirty = true;
        }
    }

    pub(super) fn invalidate_unpainted_approval(&mut self) {
        self.invalidate_approval_layout();
        self.permission_frame_drawn = false;
    }

    pub(super) fn invalidate_unpainted_frame(&mut self) {
        self.painted_slash = None;
        if let Some(picker) = self.overlays.permissions.as_mut() {
            picker.note_frame(None);
        }
        if let Some(question) = self.question.as_mut() {
            question.invalidate_presentation();
        }
        self.invalidate_rail_frame();
        self.geometry.queue_selection = None;
        self.note_confirmation_frame(false, false);
        self.invalidate_unpainted_approval();
        self.queue_interrupt = None;
        self.overlays.modal_chrome.resume_delete_target = None;
        self.overlays.modal_chrome.resume_delete_presented_at = None;
        self.overlays.modal_list.settings_parent_presented_at = None;
        if let Some(picker) = self.overlays.modal_list.setting_picker.as_mut() {
            picker.rows_presented_at = None;
            picker.note_permission_frame(&[]);
        }
        self.dirty = true;
    }

    pub(super) fn commit_frame(&mut self, commit: FrameCommit) {
        let FrameCommit {
            chrome,
            modal_list,
            modal_row_hits,
            screen,
            cue_visible,
            cue_button,
            card_layout,
            approval_layout,
            approval_entry,
            offset,
            page,
            total,
            remaining_replies,
            follow_off,
            tasks_sync,
            rail_paint,
            rail_task_demand,
            rail_scrolls,
            todo_hit,
        } = commit;
        let mut chrome = chrome;
        if self.permission.is_some() || chrome.resume_delete_target.is_none() {
            chrome.resume_delete_target = None;
            chrome.resume_delete_presented_at = None;
        } else {
            chrome
                .resume_delete_presented_at
                .get_or_insert_with(Instant::now);
        }
        self.overlays.modal_chrome = chrome;
        self.overlays.modal_list = modal_list;
        if let Some(skills) = self.overlays.skills.as_mut() {
            let chrome = &self.overlays.modal_chrome;
            if self.permission.is_none()
                && self.overlays.session_confirm.is_none()
                && self.overlays.rewind.is_none()
                && chrome.popup_area.is_some()
                && (skills.items.is_empty() || chrome.search_bar_rect.is_some())
            {
                skills.input_since.get_or_insert_with(Instant::now);
            }
        }
        if self.overlays.settings.is_some() {
            let chrome = &self.overlays.modal_chrome;
            let visible = self.permission.is_none()
                && self.overlays.session_confirm.is_none()
                && self.overlays.rewind.is_none()
                && chrome.popup_area.is_some();
            let list = &mut self.overlays.modal_list;
            let picker_visible =
                visible && chrome.picker_viewport.is_some_and(|area| !area.is_empty());
            if picker_visible {
                list.note_picker_painted();
            }
            let presented_at = if let Some(picker) = list.setting_picker.as_mut() {
                picker.note_permission_frame(if picker_visible { &modal_row_hits } else { &[] });
                &mut picker.rows_presented_at
            } else {
                &mut list.settings_parent_presented_at
            };
            if !visible || self.geometry.modal_row_hits != modal_row_hits {
                *presented_at = None;
            }
            if visible {
                presented_at.get_or_insert_with(Instant::now);
            }
        }
        self.geometry.modal_row_hits = modal_row_hits;
        if let Some((wrap_width, list_scroll)) = tasks_sync {
            if let Some(tasks) = self.overlays.tasks.as_ref() {
                tasks.sync_render_scroll_state(wrap_width, list_scroll);
            }
        }
        if self.permission.is_some() {
            self.overlays.modal_chrome.popup_area = None;
            self.overlays.modal_chrome.close_button_rect = None;
            self.geometry.modal_row_hits.clear();
        }
        if let Some(remaining) = remaining_replies {
            self.transcript.unseen_agent_replies = remaining;
        }
        if self.geometry.rail_area != screen.rail
            || self.geometry.rail_controls != rail_paint.controls
            || self.geometry.rail_lists != rail_paint.lists
        {
            self.geometry.rail_generation = self.geometry.rail_generation.wrapping_add(1);
            self.cancel_rail_control_arm();
        }
        self.geometry.rail_controls = rail_paint.controls;
        self.geometry.rail_lists = rail_paint.lists;
        self.geometry.todo_list_area = todo_hit;
        self.rail_running_cells = rail_paint.running_cells;
        self.rail_has_elapsed_rows = rail_paint.has_elapsed_rows;
        self.last_rail_elapsed_sec = rail_paint
            .has_elapsed_rows
            .then(|| chrono::Utc::now().timestamp());
        self.rail_task_demand = rail_task_demand;
        self.rail_frame_valid = true;
        for (kind, scroll) in rail_scrolls {
            match kind {
                super::super::rail::activity::RailGroupKind::Subagents => {
                    self.rail_subagent_group.scroll = scroll
                }
                super::super::rail::activity::RailGroupKind::BackgroundTasks => {
                    self.rail_task_group.scroll = scroll
                }
            }
        }
        #[cfg(test)]
        {
            self.draw_count = self.draw_count.saturating_add(1);
        }
        self.scroll = offset;
        self.page = page;
        self.last_total = total;
        self.geometry.transcript_area = screen.transcript;
        self.geometry.rail_area = screen.rail;
        #[cfg(test)]
        {
            self.geometry.footer_area = screen.footer;
        }
        self.geometry.confirmation_area = screen.confirmation;
        self.geometry.cue_area = if cue_visible {
            screen.cue
        } else {
            Rect::default()
        };
        self.geometry.cue_button = if cue_visible {
            cue_button
        } else {
            Rect::default()
        };
        if let (Some(state), Some(plan)) = (&mut self.permission, &approval_layout) {
            if !plan.layout.visible_body.is_empty() {
                state.body_anchor = plan.reading_anchor;
                state.body_scroll = plan.layout.visible_body.start;
            }
        }
        self.approval_layout = approval_layout;
        self.commit_approval_navigation(approval_entry);
        self.geometry.card_layout = card_layout;
        self.permission_frame_drawn = self.permission.is_some();
        if !self.subagent_view_stack.is_empty() {
            self.rebuild_child_hits(page as usize);
        } else {
            self.rebuild_hits(offset, page as usize);
        }
        if page > 0 && self.scroll >= follow_off && (self.follow || self.selection.is_none()) {
            self.follow = true;
            self.new_output = false;
            self.anchor = None;
        } else if !self.follow {
            self.anchor = self.scrollback.anchor_at(self.scroll);
        }
        self.dirty = false;
    }
}
