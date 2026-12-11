use super::*;

impl TuiView {
    pub(super) fn slash_card_open(&self) -> bool {
        self.permission.is_none()
            && self.overlays.delete.is_none()
            && self.overlays.resume.is_none()
            && self.overlays.prompt_history.is_none()
            && self.overlays.rewind.is_none()
            && self.overlays.help.is_none()
            && self.overlays.settings.is_none()
            && self.overlays.mcps.is_none()
            && self.overlays.skills.is_none()
            && self.overlays.copy.is_none()
            && self.overlays.status.is_none()
            && self.overlays.subagents.is_none()
            && self.overlays.agents.is_none()
            && self.overlays.model.is_none()
            && self.overlays.effort.is_none()
            && self.overlays.fork.is_none()
            && self.overlays.rename.is_none()
            && self.overlays.changes.is_none()
            && !self.overlays.queue_focused()
            && self.input.overlay_open()
    }

    pub(super) fn mention_card_open(&self) -> bool {
        !self.modal_overlay_open() && !self.slash_card_open() && self.input.mention_open()
    }

    pub(super) fn list_files_for_mention(&self) -> (Vec<String>, bool) {
        #[cfg(test)]
        if let Some(stub) = &self.mention_list_stub {
            return stub.clone();
        }
        let cwd = self.active_composer_cwd();
        if cwd.as_os_str().is_empty() {
            return (Vec::new(), false);
        }
        list_mention_files(&cwd)
    }

    pub(super) fn sync_mention_list(&mut self) {
        let completion_open = self.slash_card_open() || self.mention_card_open();
        if completion_open && !self.rail_completion_open {
            self.invalidate_rail_frame();
        }
        self.rail_completion_open = completion_open;
        if !self.mention_card_open() {
            self.mention_list = None;
            self.mention_truncation_toasted = false;
            return;
        }
        if self.mention_list.is_some() {
            return;
        }
        self.input.reset_mention_index();
        let (files, truncated) = self.list_files_for_mention();
        if truncated && !self.mention_truncation_toasted {
            self.toast(
                "file list truncated",
                Duration::from_secs(2),
                ToastKind::Info,
            );
            self.mention_truncation_toasted = true;
        }
        self.mention_list = Some(files);
    }

    pub(super) fn mention_needle(&self) -> &str {
        self.input
            .mention_token()
            .map(|(start, end)| &self.input.buffer()[start..end])
            .unwrap_or("")
    }

    pub(super) fn filtered_mentions(&self) -> Vec<&str> {
        filter_mention_files(
            self.mention_list.as_deref().unwrap_or(&[]),
            self.mention_needle(),
        )
    }

    pub(super) fn ranked_mentions(&self) -> Vec<MentionHit<'_>> {
        rank_mention_files(
            self.mention_list.as_deref().unwrap_or(&[]),
            self.mention_needle(),
        )
    }

    pub(super) fn complete_selected_mention(&mut self) {
        self.sync_mention_list();
        let hits: Vec<String> = self
            .filtered_mentions()
            .into_iter()
            .map(str::to_string)
            .collect();
        if hits.is_empty() {
            return;
        }
        let idx = self.input.mention_index(hits.len());
        if let Some(path) = hits.get(idx) {
            self.input.complete_mention(path);
        }
        self.sync_mention_list();
    }

    pub(super) fn move_mention_selection(&mut self, delta: i32) {
        self.sync_mention_list();
        let n = self.filtered_mentions().len();
        self.input.move_mention(delta, n);
    }

    #[cfg(test)]
    pub(super) fn stub_mention_listing(&mut self, files: Vec<String>, truncated: bool) {
        self.mention_list_stub = Some((files, truncated));
    }
}
