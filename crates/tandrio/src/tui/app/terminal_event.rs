use super::*;

fn normalize_single_line_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if c == '\n' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn repeat_key_id(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char(ch) => KeyCode::Char(ch.to_ascii_lowercase()),
        other => other,
    }
}

impl TuiView {
    // This path cannot submit an action, transfer focus or cancel a prompt.
    // It also receives text captured before the first permission frame.
    pub(crate) fn edit_behind_permission(&mut self, event: &Event) {
        let Some(focus) = self.permission.as_ref().map(|s| s.focus) else {
            return;
        };
        self.dirty = true;
        match (focus, event) {
            (PermissionFocus::Composer, Event::Key(key)) => {
                self.edit_composer(*key);
                self.sync_active_draft_version();
            }
            (PermissionFocus::Composer, Event::Paste(text)) => self.paste_into_composer(text),
            (PermissionFocus::Overlay, _) if self.interrupted_editor().is_some() => {
                self.edit_interrupted_overlay(event);
            }
            _ => {}
        }
    }

    fn edit_interrupted_overlay(&mut self, event: &Event) {
        let ctx = OverlayCtx {
            width: self.overlay_view_width(),
            height: self.overlay_view_height(),
            page_step: self.overlay_page_step(),
            queued: &self.queued,
            cwd: &self.cwd,
            subagents: &self.subagents,
        };
        let overlays = &mut self.overlays;
        if let Event::Key(key) = event {
            if key.code == KeyCode::Backspace
                || ((overlays.rename.is_some() || overlays.editing_setup())
                    && matches!(
                        key.code,
                        KeyCode::Delete
                            | KeyCode::Left
                            | KeyCode::Right
                            | KeyCode::Home
                            | KeyCode::End
                    ))
            {
                if let Some(history) = &mut overlays.prompt_history {
                    history.handle_key(&mut overlays.modal_list, *key, 1);
                } else {
                    let _ = overlays.handle_key(*key, ctx);
                }
                return;
            }
        }
        let text = match event {
            Event::Paste(text) => normalize_single_line_paste(text),
            Event::Key(key) if !has_edit_modifier(key) => match key.code {
                KeyCode::Char(ch) if !ch.is_control() => ch.to_string(),
                _ => return,
            },
            _ => return,
        };
        if let Some(rename) = &mut overlays.rename {
            rename.insert_str(&text);
        } else if let Some(history) = &mut overlays.prompt_history {
            history.paste_query(&mut overlays.modal_list, &text);
        } else {
            overlays.push_query_chars(text.chars(), ctx);
        }
    }

    fn paste_into_composer(&mut self, text: &str) {
        self.cancel_esc_arm();
        self.focus = Focus::Input;
        let home = dirs::home_dir();
        let paste_cwd = self.active_composer_cwd();
        if let Some(paths) = image_paths_from_paste(text, &paste_cwd, home.as_deref()) {
            for path in &paths {
                let _ = self
                    .input
                    .insert_image(protocol::ImageRef::path(path.display().to_string()));
            }
            self.dismiss_slash();
            self.input.dismiss_mention();
        } else {
            self.input.insert_str(text);
        }
        self.sync_active_draft_version();
        self.sync_mention_list();
        self.sync_queue_card_slot();
    }

    #[cfg(test)]
    pub fn handle_crossterm(&mut self, event: Event) -> Option<InputEvent> {
        self.handle_crossterm_at(event, Instant::now())
    }

