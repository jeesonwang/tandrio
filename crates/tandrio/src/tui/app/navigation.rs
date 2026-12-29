use super::super::sticky::{header_rows, scroll_to_uncover, viewport_slots, ViewportSlot};
use super::*;

pub(super) fn entry_member_collapsed(transcript: &TranscriptModel, id: EntryId) -> Option<bool> {
    transcript.entry(id)?.activity_collapsed()
}

impl TuiView {
    /// Edit review ends on the last changed line, before the trailing gap.
    /// Leaving follow mode must start on the same row that was painted.
    pub(super) fn transcript_follow_offset(&self, page: usize) -> usize {
        if self
            .permission
            .as_ref()
            .is_some_and(|card| card.edit_preview)
        {
            self.scrollback.last_content_end().saturating_sub(page)
        } else {
            self.scrollback.follow_offset(page)
        }
    }

    pub(super) fn toggle_selected_collapsed(&mut self) {
        if !self.subagent_view_stack.is_empty() {
            self.activate_selected_in_subagent_view();
            return;
        }
        self.sync_scrollback();
        let Some(target) = self.selection else {
            return;
        };
        if let InteractionTarget::Member(id) = target {
            match self.transcript.entry(id) {
                Some(TranscriptEntry::SubagentRow { agent_id, .. }) => {
                    self.subagent_open_request = Some(agent_id.clone());
                    return;
                }
                Some(entry) if entry.activity_collapsed().is_some() => {}
                _ => return,
            }
        }
        self.with_header_anchor(target, |view| match target {
            InteractionTarget::GroupHeader(group_id) => {
                let expanded = view.activity_state.expanded(group_id);
                view.activity_state.set_expanded(group_id, !expanded);
            }
            InteractionTarget::Member(id) => {
                view.transcript.toggle_collapsed(id);
            }
        });
    }

    pub(super) fn handle_selected_right(&mut self) {
        self.sync_scrollback();
        let Some(target) = self.selection else {
            return;
        };
        match target {
            InteractionTarget::GroupHeader(group_id) => {
                if self.activity_state.expanded(group_id) {
                    if let Some(first) = first_member_of(&self.activity_units, group_id) {
                        self.select_target(InteractionTarget::Member(first));
                    }
                } else {
                    self.with_header_anchor(target, |view| {
                        view.activity_state.set_expanded(group_id, true);
                    });
                }
            }
            InteractionTarget::Member(id) => {
                if self.member_collapsed(id) == Some(true) {
                    self.with_header_anchor(target, |view| {
                        view.transcript.set_collapsed(id, false);
                    });
                }
            }
        }
    }

    pub(super) fn handle_selected_left(&mut self) {
        self.sync_scrollback();
        let Some(target) = self.selection else {
            return;
        };
        match target {
            InteractionTarget::GroupHeader(group_id) => {
                if self.activity_state.expanded(group_id) {
                    self.with_header_anchor(target, |view| {
                        view.activity_state.set_expanded(group_id, false);
                    });
                }
            }
            InteractionTarget::Member(id) => {
                if self.member_collapsed(id) == Some(false) {
                    self.with_header_anchor(target, |view| {
                        view.transcript.set_collapsed(id, true);
                    });
                } else if let Some(group_id) = group_id_of(&self.activity_units, id) {
                    let header = InteractionTarget::GroupHeader(group_id);
                    self.with_header_anchor(header, |view| {
                        view.activity_state.set_expanded(group_id, false);
                        view.selection = Some(header);
                    });
                }
            }
        }
    }

    pub(super) fn member_collapsed(&self, id: EntryId) -> Option<bool> {
        entry_member_collapsed(&self.transcript, id)
    }

