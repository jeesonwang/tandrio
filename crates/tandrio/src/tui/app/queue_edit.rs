use super::*;

pub(super) struct QueueInterrupt {
    pub(super) prompt_id: String,
    pub(super) running_id: String,
    pub(super) presented_at: Option<Instant>,
}

impl TuiView {
    pub(super) fn selected_pending_message(&self) -> Option<&QueuedPromptView> {
        if !self.overlays.queue_focused() || self.modal_card_open() {
            return None;
        }
        let index = self.overlays.queue.as_ref()?.selected;
        self.queued.get(index).filter(|row| !row.leased)
    }

    pub(super) fn arm_queue_interrupt(&mut self) {
        let Some(running_id) = self.transcript.running_prompt_id() else {
            return;
        };
        let Some(row) = self.selected_pending_message() else {
            return;
        };
        if self.editing_queue.is_some() {
            self.toast(
                "Save or cancel your edit first",
                Duration::from_secs(2),
                ToastKind::Info,
            );
            return;
        }
        if self.content_cols() < 18 {
            self.toast("Resize to confirm", Duration::from_secs(2), ToastKind::Info);
            return;
        }
        self.queue_interrupt = Some(QueueInterrupt {
            prompt_id: row.prompt_id.clone(),
            running_id: running_id.to_owned(),
            presented_at: None,
        });
        self.overlays.reveal_queue();
    }

    pub(super) fn queue_interrupt_valid(&self) -> bool {
        self.queue_interrupt.as_ref().is_some_and(|pending| {
            self.transcript.running_prompt_id() == Some(pending.running_id.as_str())
                && self
                    .selected_pending_message()
                    .is_some_and(|row| row.prompt_id == pending.prompt_id)
        })
    }

    // Match the selected message and the running turn again after a successful paint.
    pub(super) fn confirm_queue_interrupt(&mut self, captured_at: Instant) -> Option<InputEvent> {
        let presented_at = self.queue_interrupt.as_ref()?.presented_at?;
        if captured_at < presented_at || !self.queue_interrupt_valid() {
            return None;
        }
        let QueueInterrupt {
            prompt_id,
            running_id,
            ..
        } = self.queue_interrupt.take()?;
        self.overlays.unfocus_queue();
        self.focus = Focus::Input;
        Some(InputEvent::QueueSendNow {
            prompt_id,
            running_id,
        })
    }

    pub(super) fn queue_edit_has_changes(&self) -> bool {
        let Some(session) = &self.editing_queue else {
            return false;
        };
        self.input.has_pending_continuation()
            || self
                .queued
                .iter()
                .find(|row| row.prompt_id == session.prompt_id)
                .is_none_or(|row| {
                    row.text != self.input.buffer() || row.image_spans != self.input.image_spans()
                })
    }

