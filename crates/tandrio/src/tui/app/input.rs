use super::*;
use crate::tui::modal_list::ModalListState;
use crate::tui::modal_window::ModalWindowState;
use crate::tui::slash_menu::PageDirection;

impl TuiView {
    pub(super) fn cancel_esc_arm(&mut self) {
        if let Some(hint) = self
            .pending_esc
            .as_ref()
            .and_then(|pending| esc_arm_hint(pending.arm))
        {
            if self.toast.as_ref().is_some_and(|toast| toast.text == hint) {
                self.toast = None;
            }
        }
        self.pending_esc = None;
    }

    pub(super) fn arm_esc(&mut self, arm: EscArm, now: Instant) {
        self.pending_esc = Some(PendingEsc {
            arm,
            until: now + ESC_DOUBLE_PRESS_TTL,
        });
        if let Some(hint) = esc_arm_hint(arm) {
            self.toast(hint, ESC_DOUBLE_PRESS_TTL, ToastKind::Info);
        }
    }

    pub(super) fn try_handle_esc_policy(&mut self, key: &KeyEvent) -> EscPolicy {
        if key.code != KeyCode::Esc || !key.modifiers.is_empty() {
            self.cancel_esc_arm();
            return EscPolicy::NotEsc;
        }
        if self.editing_queue.is_some() && !self.overlays.queue_focused() {
            return EscPolicy::Handled(self.abort_queue_edit());
        }
        // The pill advertises Esc only while older rows hide the tail.
        if !self.follow {
            self.sync_scrollback();
            if self.follow_cue_active() {
                self.cancel_esc_arm();
                self.return_to_bottom();
                return EscPolicy::Handled(None);
            }
        }
        let now = Instant::now();
        if let Some(pending) = self.pending_esc.take() {
            if now <= pending.until {
                return EscPolicy::Handled(match pending.arm {
                    EscArm::Clear => {
                        self.input.clear();
                        self.note_composer_replaced();
                        self.sync_active_draft_version();
                        self.toast = None;
                        None
                    }
                    EscArm::Rewind => {
                        self.toast = None;
                        Some(InputEvent::Line("/rewind".into()))
                    }
                });
            }
        }
        let has_draft = !self.input.is_empty();
        let has_user = self.transcript.has_user_entry();
        match (has_draft, self.focus, has_user) {
            (true, Focus::Input, _) => self.arm_esc(EscArm::Clear, now),
            (true, Focus::Scrollback, _) => self.focus = Focus::Input,
            (false, _, true) => self.arm_esc(EscArm::Rewind, now),
            (false, Focus::Scrollback, false) => self.focus = Focus::Input,
            (false, Focus::Input, false) => {}
        }
        EscPolicy::Handled(None)
    }