    pub(super) fn with_header_anchor(
        &mut self,
        target: InteractionTarget,
        action: impl FnOnce(&mut Self),
    ) {
        let page = self.page.max(1) as usize;
        let visible = if self.follow {
            self.transcript_follow_offset(page)
        } else {
            self.scroll
        };
        let screen_row = self.scrollback.target_span(target).and_then(|(start, _)| {
            (start >= visible && start < visible.saturating_add(page)).then(|| start - visible)
        });
        action(self);
        self.dirty = true;
        self.sync_scrollback();
        let restore = self.selection.unwrap_or(target);
        let scroll = match (screen_row, self.scrollback.target_span(restore)) {
            (Some(row), Some((start, _))) => start.saturating_sub(row),
            (_, Some((start, _))) => start.min(visible),
            _ => visible,
        };
        self.leave_follow_for_selection();
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        self.scroll = scroll.min(max);
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    pub(super) fn enter_scrollback(&mut self) {
        self.sync_scrollback();
        self.focus = Focus::Scrollback;
        self.transcript.unseen_agent_replies.retain(|id| {
            self.scrollback
                .target_span(InteractionTarget::Member(*id))
                .is_some()
        });
        if let Some(&id) = self.transcript.unseen_agent_replies.first() {
            if self.page == 0 {
                self.transcript.unseen_agent_replies.remove(0);
            }
            self.select_target(InteractionTarget::Member(id));
            return;
        }
        let page = self.page.max(1) as usize;
        let start = if self.follow {
            self.transcript_follow_offset(page)
        } else {
            self.scroll
        };
        // A partially visible long reply already has a visible selection.
        // Entering keyboard navigation must not scroll back to its first row.
        self.selection = self
            .scrollback
            .interactive_in_view(start, page)
            .last()
            .copied();
        if self.selection.is_some() {
            self.leave_follow_for_selection();
        }
    }

    pub(super) fn move_selection(&mut self, dir: i32) {
        self.sync_scrollback();
        let ids = self.scrollback.interactive_targets();
        if ids.is_empty() {
            self.selection = None;
            return;
        }
        let next = match self
            .selection
            .and_then(|id| ids.iter().position(|item| *item == id))
        {
            Some(idx) => {
                let n = ids.len() as i32;
                ids[(idx as i32 + dir).clamp(0, n - 1) as usize]
            }
            None if dir >= 0 => ids[0],
            None => ids[ids.len() - 1],
        };
        self.select_target(next);
    }

    pub(super) fn select_target(&mut self, target: InteractionTarget) {
        self.selection = Some(target);
        self.leave_follow_for_selection();
        self.reveal(target);
    }

    pub(super) fn leave_follow_for_selection(&mut self) {
        self.sync_scrollback();
        let page = self.page.max(1) as usize;
        let visible = if self.follow {
            self.transcript_follow_offset(page)
        } else {
            self.scroll
        };
        if self.follow {
            self.seen_revision = self.transcript.content_revision();
            self.new_output = false;
        }
        self.follow = false;
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        self.scroll = visible.min(max);
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    pub(super) fn has_diff_viewport(&self, rows: u16) -> bool {
        rows > u16::from(self.active_subagent_view().is_some())
    }

    pub(crate) fn scroll_edit_diff(&mut self, delta: i32) {
        if !self.has_diff_viewport(self.page) {
            return;
        }
        if self.active_subagent_view().is_some() {
            self.scroll_subagent_view(delta);
        } else {
            self.scroll_by(delta);
        }
    }

    pub(crate) fn transcript_page_step(&mut self) -> i32 {
        // The child reserves its own one-line header. The parent's sticky
        // prompt can have a different height or be absent entirely.
        if self.active_subagent_view().is_some() {
            return self.subagent_body_rows() as i32;
        }
        self.sync_scrollback();
        let page = self.page.max(1) as usize;
        let scroll = if self.follow {
            self.transcript_follow_offset(page)
        } else {
            self.scroll
        };
        let header = self.sticky_header_rows_at(scroll, page);
        i32::try_from(page.saturating_sub(header).max(1)).unwrap_or(i32::MAX)
    }

    pub(super) fn reveal(&mut self, target: InteractionTarget) {
        self.sync_scrollback();
        let Some((start, len)) = self.scrollback.target_span(target) else {
            return;
        };
        let page = self.page.max(1) as usize;
        let visible = if self.follow {
            self.transcript_follow_offset(page)
        } else {
            self.scroll
        };
        let prompts = self.sticky_prompts();
        let slots = viewport_slots(visible, page, &prompts);
        let header = slots
            .iter()
            .position(|slot| matches!(slot, ViewportSlot::Content(_)))
            .unwrap_or(0);
        let origin = visible.saturating_add(header);
        let visible_end = visible.saturating_add(page);
        let end = start.saturating_add(len);
        let max = self.scrollback.total_lines().saturating_sub(page);
        let next = if start >= origin && end <= visible_end {
            return;
        } else if start < origin {
            scroll_to_uncover(start, page, &prompts)
        } else if end > visible_end {
            let aligned = end.saturating_sub(page).min(max);
            let covered = aligned.saturating_add(header_rows(aligned, page, &prompts)) > start;
            if covered {
                scroll_to_uncover(start, page, &prompts)
            } else {
                aligned
            }
        } else {
            return;
        };
        // Selecting a block owns the viewport even when it sits at max scroll.
        self.follow = false;
        self.scroll = next.min(max);
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    pub(super) fn scroll_to_top(&mut self) {
        self.leave_bottom_at(0);
        self.reconcile_scrolled_selection();
    }

    pub(super) fn return_to_bottom(&mut self) {
        self.follow = true;
        self.new_output = false;
        self.anchor = None;
        self.reconcile_scrolled_selection();
    }

    fn reconcile_scrolled_selection(&mut self) {
        if self.focus != Focus::Scrollback || self.selection.is_none() {
            return;
        }
        let page = usize::from(self.page);
        let offset = if self.follow {
            self.transcript_follow_offset(page)
        } else {
            self.scroll
        };
        let first = offset + self.sticky_header_rows_at(offset, page);
        self.selection = self.selection.filter(|target| {
            self.scrollback
                .target_visible(*target, first, offset.saturating_add(page))
        });
    }

    /// The reader is off the latest row, so the jump cue applies.
    /// Selecting a block that still shows the tail does not count.
    pub(super) fn follow_cue_active(&self) -> bool {
        if self.follow {
            return false;
        }
        let page = self.page.max(1) as usize;
        let visible_end = self.scroll.saturating_add(page);
        self.new_output || self.scrollback.last_content_end() > visible_end
    }

    pub(super) fn jump_user(&mut self, dir: i32) {
        self.sync_scrollback();
        let users = self.scrollback.user_line_starts();
        if users.is_empty() {
            return;
        }
        let current = self.scroll;
        let target = if dir < 0 {
            users
                .iter()
                .rev()
                .find(|(_, start)| *start < current)
                .or_else(|| users.first())
        } else {
            users
                .iter()
                .find(|(_, start)| *start > current)
                .or_else(|| users.last())
        };
        let Some((id, start)) = target else {
            return;
        };
        let id = *id;
        let max = self
            .scrollback
            .total_lines()
            .saturating_sub(self.page.max(1) as usize);
        if *start >= max {
            self.return_to_bottom();
        } else {
            self.leave_bottom_at(*start);
        }
        self.selection = Some(InteractionTarget::Member(id));
        if !self.follow {
            self.reveal(InteractionTarget::Member(id));
        }
    }

    pub(super) fn leave_bottom_at(&mut self, scroll: usize) {
        self.sync_scrollback();
        if self.follow {
            self.seen_revision = self.transcript.content_revision();
            self.new_output = false;
        }
        self.follow = false;
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        self.scroll = scroll.min(max);
        if self.page > 0 && self.scroll >= max {
            self.return_to_bottom();
        } else {
            self.anchor = self.scrollback.anchor_at(self.scroll);
        }
    }

    pub(super) fn note_new_output(&mut self) {
        if !self.follow && self.transcript.content_revision() > self.seen_revision {
            self.new_output = true;
        }
    }

    pub(crate) fn scroll_by(&mut self, delta: i32) {
        self.sync_scrollback();
        let max = self.transcript_follow_offset(self.page.max(1) as usize);
        if delta < 0 {
            if self.follow {
                self.seen_revision = self.transcript.content_revision();
                self.new_output = false;
                self.follow = false;
                self.scroll = max;
            }
            self.scroll = self.scroll.saturating_sub((-delta) as usize);
            self.anchor = self.scrollback.anchor_at(self.scroll);
        } else {
            if self.follow {
                return;
            }
            self.scroll = (self.scroll + delta as usize).min(max);
            if self.scroll >= max {
                self.return_to_bottom();
            } else {
                self.anchor = self.scrollback.anchor_at(self.scroll);
            }
        }
        self.reconcile_scrolled_selection();
    }
}
