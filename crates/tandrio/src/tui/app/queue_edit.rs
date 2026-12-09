use super::*;

impl TuiView {
    pub(super) fn begin_queue_edit(&mut self, prompt_id: String) -> bool {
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
        let stash = if let Some(session) = self.editing_queue.as_ref() {
            session.stash.clone()
        } else if self.input.is_empty() {
            None
        } else {
            Some(self.input_draft())
        };
        self.set_input_draft(&draft);
        self.editing_queue = Some(QueueEditSession { prompt_id, stash });
        true
    }

    pub(super) fn restore_queue_edit_stash(&mut self) {
        let Some(stash) = self
            .editing_queue
            .as_ref()
            .map(|session| session.stash.clone())
        else {
            return;
        };
        match stash {
            Some(draft) => self.set_input_draft(&draft),
            None => self.clear_input(),
        }
        self.cancel_esc_arm();
    }

    pub(super) fn abort_queue_edit(&mut self) -> Option<InputEvent> {
        self.editing_queue.as_ref()?;
        self.restore_queue_edit_stash();
        self.editing_queue = None;
        Some(InputEvent::QueueAbortEdit { drain: true })
    }

    pub(super) fn finish_queue_edit(&mut self, then: QueueEditThen) -> Option<InputEvent> {
        let draft = self.input_draft();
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

    pub(super) fn running_queue_head(&self) -> Option<String> {
        if self.transcript.running_prompt_id().is_none() || self.queued.is_empty() {
            return None;
        }
        Some(self.queued[0].prompt_id.clone())
    }

    pub(super) fn submit_composer_or_queue_edit(&mut self) -> Option<InputEvent> {
        if self.editing_queue.is_some() && !self.slash_card_open() && !self.mention_card_open() {
            return self.finish_queue_edit(QueueEditThen::None);
        }
        self.composer_submit_event()
    }

    pub(super) fn composer_submit_event(&mut self) -> Option<InputEvent> {
        if !self.subagent_view_stack.is_empty() {
            return self.submit_subagent_composer();
        }
        let head =
            if self.editing_queue.is_none() && !self.slash_card_open() && !self.mention_card_open()
            {
                self.running_queue_head()
            } else {
                None
            };
        let submission = self.input.take_submission();
        self.note_composer_replaced();
        self.sync_active_draft_version();
        let submission = submission?;
        if submission.text.trim().is_empty() && submission.image_spans.is_empty() {
            return head.map(InputEvent::QueueSendNow);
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