    pub(super) fn begin_queue_edit(&mut self, prompt_id: String) -> bool {
        if self.queue_edit_has_changes() {
            self.toast(
                "Save or cancel your edit first",
                Duration::from_secs(2),
                ToastKind::Info,
            );
            return false;
        }
        let Some(row) = self.queued.iter().find(|row| row.prompt_id == prompt_id) else {
            return false;
        };
        if protocol::validate_image_spans(&row.text, &row.image_spans).is_err() {
            self.toast(
                "image attachment state invalid",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return false;
        }
        let draft = ComposerDraft {
            text: row.text.clone(),
            image_spans: row.image_spans.clone(),
            image_counter: 0,
        };
        let stash = match self.editing_queue.take() {
            Some(session) => session.stash,
            None => (!self.input.is_empty()).then(|| self.input_draft()),
        };
        self.editing_queue = Some(QueueEditSession { prompt_id, stash });
        self.switch_queue_draft(&draft);
        true
    }

    // Undo entries belong to a single edit target, just like session drafts.
    fn switch_queue_draft(&mut self, draft: &ComposerDraft) {
        self.cancel_esc_arm();
        self.input
            .switch_session_draft(&draft.text, &draft.image_spans, draft.image_counter);
        self.note_composer_replaced();
        self.focus = Focus::Input;
        self.sync_mention_list();
        self.dirty = true;
    }

    pub(super) fn restore_queue_edit_stash(&mut self) {
        let Some(session) = self.editing_queue.as_mut() else {
            return;
        };
        let stash = session.stash.take().unwrap_or_default();
        self.switch_queue_draft(&stash);
    }

    pub(super) fn abort_queue_edit(&mut self) -> Option<InputEvent> {
        self.editing_queue.as_ref()?;
        self.restore_queue_edit_stash();
        self.editing_queue = None;
        Some(InputEvent::QueueAbortEdit { drain: true })
    }

    pub(super) fn finish_queue_edit(&mut self, then: QueueEditThen) -> Option<InputEvent> {
        let draft = self.input_draft();
        if shell::slash_commands::parse_interactive_subagent_close(&draft.text).is_some() {
            self.toast(
                "Close a completed subagent from the root composer with Enter",
                Duration::from_secs(2),
                ToastKind::Info,
            );
            return None;
        }
        // Queue edits save the literal draft, including any trailing backslash.
        if super::super::input_box::invalid_mention_ranges(&draft.text, &draft.image_spans) {
            self.invalid_range_notice();
            return None;
        }
        if draft.text.trim().is_empty() {
            return None;
        }
        if protocol::validate_image_spans(&draft.text, &draft.image_spans).is_err() {
            self.toast(
                "image attachment state invalid",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return None;
        }
        self.restore_queue_edit_stash();
        let session = self.editing_queue.take()?;
        Some(InputEvent::QueueEdit {
            prompt_id: session.prompt_id,
            text: draft.text,
            image_spans: draft.image_spans,
            then,
        })
    }

    pub(super) fn hint_pending_messages(&mut self) {
        if self.transcript.running_prompt_id().is_some()
            && !self.queued.is_empty()
            && !self.input.has_pending_continuation()
        {
            self.toast(
                "Task continues · ↑ Review messages",
                Duration::from_secs(2),
                ToastKind::Info,
            );
        }
    }

    pub(super) fn submit_composer_or_queue_edit(&mut self) -> Option<InputEvent> {
        if self.editing_queue.is_some() {
            return self.finish_queue_edit(QueueEditThen::None);
        }
        self.composer_submit_event()
    }

    pub(super) fn composer_submit_event(&mut self) -> Option<InputEvent> {
        self.validate_mention_ranges()?;
        if !self.subagent_view_stack.is_empty() {
            return self.submit_subagent_composer();
        }
        if matches!(
            self.root_history_notice(),
            Some(crate::ui::HistoryNotice::Refreshing)
        ) {
            return None;
        }
        if self.input.buffer().trim().is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
        {
            self.hint_pending_messages();
            return None;
        }
        let submission = self.input.take_submission();
        self.note_composer_replaced();
        self.sync_active_draft_version();
        let submission = submission?;
        if submission.text.trim().is_empty() && submission.image_spans.is_empty() {
            return None;
        }
        if let Some(close) =
            shell::slash_commands::parse_interactive_subagent_close(&submission.text)
        {
            let message = match close {
                Ok(session_id)
                    if submission.image_spans.is_empty() && !self.root_session_id.is_empty() =>
                {
                    return Some(InputEvent::CloseCompletedSubagent {
                        root_session_id: self.root_session_id.clone(),
                        session_id: session_id.to_owned(),
                    });
                }
                Ok(_) => "Use the active root composer without attachments",
                Err(usage) => usage,
            };
            self.toast(message, Duration::from_secs(3), ToastKind::Danger);
            return None;
        }
        if is_new_command(&submission.text) {
            self.restore_queue_edit_stash();
            self.editing_queue = None;
        }
        if submission.image_spans.is_empty() {
            Some(InputEvent::Line(submission.text))
        } else {
            Some(InputEvent::ComposerSubmit(submission))
        }
    }
}
