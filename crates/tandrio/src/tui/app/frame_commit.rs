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
    pub(super) follow_off: usize,
    pub(super) tasks_sync: Option<(usize, usize)>,
}

impl TuiView {
    pub(super) fn commit_frame(
        &mut self,
        draw_result: io::Result<()>,
        commit: FrameCommit,
    ) -> io::Result<()> {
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
            follow_off,
            tasks_sync,
        } = commit;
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
        draw_result?;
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
        Ok(())
    }
}
