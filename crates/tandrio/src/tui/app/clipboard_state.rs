use super::*;

impl TuiView {
    pub(crate) fn spawn_copy(&mut self, kind: CopyKind, text: String) {
        // A slow double-click copy must not overwrite the subsequent triple
        // click. Keep just the newest request while the clipboard is busy.
        if self.copy_in_flight > 0 {
            self.pending_copy = Some((kind, text));
            return;
        }
        self.copy_in_flight = 1;
        clipboard::spawn_copy(
            Arc::clone(&self.clipboard),
            kind,
            text,
            self.copy_tx.clone(),
        );
    }

    pub(super) fn drain_paste_results(&mut self) {
        while let Ok(result) = self.paste_rx.try_recv() {
            self.paste_in_flight = self.paste_in_flight.saturating_sub(1);
            if result.session_id != self.paste_session_id
                || result.generation != self.composer_generation
            {
                continue;
            }
            match result.outcome {
                Ok(path) => {
                    let _ = self
                        .input
                        .insert_image(protocol::ImageRef::path(path.display().to_string()));
                    self.sync_active_draft_version();
                    self.dirty = true;
                }
                Err(message) => {
                    self.toast(&message, Duration::from_secs(2), ToastKind::Danger);
                }
            }
        }
    }

    pub(super) fn drain_copy_results(&mut self) {
        while let Ok(result) = self.copy_rx.try_recv() {
            self.copy_in_flight = self.copy_in_flight.saturating_sub(1);
            if let Some((kind, text)) = self.pending_copy.take() {
                self.spawn_copy(kind, text);
                continue;
            }
            match result.result {
                Ok(()) => {
                    let text = match result.kind {
                        CopyKind::Selection => "Copied selection",
                        CopyKind::AssistantReply => "Copied assistant reply",
                    };
                    self.toast(text, Duration::from_millis(1500), ToastKind::Info);
                }
                Err(ClipboardError::Unavailable) => {
                    self.toast(
                        "Clipboard unavailable",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                }
                Err(ClipboardError::Timeout) => {
                    self.toast(
                        "Clipboard timeout",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                }
                Err(
                    ClipboardError::NoImage
                    | ClipboardError::Unsupported
                    | ClipboardError::TooLarge,
                ) => {}
            }
        }
    }
}
