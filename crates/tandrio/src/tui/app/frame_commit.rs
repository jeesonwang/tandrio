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
    /// Revoke activation and demand immediately, retaining committed geometry
    /// and the rail gesture capture until its release.
    pub(super) fn invalidate_rail_frame(&mut self) {
        self.cancel_rail_control_arm();
        self.rail_frame_valid = false;
        self.rail_task_demand = false;
        self.rail_running_cells.clear();
        self.rail_has_elapsed_rows = false;
    }

    pub(super) fn invalidate_unpainted_frame(&mut self) {
        self.invalidate_rail_frame();
        self.geometry.queue_selection = None;
        self.permission_frame_drawn = false;
        self.queue_interrupt = None;
        self.overlays.modal_chrome.resume_delete_target = None;
        self.overlays.modal_chrome.resume_delete_presented_at = None;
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