    fn stale_confirmation_input(&self, event: &Event, captured_at: Instant) -> bool {
        let (selected, paint) = if let Some(state) = &self.overlays.session_confirm {
            (state.selected, state.paint)
        } else if let Some(RewindState::Confirm {
            selected,
            paint,
            presented_warning,
            ..
        }) = &self.overlays.rewind
        {
            let current = *presented_warning == self.overlays.rewind_warning();
            (*selected, if current { *paint } else { Default::default() })
        } else {
            return false;
        };
        let stale = |at: Option<Instant>| at.is_none_or(|time| captured_at < time);
        match event {
            Event::Key(key) => match repeat_key_id(key.code) {
                KeyCode::Enter if selected == 0 => stale(paint.selected_at),
                KeyCode::Char('y') => stale(paint.action_at),
                KeyCode::Char('j' | 'k')
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown => stale(paint.card_at),
                // Esc, n and Enter on Cancel remain available before paint.
                _ => false,
            },
            Event::Mouse(MouseEvent {
                kind:
                    MouseEventKind::ScrollUp
                    | MouseEventKind::ScrollDown
                    | MouseEventKind::Down(MouseButton::Left),
                ..
            }) => stale(paint.card_at),
            _ => false,
        }
    }

    pub(crate) fn handle_crossterm_at(
        &mut self,
        event: Event,
        captured_at: Instant,
    ) -> Option<InputEvent> {
        if let Event::Key(key) = &event {
            // The event loop can paint between two keys already queued by the reader.
            if self.permission.is_none()
                && matches!(key.code, KeyCode::Char('y' | 'Y'))
                && self
                    .overlays
                    .resume
                    .as_ref()
                    .is_some_and(|s| s.pending_delete)
                && (key.kind == KeyEventKind::Repeat
                    || self
                        .overlays
                        .modal_chrome
                        .resume_delete_presented_at
                        .is_some_and(|at| captured_at < at))
            {
                return None;
            }
            let norm = repeat_key_id(key.code);
            match key.kind {
                KeyEventKind::Release => {
                    if self
                        .last_question_shortcut
                        .is_some_and(|(code, _)| code == norm)
                    {
                        self.last_question_shortcut = None;
                    }
                    self.suppressed_permission_repeats.remove(&norm);
                    return None;
                }
                KeyEventKind::Repeat => {
                    // A press can have just changed focus from history or completion to the draft.
                    if norm == KeyCode::Enter
                        || ((self.overlays.session_confirm.is_some()
                            || self.overlays.rewind.is_some())
                            && norm == KeyCode::Char('y'))
                        || self.suppressed_permission_repeats.contains(&norm)
                        || self.permission.as_ref().is_some_and(|state| {
                            !state.guidance_active && state.focus == PermissionFocus::Review
                        })
                        || (self.permission.is_some() && norm == KeyCode::Esc)
                    {
                        return None;
                    }
                }
                KeyEventKind::Press => {
                    self.suppressed_permission_repeats.remove(&norm);
                }
            }
        }
        // A fresh Ctrl+C can interrupt while the destination is waiting for a
        // draw. Never carry a cancellation captured in the previous view across.
        if self.permission.is_some()
            && self.stale_approval_input(captured_at)
            && !self.fresh_transition_cancel(&event, captured_at)
            && matches!(event, Event::Key(_) | Event::Mouse(_) | Event::Paste(_))
        {
            return None;
        }
        if self.permission.is_none() && self.stale_confirmation_input(&event, captured_at) {
            self.dirty = true;
            return None;
        }
        if let Some(question) = self.question.as_mut().filter(|_| self.permission.is_none()) {
            match &event {
                Event::Resize(..) => question.invalidate_presentation(),
                Event::Key(key) if ctrl_char(key, 'c') => {}
                Event::Key(key) if key.code == KeyCode::Esc && key.kind != KeyEventKind::Repeat => {
                    if !question.accepts_cancel(captured_at) {
                        self.dirty = true;
                        return None;
                    }
                }
                Event::Key(key)
                    if key.kind == KeyEventKind::Repeat && !question.is_editing_other() =>
                {
                    return None
                }
                Event::Key(_) | Event::Paste(_) if !question.accepts_input(captured_at) => {
                    self.dirty = true;
                    return None;
                }
                _ => {}
            }
        }
        if self.permission.is_none()
            && (self
                .overlays
                .skills
                .as_ref()
                .is_some_and(|skills| skills.input_since.is_none_or(|since| captured_at < since))
                || (self.question.is_none()
                    && self.overlays.session_confirm.is_none()
                    && self.overlays.rewind.is_none()
                    && self
                        .overlays
                        .permissions
                        .as_ref()
                        .is_some_and(|picker| !picker.accepts_input(&event, captured_at))))
        {
            match &event {
                Event::Key(key) if key.code != KeyCode::Esc && !ctrl_char(key, 'c') => return None,
                Event::Paste(_) | Event::Mouse(_) => return None,
                _ => {}
            }
        }
        if self.permission.is_none() && !self.overlays.modal_list.accepts_catalog_input(captured_at)
        {
            match &event {
                Event::Key(key)
                    if !matches!(key.code, KeyCode::Esc | KeyCode::Left)
                        && !ctrl_char(key, 'c') =>
                {
                    return None
                }
                Event::Paste(_)
                | Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollUp | MouseEventKind::ScrollDown,
                    ..
                }) => return None,
                _ => {}
            }
        }
        // A plain move reports no held button. Stop a drag even if the
        // terminal lost the release while focus was elsewhere.
        if matches!(event, Event::FocusLost) {
            self.invalidate_approval_entry();
            let had_drag = self.text_selection.is_some_and(|s| s.held)
                || self.input_drag.is_some()
                || self
                    .permission_text_selection
                    .as_ref()
                    .is_some_and(|s| s.held)
                || self.rail_press
                || self.modal_pointer_capture
                || self.header_toggle_arm.is_some()
                || self.permission_press.is_some();
            if self.text_selection.is_some_and(|s| s.held) {
                self.text_selection = None;
            }
            if self
                .permission_text_selection
                .as_ref()
                .is_some_and(|s| s.held)
            {
                self.permission_text_selection = None;
            }
            self.input_drag = None;
            self.pointer_dragged = false;
            self.last_text_click = None;
            self.header_toggle_arm = None;
            self.rail_press = false;
            self.cancel_rail_control_arm();
            self.modal_pointer_capture = false;
            self.permission_press = None;
            if had_drag {
                self.dirty = true;
            }
            return None;
        }
        if matches!(event, Event::FocusGained) {
            self.dirty |= self.permission.is_some();
            return None;
        }
        if matches!(
            event,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                ..
            })
        ) {
            if self.text_selection.is_some_and(|s| s.held) {
                self.text_selection = None;
                self.header_toggle_arm = None;
                self.dirty = true;
            }
            if self
                .permission_text_selection
                .as_ref()
                .is_some_and(|s| s.held)
            {
                self.permission_text_selection = None;
                self.permission_press = None;
                self.dirty = true;
            }
            if self.input_drag.is_some() {
                self.input_drag = None;
                self.dirty = true;
            }
            self.pointer_dragged = false;
        }
        if let Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            ..
        }) = event
        {
            if self.permission.is_none() {
                self.note_pointer(column, row);
                return None;
            }
        }
        if matches!(&event, Event::Key(_) | Event::Paste(_) | Event::Resize(..)) {
            self.input_drag = None;
            self.input_click_range = None;
            self.last_text_click = None;
            self.geometry.input_stops.clear();
        }
        self.dirty = true;
        if self.queue_interrupt.is_some() {
            if self.queue_interrupt_valid() {
                if let Event::Key(key) = &event {
                    match key.code {
                        KeyCode::Char('y') if key.modifiers.is_empty() => {
                            if key.kind == KeyEventKind::Press {
                                return self.confirm_queue_interrupt(captured_at);
                            }
                            return None;
                        }
                        KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {}
                        _ if ctrl_char(key, 'c') => {}
                        _ => {
                            // Never let a key dismiss confirmation and also mutate a row.
                            self.queue_interrupt = None;
                            return None;
                        }
                    }
                }
            }
            self.queue_interrupt = None;
        }
        let input = match event {
            Event::Key(key)
                if self.permission.is_none() && self.overlays.prompt_history.is_some() =>
            {
                self.handle_prompt_history_key(key);
                None
            }
            Event::Key(key) if permission_overlay::copy_selection_if_requested(self, &key) => None,
            Event::Key(key)
                if self
                    .permission
                    .as_ref()
                    .is_some_and(|s| s.focus != PermissionFocus::Review)
                    && !ctrl_char(&key, 'c') =>
            {
                if key.code == KeyCode::Tab && key.modifiers.is_empty() {
                    if self.permission_frame_drawn && key.kind == KeyEventKind::Press {
                        self.invalidate_permission_input();
                        if let Some(state) = self.permission.as_mut() {
                            state.focus = PermissionFocus::Review;
                        }
                    }
                } else {
                    self.edit_behind_permission(&Event::Key(key));
                }
                None
            }
            Event::Key(key) if ctrl_char(&key, 'f') && self.permission.is_some() => {
                if key.kind != KeyEventKind::Press || self.stale_approval_layout(captured_at) {
                    return None;
                }
                if let Some(state) = self.permission.as_ref() {
                    permission_overlay::set_approval_expanded(self, !state.expanded);
                }
                None
            }
            Event::Key(key) if ctrl_char(&key, 'c') => {
                if self.question.is_none() && self.dismiss_completion() {
                    return None;
                }
                if self.permission.is_none()
                    && self.question.is_none()
                    && self.overlays.is_open(OverlayKind::NewSessionConfirm)
                {
                    self.cancel_esc_arm();
                    self.overlays.close(OverlayKind::NewSessionConfirm);
                    self.dirty = true;
                    return Some(InputEvent::NewSessionDecision(None));
                }
                // Dismiss informational overlays before interrupting a running turn.
                // Permission, delete and rewind have their own runtime cancellation paths.
                if self.permission.is_none()
                    && self.question.is_none()
                    && self.overlays.session_confirm.is_none()
                    && self.overlays.rewind.is_none()
                    && self.modal_card_open()
                {
                    self.cancel_esc_arm();
                    self.overlays.dismiss_peers(OverlayKind::Queue);
                    self.geometry.modal_row_hits.clear();
                    self.sync_queue_card_slot();
                    return None;
                }
                if !self.subagent_view_stack.is_empty() {
                    self.cancel_esc_arm();
                    if self.permission.is_none() {
                        if let Some(question) = self.question.as_ref() {
                            return Some(InputEvent::QuestionAction {
                                prompt_id: question.prompt_id,
                                action: crate::ui::QuestionAction::Cancel,
                            });
                        }
                        if self.overlays.session_confirm.is_some() {
                            self.overlays.close(OverlayKind::Delete);
                            return Some(InputEvent::DeleteCancel);
                        }
                        if self.overlays.rewind.is_some() {
                            self.overlays.close(OverlayKind::Rewind);
                            return Some(InputEvent::RewindCancel);
                        }
                    }
                    return self.handle_subagent_ctrl_c();
                }
                let editing = self.editing_queue.take();
                let editing_prompt_id = editing.as_ref().map(|session| session.prompt_id.clone());
                let edit_stash = editing.and_then(|session| session.stash);
                let queue_edit_aborted = editing_prompt_id.is_some();
                self.cancel_esc_arm();
                self.close_modal();
                self.overlays.copy = None;
                self.overlays.detail_list = None;
                self.overlays.subagents = None;
                self.overlays.model = None;
                self.overlays.effort = None;
                self.overlays.permissions = None;
                self.overlays.fork = None;
                self.overlays.rename = None;
                self.overlays.unfocus_queue();
                Some(InputEvent::CtrlC {
                    queue_edit_aborted,
                    editing_prompt_id,
                    edit_stash,
                })
            }
            Event::Key(key) if ctrl_char(&key, 'd') && self.input.is_empty() => {
                if self.modal_overlay_open() {
                    return None;
                }
                if !self.subagent_view_stack.is_empty() {
                    self.cancel_esc_arm();
                    self.toast(
                        "Only available in root session",
                        Duration::from_secs(2),
                        ToastKind::Info,
                    );
                    return None;
                }
                self.cancel_esc_arm();
                Some(InputEvent::Eof)
            }
            Event::Key(key) if ctrl_char(&key, 'r') && !self.modal_overlay_open() => {
                self.open_prompt_history();
                None
            }
            Event::Key(key) if ctrl_char(&key, 't') => {
                self.cancel_esc_arm();
                self.toggle_todos();
                None
            }
            Event::Key(key) if ctrl_char(&key, '.') => {
                if self.permission.is_some()
                    || self.question.is_some()
                    || self.overlays.session_confirm.is_some()
                    || self.overlays.rewind.is_some()
                {
                    return None;
                }
                self.cancel_esc_arm();
                Some(InputEvent::Line("/help".into()))
            }
            Event::Key(key)
                if matches!(key.code, KeyCode::Char('?'))
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && self.question_help_available() =>
            {
                self.cancel_esc_arm();
                Some(InputEvent::Line("/help".into()))
            }
            Event::Resize(w, h) => {
                self.painted_slash = None;
                if let Some(picker) = self.overlays.permissions.as_mut() {
                    picker.note_frame(None);
                }
                if let Some(picker) = self.overlays.modal_list.setting_picker.as_mut() {
                    picker.note_permission_frame(&[]);
                }
                self.invalidate_rail_frame();
                self.geometry.queue_selection = None;
                self.note_confirmation_frame(false, false);
                self.invalidate_unpainted_approval();
                self.width = w;
                self.height = h;
                self.text_selection = None;
                self.permission_text_selection = None;
                let _ = self.terminal.resize(Rect::new(0, 0, w, h));
                None
            }
            Event::Paste(text)
                if self
                    .permission
                    .as_ref()
                    .is_some_and(|state| state.guidance_active) =>
            {
                self.cancel_esc_arm();
                if let Some(state) = self.permission.as_mut() {
                    let normalized = normalize_single_line_paste(&text);
                    state.guidance_editor.insert_str(&normalized);
                }
                None
            }
            event @ Event::Paste(_) if self.permission.is_some() => {
                self.edit_behind_permission(&event);
                None
            }
            Event::Paste(text) if self.question.is_some() => {
                self.cancel_esc_arm();
                if let Some(state) = self.question.as_mut() {
                    if state.is_editing_other() {
                        let normalized = normalize_single_line_paste(&text);
                        state.paste_other(&normalized);
                    }
                }
                None
            }
            Event::Paste(_) if self.modal_input_hidden() => None,
            Event::Paste(_)
                if self.overlays.session_confirm.is_some() || self.overlays.rewind.is_some() =>
            {
                None
            }
            Event::Paste(text) if self.overlays.prompt_history.is_some() => {
                if let Some(history) = &mut self.overlays.prompt_history {
                    let normalized = normalize_single_line_paste(&text);
                    history.paste_query(&mut self.overlays.modal_list, &normalized);
                }
                None
            }
            Event::Paste(text)
                if self.overlays.resume.is_some()
                    || self.overlays.help.is_some()
                    || self.overlays.settings.is_some()
                    || self.overlays.skills.is_some()
                    || self.overlays.mcps.is_some()
                    || self.overlays.agents.is_some()
                    || self.overlays.model.is_some() =>
            {
                let normalized = normalize_single_line_paste(&text);
                let page_step = self.overlay_page_step();
                let ctx = OverlayCtx {
                    width: self.overlay_view_width(),
                    height: self.overlay_view_height(),
                    page_step,
                    queued: &self.queued,
                    cwd: &self.cwd,
                    subagents: &self.subagents,
                };
                self.overlays.push_query_chars(normalized.chars(), ctx);
                None
            }
            Event::Paste(text) if self.overlays.rename.is_some() => {
                self.cancel_esc_arm();
                if let Some(overlay) = self.overlays.rename.as_mut() {
                    let normalized = normalize_single_line_paste(&text);
                    overlay.insert_str(&normalized);
                }
                None
            }
            Event::Paste(_)
                if self.overlays.session_confirm.is_some()
                    || self.overlays.rewind.is_some()
                    || self.overlays.resume.is_some()
                    || self.overlays.copy.is_some()
                    || self.overlays.detail_list.is_some()
                    || self.overlays.subagents.is_some()
                    || self.overlays.effort.is_some()
                    || self.overlays.permissions.is_some()
                    || self.overlays.fork.is_some()
                    || self.overlays.tasks.is_some()
                    || self.overlays.changes.is_some()
                    || self.overlays.queue_focused() =>
            {
                None
            }
            Event::Paste(text) => {
                self.paste_into_composer(&text);
                None
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse, captured_at),
            Event::Key(key) => {
                let perm_before = self.permission.is_some();
                let guidance_before = self
                    .permission
                    .as_ref()
                    .is_some_and(|state| state.guidance_active);
                let out = self.dispatch_key(key, captured_at);
                let guidance_after = self
                    .permission
                    .as_ref()
                    .is_some_and(|state| state.guidance_active);
                if perm_before && (out.is_some() || guidance_before != guidance_after) {
                    self.suppressed_permission_repeats
                        .insert(repeat_key_id(key.code));
                }
                self.sync_active_draft_version();
                self.sync_mention_list();
                self.sync_queue_card_slot();
                out
            }
            _ => None,
        };
        // A dismissed or edited query can reopen before the next draw.
        // Explicit dismissals already reset the viewport. Layout and clicks
        // validate the full candidate list, so pointer events need no rematch.
        if !self.slash_viewport.entries.is_empty()
            && (self.slash_viewport.query != self.input.buffer()
                || self.slash_viewport.subagent != self.active_subagent_view().is_some()
                || self.modal_overlay_open() && !self.slash_card_open())
        {
            self.reset_slash_viewport();
        }
        if input.is_none() && self.subagent_open_request.is_some() {
            // The next draw installs the child. Restore the root stash and release
            // the actor's edit hold while this navigation can still emit an event.
            return self.abort_queue_edit();
        }
        input
    }

    fn open_prompt_history(&mut self) {
        if self.modal_overlay_open() {
            return;
        }
        self.cancel_esc_arm();
        if !self.subagent_view_stack.is_empty() {
            self.toast(
                "Only available in root session",
                Duration::from_secs(2),
                ToastKind::Info,
            );
            return;
        }
        use crate::tui::overlays::prompt_history::PromptHistory;
        self.overlays.prompt_history = Some(match &self.prompt_history_directory {
            Some(directory) => {
                PromptHistory::load(directory.clone(), self.transcript.show_timestamps())
            }
            None => PromptHistory::new(&self.transcript),
        });
        self.overlays.modal_list = crate::tui::modal_list::ModalListState::new();
        self.overlays.modal_list.search_active = true;
        self.overlays.modal_chrome = crate::tui::modal_window::ModalWindowState::new();
        self.geometry.modal_row_hits.clear();
        self.overlays.suspend_queue();
    }

    pub(super) fn poll_prompt_history(&mut self) {
        if let Some(history) = &mut self.overlays.prompt_history {
            self.dirty |= history.poll(&mut self.overlays.modal_list);
        }
    }

    fn handle_prompt_history_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc || ctrl_char(&key, 'c') {
            self.close_modal();
            return;
        }
        let page = self.overlay_page_step().max(1) as isize;
        let Some(history) = &mut self.overlays.prompt_history else {
            return;
        };
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            if let Some(text) = history
                .selected(&self.overlays.modal_list)
                .map(str::to_owned)
            {
                self.close_modal();
                self.set_input(&text);
            }
        } else {
            history.handle_key(&mut self.overlays.modal_list, key, page);
        }
    }
}
