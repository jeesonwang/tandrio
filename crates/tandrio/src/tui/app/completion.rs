use super::*;

fn normalize_recent_session_path(cwd: &Path, raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let candidate = Path::new(raw);
    let has_cwd = !cwd.as_os_str().is_empty();
    let rel = if candidate.is_absolute() {
        if !has_cwd {
            return None;
        }
        let norm_cwd = protocol::workspace::normalize_lexically(cwd);
        let norm_candidate = protocol::workspace::normalize_lexically(candidate);
        if let Ok(rel) = norm_candidate.strip_prefix(&norm_cwd) {
            rel.to_path_buf()
        } else {
            let canon_cwd = cwd.canonicalize().ok()?;
            let canon_candidate = candidate.canonicalize().ok()?;
            canon_candidate.strip_prefix(&canon_cwd).ok()?.to_path_buf()
        }
    } else if has_cwd {
        let norm_cwd = protocol::workspace::normalize_lexically(cwd);
        let joined = protocol::workspace::normalize_lexically(&norm_cwd.join(candidate));
        joined.strip_prefix(&norm_cwd).ok()?.to_path_buf()
    } else {
        let mut out = PathBuf::new();
        for comp in candidate.components() {
            match comp {
                std::path::Component::Normal(seg) => out.push(seg),
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        out
    };
    super::super::file_mentions::relative_posix(Path::new(""), &rel)
}

impl TuiView {
    pub(super) fn slash_card_open(&self) -> bool {
        self.permission.is_none()
            && self.overlays.session_confirm.is_none()
            && self.overlays.resume.is_none()
            && self.overlays.prompt_history.is_none()
            && self.overlays.rewind.is_none()
            && self.overlays.help.is_none()
            && self.overlays.settings.is_none()
            && self.overlays.mcps.is_none()
            && self.overlays.skills.is_none()
            && self.overlays.copy.is_none()
            && self.overlays.detail_list.is_none()
            && self.overlays.subagents.is_none()
            && self.overlays.agents.is_none()
            && self.overlays.model.is_none()
            && self.overlays.effort.is_none()
            && self.overlays.permissions.is_none()
            && self.overlays.fork.is_none()
            && self.overlays.rename.is_none()
            && self.overlays.changes.is_none()
            && !self.overlays.queue_focused()
            && self.input.overlay_open()
    }

    pub(super) fn mention_card_open(&self) -> bool {
        !self.modal_overlay_open() && !self.slash_card_open() && self.input.mention_open()
    }

    pub(super) fn active_composer_target(&self) -> ComposerTarget {
        match self.active_subagent_view() {
            Some(view) => ComposerTarget::Subagent(view.agent_path.clone()),
            None => ComposerTarget::Root,
        }
    }

    fn effective_mention_cwd(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(dir) = &self.mention_stub_dir {
            return dir.path().to_path_buf();
        }
        self.active_composer_cwd()
    }

    pub(super) fn reset_mention_query_state(&mut self) {
        let had_state = self.mention_active_query.is_some()
            || self.mention_walk_scope.is_some()
            || self.mention_searching
            || !self.mention_hits.is_empty()
            || self.mention_selected_path.is_some();
        if had_state {
            self.mention_engine.invalidate_query();
            self.dirty = true;
        }
        self.mention_active_query = None;
        self.mention_walk_scope = None;
        self.mention_walk_generation = 0;
        self.mention_hits.clear();
        self.mention_searching = false;
        self.mention_selected_path = None;
    }

    pub(super) fn record_recent_session_file(&mut self, raw_path: &str) {
        if let Some(rel) = normalize_recent_session_path(&self.cwd, raw_path) {
            self.recent_session_files.insert(rel);
        }
    }

    pub(super) fn record_recent_display(&mut self, display: &tools::ToolDisplayData) {
        match display {
            tools::ToolDisplayData::Read(read) => self.record_recent_session_file(&read.path),
            tools::ToolDisplayData::Edit(edit) => self.record_recent_session_file(&edit.path),
            _ => {}
        }
    }

    pub(super) fn sync_mention_list(&mut self) {
        let completion_open = self.slash_card_open() || self.mention_card_open();
        if completion_open && !self.rail_completion_open {
            self.invalidate_rail_frame();
        }
        self.rail_completion_open = completion_open;
        if !self.mention_card_open() {
            self.reset_mention_query_state();
            return;
        }

        let cwd = self.effective_mention_cwd();
        let target = self.active_composer_target();
        let Some(token_span) = self.input.mention_token() else {
            self.reset_mention_query_state();
            return;
        };
        let raw_needle = self.input.buffer()[token_span.0..token_span.1].to_string();

        if cwd.as_os_str().is_empty() {
            self.reset_mention_query_state();
            self.input.reset_mention_index();
            return;
        }

        let scope = parse_mention_scope(&cwd, &raw_needle);
        let next_walk_scope = (cwd.clone(), scope.dir_prefix.clone(), target.clone());
        if !scope.escaped_workspace && self.mention_walk_scope.as_ref() != Some(&next_walk_scope) {
            self.mention_walk_generation = self
                .mention_engine
                .begin_popup_walk(cwd.clone(), scope.dir_prefix.clone());
            self.mention_walk_scope = Some(next_walk_scope);
        }

        let next_query = (cwd.clone(), target.clone(), token_span, raw_needle.clone());
        if self.mention_active_query.as_ref() != Some(&next_query) {
            self.mention_active_query = Some(next_query);
            self.mention_query_id = self.mention_query_id.wrapping_add(1).max(1);
            self.mention_selected_path = None;
            self.input.reset_mention_index();
            self.mention_hits.clear();
            self.mention_searching = true;
            self.dirty = true;

            let recent_files = if cwd == self.cwd {
                self.recent_session_files.clone()
            } else {
                HashSet::new()
            };
            let query = MentionQuery {
                query_id: self.mention_query_id,
                walk_generation: self.mention_walk_generation,
                workspace_root: cwd,
                target,
                needle: raw_needle,
                retained_path: None,
                recent_files,
            };
            if let Some(cached_hits) = self.mention_engine.submit_query(query) {
                self.mention_hits = cached_hits;
                self.mention_selected_path = self.mention_hits.first().map(|hit| hit.path.clone());
                self.mention_engine
                    .set_retained_path(self.mention_query_id, self.mention_selected_path.clone());
            }
        }

        self.poll_mention_updates();
    }

    pub(in crate::tui) fn poll_mention_updates(&mut self) -> bool {
        #[cfg(test)]
        if self.mention_auto_drain_for_test && self.mention_engine.has_in_flight() {
            self.mention_engine.drain_for_test(Duration::from_secs(5));
        }

        let updates = self.mention_engine.poll_updates();
        if updates.is_empty() {
            return false;
        }

        let active_cwd = self.effective_mention_cwd();
        let active_target = self.active_composer_target();
        let mut changed = false;

        for update in updates {
            if update.query_id != self.mention_query_id
                || update.workspace_root != active_cwd
                || update.target != active_target
            {
                continue;
            }
            if !self.mention_card_open() {
                continue;
            }

            if update.preserved_cache_fallback && !self.mention_hits.is_empty() {
                self.mention_searching = false;
                changed = true;
                continue;
            }

            self.mention_hits = update.hits;
            self.mention_searching = matches!(update.phase, MentionSearchPhase::Searching);

            let n = self.mention_hits.len();
            if n == 0 {
                self.input.reset_mention_index();
                if matches!(update.phase, MentionSearchPhase::Finished) {
                    self.mention_selected_path = None;
                }
            } else {
                let matched_idx = self
                    .mention_selected_path
                    .as_deref()
                    .and_then(|selected| self.mention_hits.iter().position(|h| h.path == selected));
                let target_idx = matched_idx.unwrap_or(0);
                self.input.select_mention(target_idx, n);
                let next_selected = self.mention_hits.get(target_idx).map(|h| h.path.clone());
                if matched_idx.is_none() {
                    self.mention_selected_path = next_selected;
                    self.mention_engine.set_retained_path(
                        self.mention_query_id,
                        self.mention_selected_path.clone(),
                    );
                }
            }
            changed = true;
        }

        if changed {
            self.dirty = true;
        }
        changed
    }

    pub(super) fn complete_selected_mention(&mut self) {
        self.sync_mention_list();
        if self.mention_hits.is_empty() {
            if self.input.has_invalid_mention_range() {
                self.invalid_range_notice();
            }
            return;
        }
        let idx = self.input.mention_index(self.mention_hits.len());
        if let Some(hit) = self.mention_hits.get(idx) {
            let path = hit.path.clone();
            self.accept_mention(&path);
        }
        self.sync_mention_list();
    }

    pub(super) fn complete_clicked_mention(&mut self, idx: usize) {
        let n = self.mention_hits.len();
        if idx >= n {
            return;
        }
        self.input.select_mention(idx, n);
        let path = self.mention_hits[idx].path.clone();
        self.mention_selected_path = Some(path.clone());
        self.mention_engine
            .set_retained_path(self.mention_query_id, self.mention_selected_path.clone());
        self.accept_mention(&path);
        self.sync_mention_list();
        self.dirty = true;
    }

    fn accept_mention(&mut self, path: &str) {
        if !self.input.complete_mention(path) {
            self.invalid_range_notice();
        }
    }

    pub(super) fn invalid_range_notice(&mut self) {
        self.show_toast(
            "Invalid line range · use :3 or :3-8",
            Duration::from_secs(3),
            ToastKind::Info,
        );
    }

    pub(super) fn validate_mention_ranges(&mut self) -> Option<()> {
        if self.input.has_invalid_mention_range() {
            self.invalid_range_notice();
            return None;
        }
        Some(())
    }

    pub(super) fn move_mention_selection(&mut self, delta: i32) {
        self.sync_mention_list();
        let n = self.mention_hits.len();
        self.input.move_mention(delta, n);
        if n > 0 {
            let idx = self.input.mention_index(n);
            self.mention_selected_path = self.mention_hits.get(idx).map(|hit| hit.path.clone());
            self.mention_engine
                .set_retained_path(self.mention_query_id, self.mention_selected_path.clone());
            self.dirty = true;
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn install_mention_worker_hooks(&mut self, hooks: MentionWorkerHooks) {
        self.mention_engine = MentionSearchEngine::with_hooks(hooks);
        self.mention_auto_drain_for_test = false;
        self.mention_stub_dir = None;
        self.reset_mention_query_state();
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_mention_auto_drain_for_test(&mut self, enabled: bool) {
        self.mention_auto_drain_for_test = enabled;
    }

    #[cfg(test)]
    pub(in crate::tui) fn drain_mention_updates_for_test(&mut self, timeout: Duration) {
        self.mention_engine.drain_for_test(timeout);
        self.poll_mention_updates();
    }

    #[cfg(test)]
    pub(super) fn stub_mention_listing(&mut self, files: Vec<String>, _truncated: bool) {
        let stub_dir = tempfile::tempdir().expect("create stub mention tempdir");
        let mut created_parents = HashSet::new();
        for file in &files {
            if let Some(parent) = Path::new(file).parent() {
                if !parent.as_os_str().is_empty()
                    && parent
                        .components()
                        .all(|comp| matches!(comp, std::path::Component::Normal(_)))
                    && created_parents.insert(parent.to_path_buf())
                {
                    let _ = std::fs::create_dir_all(stub_dir.path().join(parent));
                }
            }
        }
        let stub_files = Arc::new(files);
        let deep_files = Arc::clone(&stub_files);
        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |workspace_root, dir_path, sink| {
                let rel_prefix = dir_path
                    .strip_prefix(workspace_root)
                    .ok()
                    .and_then(|p| super::super::file_mentions::relative_posix(Path::new(""), p));
                for path in deep_files.iter() {
                    if let Some(prefix) = &rel_prefix {
                        let matches_prefix = path
                            .strip_prefix(prefix.as_str())
                            .is_some_and(|rest| rest.starts_with('/'));
                        if !matches_prefix {
                            continue;
                        }
                    }
                    if !sink(path.clone()) {
                        return false;
                    }
                }
                true
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        };
        self.mention_engine = MentionSearchEngine::with_hooks(hooks);
        self.mention_auto_drain_for_test = true;
        self.mention_stub_dir = Some(Arc::new(stub_dir));
        self.reset_mention_query_state();
    }
}
