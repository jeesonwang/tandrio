use super::*;

impl TuiView {
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        match key.code {
            KeyCode::PageUp => {
                if !self.subagent_view_stack.is_empty() {
                    return None;
                }
                let step = self.transcript_page_step();
                self.scroll_by(-step);
                None
            }
            KeyCode::PageDown => {
                if !self.subagent_view_stack.is_empty() {
                    return None;
                }
                let step = self.transcript_page_step();
                self.scroll_by(step);
                None
            }
            _ => match self.focus {
                Focus::Scrollback => self.handle_scrollback_key(key),
                Focus::Input => self.handle_input_key(key),
            },
        }
    }

    pub(super) fn handle_input_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        let is_exact_ctrl_b = (key.code == KeyCode::Char('\u{0002}') && key.modifiers.is_empty())
            || (matches!(key.code, KeyCode::Char('b' | 'B'))
                && key.modifiers == KeyModifiers::CONTROL);
        if is_exact_ctrl_b && self.can_ctrl_b_background() {
            if self.subagent_view_stack.is_empty() {
                return Some(InputEvent::BackgroundActiveBash);
            }
            let (root_session_id, session_id, _, _) = self.active_subagent_target()?;
            if session_id.is_empty() {
                self.toast(
                    "Subagent session unavailable",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
                return None;
            }
            return Some(InputEvent::BackgroundSubagentBash {
                root_session_id,
                session_id,
            });
        }
        if image_paste_key(&key) {
            self.begin_clipboard_image_paste();
            return None;
        }
        if ctrl_char(&key, 'q') {
            if !self.subagent_view_stack.is_empty() {
                self.toast(
                    "Only available in root session",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
                return None;
            }
            return self.submit_with_route(FollowUpBehavior::Queue);
        }
        if ctrl_char(&key, 'o') {
            return self.submit_with_route(FollowUpBehavior::Steer);
        }
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {}
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return self.submit_with_route(FollowUpBehavior::Steer);
            }
            KeyCode::Enter if self.replace_pending && !self.is_empty_subagent_composer() => {
                self.toast(
                    "session operation in progress. Wait for it to finish and try again.",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                return None;
            }
            KeyCode::Enter => return self.submit_composer_or_queue_edit(),
            KeyCode::Tab => {
                self.enter_scrollback();
                return None;
            }
            KeyCode::Up if self.input.is_empty() && !self.subagent_view_stack.is_empty() => {
                return None
            }
            KeyCode::Up if self.queue_review_available() => {
                let _ = self.overlay(OverlayCommand::Open(OverlayOpen::Queue));
                return None;
            }
            _ => {}
        }
        self.edit_composer(key);
        None
    }

    /// Editing operations that cannot submit a prompt or invoke a command.
    pub(super) fn edit_composer(&mut self, key: KeyEvent) {
        if self.apply_readline_key(&key) {
            return;
        }
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n')
            }
            KeyCode::Up => self.input_move_vertical(-1),
            KeyCode::Down => self.input_move_vertical(1),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.move_left(),
            KeyCode::Right => self.input.move_right(),
            KeyCode::Home => self.input.move_home(),
            KeyCode::End => self.input.move_end(),
            KeyCode::Char(c) if !c.is_control() && !has_edit_modifier(&key) => self.input.insert(c),
            _ => {}
        }
    }

    fn submit_with_route(&mut self, behavior: FollowUpBehavior) -> Option<InputEvent> {
        if self.editing_queue.is_none() {
            self.validate_mention_ranges()?;
        }
        if self.slash_card_open() || self.mention_card_open() {
            return None;
        }
        if !self.subagent_view_stack.is_empty() {
            return self.submit_subagent_composer();
        }
        if self.replace_pending {
            self.toast(
                "session operation in progress. Wait for it to finish and try again.",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return None;
        }
        if let Some(edit) = &self.editing_queue {
            let then = match behavior {
                FollowUpBehavior::Queue => QueueEditThen::Defer,
                FollowUpBehavior::Steer if self.transcript.running_prompt_id().is_none() => {
                    QueueEditThen::None
                }
                FollowUpBehavior::Steer => {
                    if self.queued.iter().any(|row| {
                        row.prompt_id == edit.prompt_id && row.kind == shell::QueuedKind::Skill
                    }) {
                        self.toast(
                            "Skills run as separate turns · Enter save",
                            Duration::from_secs(2),
                            ToastKind::Info,
                        );
                        return None;
                    }
                    QueueEditThen::Steer
                }
            };
            return self.finish_queue_edit(then);
        }
        if self.input.buffer().trim().is_empty() && self.input.image_spans().is_empty() {
            self.hint_pending_messages();
            return None;
        }
        Some(match behavior {
            FollowUpBehavior::Queue => InputEvent::QueueSubmit,
            FollowUpBehavior::Steer => InputEvent::SteerSubmit,
        })
    }

    pub(super) fn apply_readline_key(&mut self, key: &KeyEvent) -> bool {
        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let super_ = mods.intersects(KeyModifiers::SUPER | KeyModifiers::META);
        match key.code {
            KeyCode::Char('\u{0002}') if mods.is_empty() => self.input.move_left(),
            KeyCode::Char('\u{0006}') if mods.is_empty() => self.input.move_right(),
            KeyCode::Char('a' | 'A') if ctrl => self.input.move_home(),
            KeyCode::Char('e' | 'E') if ctrl => self.input.move_end(),
            KeyCode::Char('b' | 'B') if ctrl => self.input.move_left(),
            KeyCode::Char('f' | 'F') if ctrl => self.input.move_right(),
            KeyCode::Char('h' | 'H') if ctrl => self.input.backspace(),
            KeyCode::Char('d' | 'D') if ctrl => self.input.delete(),
            KeyCode::Char('w' | 'W') if ctrl => self.input.kill_word_backward(),
            KeyCode::Char('u' | 'U') if ctrl => self.input.kill_to_line_start(),
            KeyCode::Char('k' | 'K') if ctrl => self.input.kill_to_line_end(),
            KeyCode::Char('y' | 'Y') if ctrl => self.input.yank(),
            KeyCode::Char('b' | 'B') if alt => self.input.move_word_left(WordStyle::Small),
            KeyCode::Char('f' | 'F') if alt => self.input.move_word_right(WordStyle::Small),
            KeyCode::Char('d' | 'D') if alt || super_ => {
                self.input.delete_word_forward(WordStyle::Small);
            }
            KeyCode::Left if ctrl || alt => self.input.move_word_left(WordStyle::Small),
            KeyCode::Right if ctrl || alt => self.input.move_word_right(WordStyle::Small),
            KeyCode::Backspace if ctrl || alt => {
                self.input.delete_word_backward(WordStyle::Small);
            }
            KeyCode::Delete if ctrl => self.input.delete_word_forward(WordStyle::Small),
            KeyCode::Char('p' | 'P') if ctrl => self.input_move_vertical(-1),
            KeyCode::Char('n' | 'N') if ctrl => self.input_move_vertical(1),
            KeyCode::Char('Z') if ctrl || super_ => {
                if self.input.redo() {
                    self.note_composer_replaced();
                }
            }
            KeyCode::Char('z') if (ctrl || super_) && mods.contains(KeyModifiers::SHIFT) => {
                if self.input.redo() {
                    self.note_composer_replaced();
                }
            }
            KeyCode::Char('z') if ctrl || super_ => {
                if self.input.undo() {
                    self.note_composer_replaced();
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn input_move_vertical(&mut self, delta: i32) {
        if self.slash_card_open() {
            self.input.move_slash(delta);
        } else if self.mention_card_open() {
            self.move_mention_selection(delta);
        } else {
            let width = self.painted_column_width().saturating_sub(4).max(1);
            if !self.input.move_visual_vertical(delta, width) && self.input.history(delta) {
                self.note_composer_replaced();
            }
        }
    }

    pub(super) fn handle_scrollback_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        let in_subagent_view = !self.subagent_view_stack.is_empty();
        match key.code {
            KeyCode::Tab => {
                self.focus = Focus::Input;
                None
            }
            KeyCode::Down if !in_subagent_view => {
                self.move_selection(1);
                None
            }
            KeyCode::Up if !in_subagent_view => {
                self.move_selection(-1);
                None
            }
            KeyCode::Enter if !in_subagent_view => {
                self.toggle_selected_collapsed();
                None
            }
            KeyCode::Right if !in_subagent_view => {
                self.handle_selected_right();
                None
            }
            KeyCode::Left if !in_subagent_view => {
                self.handle_selected_left();
                None
            }
            KeyCode::Home if !in_subagent_view => {
                self.scroll_to_top();
                None
            }
            KeyCode::End if !in_subagent_view => {
                self.return_to_bottom();
                None
            }
            KeyCode::Char('[') if !in_subagent_view => {
                self.jump_user(-1);
                None
            }
            KeyCode::Char(']') if !in_subagent_view => {
                self.jump_user(1);
                None
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) =>
            {
                self.focus = Focus::Input;
                self.handle_input_key(key)
            }
            _ => None,
        }
    }
}
