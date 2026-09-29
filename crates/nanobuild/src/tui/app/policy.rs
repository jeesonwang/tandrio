use super::*;

impl TuiView {
    fn modal_card_open(&self) -> bool {
        self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.effort.is_some()
            || self.overlays.rename.is_some()
    }

    pub(super) fn modal_overlay_open(&self) -> bool {
        self.modal_card_open() || self.overlays.queue_focused()
    }

    pub(super) fn card_slot_occupied(&self) -> bool {
        self.modal_card_open() || self.slash_card_open() || self.mention_card_open()
    }

    pub(super) fn dropdown_needs_queue_slot(&self) -> bool {
        if !self.overlays.queue_painted() || self.overlays.queue_focused() || self.modal_card_open()
        {
            return false;
        }
        self.input.overlay_open() || self.input.mention_open()
    }

    pub(super) fn can_show_follow_cue(&self) -> bool {
        !self.card_slot_occupied() && !self.overlays.queue_painted()
    }

    pub(super) fn composer_has_focus(&self) -> bool {
        self.focus == Focus::Input && !self.modal_overlay_open()
    }

    pub(super) fn sync_queue_card_slot(&mut self) {
        if self.dropdown_needs_queue_slot() {
            self.overlays.yield_queue();
            return;
        }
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
        if self.queued.is_empty() || self.card_slot_occupied() {
            return;
        }
        if self.overlays.queue.is_some() {
            self.overlays.restore_yielded_queue();
        } else if self.overlays.queue_prev_len > 0 {
            self.auto_show_unfocused_queue();
        }
    }

    pub(super) fn overlay_page_step(&self) -> i32 {
        self.geometry
            .card_layout
            .as_ref()
            .map(|c| c.body.height as i32)
            .unwrap_or(MAX_BODY_ROWS as i32)
            .max(1)
    }

    pub(super) fn footer_context_hint(&self, slash_open: bool) -> Option<&'static str> {
        if self.permission.is_some() {
            Some("y once · a session · w always · n/Esc cancel")
        } else if self.overlays.delete.is_some() {
            Some("y delete · n/Esc cancel")
        } else if matches!(self.overlays.rewind, Some(RewindState::Picker { .. })) {
            Some("↑/↓ · Enter select · Esc")
        } else if matches!(self.overlays.rewind, Some(RewindState::Confirm { .. })) {
            Some("y rewind · n/Esc cancel")
        } else if self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
        {
            None
        } else if self.overlays.copy.is_some() {
            Some("↑/↓ · Enter copy · Esc close")
        } else if self.overlays.status.is_some() {
            Some("↑/↓ · Enter copy value · Esc")
        } else if self.overlays.model.is_some() || self.overlays.effort.is_some() {
            Some("↑/↓ · Enter select · Esc close")
        } else if self.overlays.rename.is_some() {
            Some("Enter save · Esc close")
        } else if self.overlays.queue_focused() {
            Some(QUEUE_FOOTER_HINT)
        } else if self.mention_card_open() {
            Some("↑/↓ · Tab/Enter/→ insert · Esc")
        } else if slash_open {
            Some("↑/↓ · Tab complete · Enter submit · Esc")
        } else {
            None
        }
    }

    pub(super) fn mcps_or_skills_open(&self) -> bool {
        self.overlays.mcps.is_some() || self.overlays.skills.is_some()
    }

    pub(super) fn modal_is_open(&self) -> bool {
        self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.resume.is_some()
    }

    pub(super) fn close_modal(&mut self) {
        self.overlays.close(OverlayKind::Help);
        self.overlays.close(OverlayKind::Settings);
        self.overlays.close(OverlayKind::Mcps);
        self.overlays.close(OverlayKind::Skills);
        self.overlays.close(OverlayKind::Resume);
        self.geometry.modal_row_hits.clear();
        self.sync_queue_card_slot();
        self.dirty = true;
    }
}