    pub(super) fn is_shift_tab(key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::BackTab
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                true
            }
            KeyCode::Tab if key.modifiers == KeyModifiers::SHIFT => true,
            _ => false,
        }
    }

    pub(super) fn dispatch_key(
        &mut self,
        mut key: KeyEvent,
        captured_at: Instant,
    ) -> Option<InputEvent> {
        if self.permission.is_some()
            || self.question.is_some()
            || self.overlays.session_confirm.is_some()
            || self.overlays.rewind.is_some()
        {
            self.overlays.reset_detail_scroll_on_input();
            self.cancel_esc_arm();
            if self.permission.is_some() {
                return permission_overlay::handle_key(self, key, captured_at);
            }
            if let Some(state) = self.question.as_mut() {
                // A held answer key can outlive a frame or even a queued card.
                // On legacy terminals only a different key or an idle gap
                // distinguishes a new press from autorepeat.
                if let Some((code, last)) = self.last_question_shortcut.take() {
                    if code == key.code
                        && captured_at.saturating_duration_since(last)
                            < crate::ui::LEGACY_KEY_IDLE_UNLOCK
                    {
                        self.last_question_shortcut = Some((code, captured_at));
                        return None;
                    }
                }
                let previous = state.active_question;
                let ev = state.handle_key(key);
                if ev.is_some()
                    || (state.active_question != previous
                        && matches!(key.code, KeyCode::Enter | KeyCode::Char('1'..='5')))
                {
                    self.last_question_shortcut = Some((key.code, captured_at));
                }
                self.dirty = true;
                return ev;
            }
            let page_step = self.overlay_page_step();
            let ctx = OverlayCtx {
                width: self.overlay_view_width(),
                height: self.overlay_view_height(),
                page_step,
                queued: &self.queued,
                cwd: &self.cwd,
                subagents: &self.subagents,
            };
            return self.overlays.handle_key(key, ctx);
        }
        if self.modal_input_hidden() {
            if key.code == KeyCode::Esc {
                self.close_modal();
            }
            return None;
        }
        if self.overlays.settings.is_some()
            && self
                .overlays
                .modal_list
                .setting_picker
                .as_ref()
                .is_some_and(|picker| picker.stale_permission_confirmation(key.code, captured_at))
        {
            return None;
        }
        if self.overlays.modal_chrome.error_scroll.is_none()
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let page = self
                .overlays
                .details_view_rows(self.overlay_view_width(), self.overlay_view_height())
                .max(1) as i32;
            if self.scroll_modal_details(if key.code == KeyCode::PageUp {
                -page
            } else {
                page
            }) {
                return None;
            }
        }
        self.overlays.reset_detail_scroll_on_input();
        // A value change can put the hidden parent back in search mode.
        // Its shortcuts must wait until the picker has closed.
        if self.modal_is_open()
            && self.overlays.modal_list.search_active
            && self.overlays.modal_list.setting_picker.is_none()
        {
            match key.code {
                KeyCode::Char(ch) if !ch.is_control() && !overlay_blocks_modified_char(&key) => {
                    let page_step = self.overlay_page_step();
                    let ctx = OverlayCtx {
                        width: self.overlay_view_width(),
                        height: self.overlay_view_height(),
                        page_step,
                        queued: &self.queued,
                        cwd: &self.cwd,
                        subagents: &self.subagents,
                    };
                    self.overlays.push_query_chars(std::iter::once(ch), ctx);
                    return None;
                }
                KeyCode::Enter if self.overlays.settings.is_none() => key.code = KeyCode::Down,
                KeyCode::Left | KeyCode::Right => return None,
                _ => {}
            }
        }
        if self.overlays.permissions.is_some()
            && Self::is_shift_tab(&key)
            && self.subagent_view_stack.is_empty()
        {
            self.cancel_esc_arm();
            return Some(InputEvent::CyclePermission);
        }
        let queue_was_focused = self.overlays.queue_focused();
        if queue_was_focused && !self.modal_card_open() && queue_overlay::is_row_command(&key) {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            if !self.queue_actions_visible() {
                self.toast(
                    "Resize to review queued messages",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
                return None;
            }
            if self.queue_selection_offscreen() || !self.queue_selection_presented_at(captured_at) {
                self.overlays.reveal_queue();
                self.dirty = true;
                return None;
            }
        }
        if queue_was_focused && !self.modal_card_open() {
            if key.code == KeyCode::Char('x')
                && key.modifiers.is_empty()
                && key.kind == KeyEventKind::Press
            {
                self.arm_queue_interrupt();
                return None;
            }
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                self.transcript.running_prompt_id()?;
                // Skills need their own turn to load and authorize the skill body.
                if self
                    .selected_pending_message()
                    .is_some_and(|row| row.kind == shell::QueuedKind::Skill)
                {
                    self.toast(
                        "Skills run as separate turns · x interrupt & run",
                        Duration::from_secs(3),
                        ToastKind::Info,
                    );
                    return None;
                }
            }
        }
        if self.overlays.resume.is_some()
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
            || queue_was_focused
        {
            self.cancel_esc_arm();
            self.sync_subagents_overlay();
            if let Some((state, visible_rows, total_rows)) = self.changes_viewport() {
                let page_step = visible_rows.max(1) as i32;
                let action = changes_overlay::handle_key(state, key, page_step, total_rows);
                if action == changes_overlay::ChangesKeyAction::Close {
                    self.close_modal();
                }
                return None;
            }
            if self.overlays.subagents.is_some()
                && key.code == KeyCode::Enter
                && key.modifiers.is_empty()
            {
                self.record_selected_subagent_open();
                return None;
            }
            let replace_pending = self.replace_pending;
            let page_step = if queue_was_focused {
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
            let event = self.overlays.handle_key(key, ctx);
            if queue_was_focused
                && matches!(
                    key.code,
                    KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
                )
            {
                self.overlays.reveal_queue();
            }
            if let Some((kind, text)) = self.overlays.take_clipboard_copy() {
                self.spawn_copy(kind, text);
            }
            if let Some(InputEvent::QueueReorder { prompt_id, delta }) = &event {
                self.apply_local_queue_reorder(prompt_id, *delta);
                self.overlays.reveal_queue();
            }
            if queue_was_focused && !self.overlays.queue_focused() {
                self.focus = Focus::Input;
            }
            return match event {
                Some(InputEvent::ResumeSession(_)) if replace_pending => {
                    self.toast(
                        "session operation in progress. Wait for it to finish and try again.",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                    None
                }
                Some(InputEvent::ResumeSession(_)) => {
                    self.overlays.close(OverlayKind::Resume);
                    event
                }
                Some(InputEvent::DeleteListedSession(_)) if replace_pending => {
                    self.toast(
                        "session operation in progress. Wait for it to finish and try again.",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                    None
                }
                Some(InputEvent::QueueBeginEdit(id)) => {
                    if self.editing_queue.as_ref().map(|s| s.prompt_id.as_str())
                        == Some(id.as_str())
                    {
                        None
                    } else if self.begin_queue_edit(id.clone()) {
                        Some(InputEvent::QueueBeginEdit(id))
                    } else if queue_was_focused {
                        self.invalidate_rail_frame();
                        if let Some(pane) = self.overlays.queue.as_mut() {
                            pane.focused = true;
                        }
                        None
                    } else {
                        None
                    }
                }
                Some(InputEvent::QueueSteer(id)) => {
                    if self.editing_queue.as_ref().map(|s| s.prompt_id.as_str())
                        == Some(id.as_str())
                    {
                        self.finish_queue_edit(QueueEditThen::Steer)
                    } else {
                        Some(InputEvent::QueueSteer(id))
                    }
                }
                Some(InputEvent::QueueRemove(id)) => {
                    if self.editing_queue.as_ref().map(|s| s.prompt_id.as_str())
                        == Some(id.as_str())
                    {
                        self.restore_queue_edit_stash();
                        self.editing_queue = None;
                    }
                    Some(InputEvent::QueueRemove(id))
                }
                other => other,
            };
        }
        if key.code == KeyCode::Esc && key.modifiers.is_empty() && self.dismiss_completion() {
            return None;
        }
        if key.code == KeyCode::F(5)
            && key.modifiers.is_empty()
            && matches!(
                self.root_history_notice(),
                Some(crate::ui::HistoryNotice::Outdated(_))
            )
        {
            return Some(InputEvent::Line("/rewind retry".to_owned()));
        }
        if self.handle_subagent_view_key(&key) {
            return None;
        }
        match self.try_handle_esc_policy(&key) {
            EscPolicy::Handled(outcome) => return outcome,
            EscPolicy::NotEsc => {}
        }
        if Self::is_shift_tab(&key) {
            if self.slash_card_open() || self.mention_card_open() {
                return None;
            }
            if !self.subagent_view_stack.is_empty() {
                self.toast(
                    "Only available in root session",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
                return None;
            }
            return Some(InputEvent::CyclePermission);
        }
        if self.slash_card_open() {
            return self.handle_slash_key(key);
        }
        if self.mention_card_open() {
            return self.handle_mention_key(key);
        }
        self.handle_key(key)
    }

    pub(super) fn dismiss_slash(&mut self) {
        self.input.dismiss_slash();
        self.reset_slash_viewport();
    }

    pub(super) fn dismiss_completion(&mut self) -> bool {
        if self.slash_card_open() {
            self.dismiss_slash();
        } else if self.mention_card_open() {
            self.input.dismiss_mention();
            self.sync_mention_list();
        } else {
            return false;
        }
        self.cancel_esc_arm();
        true
    }

    fn slash_navigation_layout(&mut self, entries: &[SlashEntryView]) -> Option<SlashLayout> {
        // The backend can resize before the queued Resize event reaches us.
        let size = self.terminal.size().ok()?;
        if size.width == 0 || size.height == 0 {
            // Leave the size change for the empty frame to reset Ratatui's buffer.
            self.painted_slash = None;
            return None;
        }
        if (self.width, self.height) != (size.width, size.height) {
            self.painted_slash = None;
            self.width = size.width;
            self.height = size.height;
        }
        self.current_slash_layout(entries)
    }

    fn page_slash(&mut self, direction: PageDirection) {
        let entries = self.slash_entries();
        let Some(layout) = self.slash_navigation_layout(&entries) else {
            return;
        };
        let (selected, offsets) = layout.page_target(direction);
        self.input.select_slash(selected);
        self.update_slash_offsets(&entries, offsets);
    }

    pub(super) fn move_slash_by(&mut self, delta: i32) {
        let entries = self.slash_entries();
        let previous = self.input.slash_index();
        self.input.move_slash(delta);
        let offsets = match self.slash_navigation_layout(&entries) {
            Some(layout) => layout.viewport,
            None if previous == self.input.slash_index() => self.slash_offsets(&entries),
            None => SlashViewport::default(),
        };
        self.update_slash_offsets(&entries, offsets);
    }

    pub(super) fn update_slash_offsets(
        &mut self,
        entries: &[SlashEntryView],
        offsets: SlashViewport,
    ) {
        self.slash_viewport.update(
            self.input.buffer(),
            self.active_subagent_view().is_some(),
            entries,
            offsets,
        );
    }

    pub(super) fn handle_slash_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        match key.code {
            KeyCode::PageUp => {
                self.page_slash(PageDirection::Up);
                None
            }
            KeyCode::PageDown => {
                self.page_slash(PageDirection::Down);
                None
            }
            KeyCode::Up => {
                self.move_slash_by(-1);
                None
            }
            KeyCode::Down => {
                self.move_slash_by(1);
                None
            }
            KeyCode::Tab => {
                self.input.tab_complete();
                None
            }
            KeyCode::Esc => {
                self.dismiss_slash();
                None
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
                None
            }
            KeyCode::Enter if self.replace_pending && !self.is_empty_subagent_composer() => {
                self.toast(
                    "session operation in progress. Wait for it to finish and try again.",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                None
            }
            KeyCode::Enter => {
                // Queued keys may predate a successful redraw. Check what is
                // visible at dispatch, without applying the mouse timestamp.
                let entries = self.slash_entries();
                if self.painted_slash_selection(&entries).is_none() {
                    self.dirty = true;
                    return None;
                }
                self.composer_submit_event()
            }
            _ => self.handle_key(key),
        }
    }

    pub(super) fn handle_mention_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        self.sync_mention_list();
        let n = self.mention_hits.len();
        match key.code {
            KeyCode::PageUp => {
                self.move_mention_selection(-self.overlay_page_step());
                None
            }
            KeyCode::PageDown => {
                self.move_mention_selection(self.overlay_page_step());
                None
            }
            KeyCode::Up => {
                self.move_mention_selection(-1);
                None
            }
            KeyCode::Down => {
                self.move_mention_selection(1);
                None
            }
            KeyCode::Tab => {
                self.complete_selected_mention();
                None
            }
            KeyCode::Right if n > 0 => {
                self.complete_selected_mention();
                None
            }
            KeyCode::Esc => {
                self.input.dismiss_mention();
                self.sync_mention_list();
                None
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
                None
            }
            KeyCode::Enter if self.replace_pending && !self.is_empty_subagent_composer() => {
                self.toast(
                    "session operation in progress. Wait for it to finish and try again.",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                None
            }
            KeyCode::Enter if n > 0 => {
                self.complete_selected_mention();
                None
            }
            KeyCode::Enter if self.mention_searching && self.focus == Focus::Input => None,
            _ => self.handle_key(key),
        }
    }

    pub(super) fn dismiss_peer_modals(&mut self, keep: OverlayKind) {
        self.overlays.dismiss_peers(keep);
        self.dismiss_slash();
        self.input.dismiss_mention();
        self.sync_mention_list();
    }

    pub(super) fn dismiss_rewind_delete_card_peers(&mut self) {
        self.overlays.help = None;
        self.overlays.prompt_history = None;
        self.overlays.copy = None;
        self.overlays.detail_list = None;
        self.overlays.subagents = None;
        self.overlays.close(OverlayKind::Agents);
        self.overlays.model = None;
        self.overlays.effort = None;
        self.overlays.permissions = None;
        self.overlays.fork = None;
        self.overlays.rename = None;
        self.overlays.settings = None;
        self.overlays.tasks = None;
        self.overlays.changes = None;
        self.overlays.mcps = None;
        self.overlays.skills = None;
        self.overlays.resume = None;
        self.overlays.modal_list = ModalListState::new();
        self.overlays.modal_chrome = ModalWindowState::new();
        self.overlays.suspend_queue();
    }

    pub(super) fn apply_local_queue_reorder(&mut self, prompt_id: &str, delta: i32) {
        let Some(selected) = self
            .queued
            .iter()
            .position(|item| item.prompt_id == prompt_id)
        else {
            return;
        };
        let target = selected as i32 + delta;
        if target < 0 || target >= self.queued.len() as i32 {
            return;
        }
        self.queued.swap(selected, target as usize);
    }
}
