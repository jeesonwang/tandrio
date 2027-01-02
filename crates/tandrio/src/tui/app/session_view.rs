use super::*;

fn changes_paint_key(
    snapshot: &tools::TurnDiffSnapshot,
) -> (
    tools::ChangesAvailability,
    bool,
    usize,
    Option<(usize, usize)>,
) {
    (
        snapshot.availability,
        snapshot.turn_id.is_some(),
        snapshot.files.len(),
        snapshot.totals(),
    )
}

impl TuiView {
    pub(crate) fn bind_changes(&mut self, session_id: &str) {
        self.changes_generation = self.changes_generation.saturating_add(1);
        self.bound_changes_session = session_id.to_string();
        self.active_parent_turn_id = None;
        self.bound_changes_parent_name = None;
        self.changes = tools::TurnDiffSnapshot {
            parent_session_id: session_id.to_string(),
            turn_id: None,
            revision: 0,
            availability: tools::ChangesAvailability::Loading,
            files: Vec::new(),
        };
        self.dirty = true;
    }

    pub(crate) fn changes_loading_for_new_turn(&self) -> bool {
        self.active_parent_turn_id
            .as_deref()
            .is_some_and(|id| self.changes.turn_id.as_deref() != Some(id))
    }

    pub(crate) fn changes_turn_scope(&self) -> ChangesTurnScope {
        if self.active_parent_turn_id.is_some() {
            ChangesTurnScope::CurrentTurn
        } else if self.changes.turn_id.is_some() {
            ChangesTurnScope::LastCompletedTurn
        } else {
            ChangesTurnScope::None
        }
    }

    pub(super) fn changes_viewport(
        &mut self,
    ) -> Option<(&mut changes_overlay::ChangesState, usize, usize)> {
        let show_paths = self.overlays.changes.as_ref()?.show_paths;
        let area = self.overlay_area_for(self.geometry.rail_area);
        let ctx = changes_overlay::ChangesRenderContext {
            snapshot: &self.changes,
            loading_new_turn: self.changes_loading_for_new_turn(),
            turn_scope: self.changes_turn_scope(),
            parent_session_id: &self.bound_changes_session,
            parent_session_name: self.bound_changes_parent_name.as_deref(),
            in_subagent: !self.subagent_view_stack.is_empty(),
        };
        let (visible_rows, total_rows) =
            changes_overlay::viewport_metrics(show_paths, self.theme, area, &ctx);
        Some((self.overlays.changes.as_mut()?, visible_rows, total_rows))
    }

    #[cfg(test)]
    pub(crate) fn permission_mode_flags(&self) -> (bool, bool, bool) {
        (self.bypass, self.accept_edits, self.auto_approve)
    }

    #[cfg(test)]
    pub(crate) fn has_waiting_for_execution_call(&self, call_id: &str) -> bool {
        self.waiting_for_execution_calls
            .iter()
            .any(|id| id == call_id)
    }

    fn apply_displayed_permission_flags(&mut self, flags: (bool, bool, bool)) {
        if (self.bypass, self.accept_edits, self.auto_approve) != flags {
            self.bypass = flags.0;
            self.accept_edits = flags.1;
            self.auto_approve = flags.2;
            self.dirty = true;
        }
    }

    pub(super) fn note_effective_permission_mode(
        &mut self,
        executor_session_id: &str,
        workspace: &Option<protocol::WorkspaceIdentity>,
        effective_mode: shell::PermissionMode,
        is_child: bool,
    ) {
        if !is_child
            && !self.permission_root_session_id.is_empty()
            && executor_session_id != self.permission_root_session_id
        {
            return;
        }
        if let Some(bound) = self.permission_session_bindings.get(executor_session_id) {
            if bound != workspace {
                return;
            }
        } else {
            self.permission_session_bindings
                .insert(executor_session_id.to_string(), workspace.clone());
        }
        self.permission_session_effective_modes.insert(
            executor_session_id.to_string(),
            PermissionModeBindingEntry {
                workspace: workspace.clone(),
                flags: effective_mode.flags(),
            },
        );
        self.sync_active_permission_mode();
    }

    fn apply_recorded_permission_mode_for(&mut self, session_id: &str) -> bool {
        let Some(entry) = self
            .permission_session_effective_modes
            .get(session_id)
            .cloned()
        else {
            return false;
        };
        if self
            .permission_session_bindings
            .get(session_id)
            .is_none_or(|bound| bound == &entry.workspace)
        {
            self.apply_displayed_permission_flags(entry.flags);
        }
        true
    }

    pub(super) fn sync_active_permission_mode(&mut self) {
        if let Some(child) = self.active_subagent_view() {
            let child_sid = child.session_id.clone();
            if !child_sid.is_empty() && self.apply_recorded_permission_mode_for(&child_sid) {
                return;
            }
            if !self.permission_root_session_id.is_empty() {
                self.apply_displayed_permission_flags((false, false, false));
            }
            return;
        }
        if !self.permission_root_session_id.is_empty() {
            let root_sid = self.permission_root_session_id.clone();
            self.apply_recorded_permission_mode_for(&root_sid);
        }
    }

    #[cfg(test)]
    pub(crate) fn changes_generation(&self) -> u64 {
        self.changes_generation
    }

    pub(crate) fn set_changes(&mut self, snapshot: &tools::TurnDiffSnapshot) {
        if !crate::tui::changes_snapshot_applies(
            &self.bound_changes_session,
            self.changes_generation,
            self.changes_generation,
            snapshot,
        ) {
            return;
        }
        if snapshot.revision < self.changes.revision {
            return;
        }
        if snapshot == &self.changes {
            return;
        }
        let paint_changed = changes_paint_key(&self.changes) != changes_paint_key(snapshot)
            || self.overlays.changes.is_some();
        self.changes = snapshot.clone();
        for file in &snapshot.files {
            self.record_recent_session_file(&file.path);
        }
        if paint_changed {
            self.dirty = true;
        }
    }

    pub(crate) fn set_branch_segment(&mut self, segment: Option<BranchSegment>) {
        self.branch_segment = segment;
        self.dirty = true;
    }

    pub(super) fn poll_branch(&mut self, now: Instant) {
        let before = self.branch_cache.shown().cloned();
        let after = self.branch_cache.poll(now).cloned();
        if before != after {
            self.set_branch_segment(after);
        }
    }

    #[cfg(test)]
    pub(crate) fn branch_refresh_requested(&self) -> bool {
        self.branch_cache.refresh_requested()
    }

    pub(crate) fn set_subagents(&mut self, rows: &[tools::AgentSnapshot]) {
        self.subagents = rows
            .iter()
            .filter(|row| row.canonical_path != "/root")
            .cloned()
            .collect();
        subagents_overlay::sort_snapshots_owned(&mut self.subagents);
        self.child_tasks.retain(|(owner, _)| {
            self.subagents
                .iter()
                .any(|row| row.resident && row.session_id == *owner)
        });
        self.transcript.sync_subagent_rows(&self.subagents);
        for view in &mut self.subagent_view_stack {
            view.transcript.sync_subagent_rows(&self.subagents);
        }
        self.backfill_subagent_session_ids();
        self.reconcile_subagent_mirrors();
        self.recheck_approval_entry();
        self.subagent_cancelling.retain(|id| {
            let Some(row) = self.subagents.iter().find(|row| {
                row.status == tools::AgentStatus::Running
                    && (row.session_id == *id || row.canonical_path == *id)
            }) else {
                return false;
            };
            self.subagent_cancelling_turns
                .get(id)
                .is_none_or(|turn| *turn == row.active_turn_id)
        });
        self.subagent_cancelling_turns.retain(|id, turn| {
            self.subagents.iter().any(|row| {
                row.status == tools::AgentStatus::Running
                    && (row.session_id == *id || row.canonical_path == *id)
                    && *turn == row.active_turn_id
            })
        });
        self.sync_subagents_overlay();
        self.dirty = true;
    }

    pub(crate) fn sync_subagents_overlay(&mut self) {
        let Some(state) = self.overlays.subagents.as_mut() else {
            return;
        };
        let _ = state.sync_snapshots(&self.subagents);
    }

    #[cfg(test)]
    pub(crate) fn subagent_rows(&self) -> &[tools::AgentSnapshot] {
        &self.subagents
    }

    #[cfg(test)]
    pub(crate) fn subagent_open_request(&self) -> Option<&str> {
        self.subagent_open_request.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn subagent_row_status_label(&self, agent_path: &str) -> Option<&'static str> {
        self.transcript
            .subagent_status(agent_path)
            .map(|(status, waiting)| crate::tui::render::subagent_status_word(status, waiting))
    }

    pub(super) fn record_selected_subagent_open(&mut self) {
        if self.overlays.subagents.is_none() {
            return;
        }
        self.sync_subagents_overlay();
        let (chosen, hint) = {
            let Some(state) = self.overlays.subagents.as_mut() else {
                return;
            };
            (state.activate_selected(&self.subagents), state.hint.clone())
        };
        let Some(snap) = chosen else {
            if let Some(hint) = hint {
                self.toast(&hint, Duration::from_secs(2), ToastKind::Info);
            }
            self.dirty = true;
            return;
        };
        self.overlays.last_opened_subagent_session_id = Some(if !snap.session_id.is_empty() {
            snap.session_id.clone()
        } else {
            snap.canonical_path.clone()
        });
        self.overlays.subagents = None;
        self.subagent_open_from_list = true;
        self.subagent_open_request = Some(snap.canonical_path);
        self.dirty = true;
    }

    fn rail_animation_active(&self) -> bool {
        self.rail_frame_valid && !self.modal_card_open() && !self.rail_running_cells.is_empty()
    }

    fn rail_elapsed_active(&self) -> bool {
        self.rail_frame_valid && !self.modal_card_open() && self.rail_has_elapsed_rows
    }

    fn dismiss_overlays_for_permission(&mut self) {
        self.invalidate_rail_frame();
        self.overlays.help = None;
        self.overlays.prompt_history = None;
        self.overlays.settings = None;
        self.overlays.copy = None;
        self.overlays.detail_list = None;
        self.overlays.subagents = None;
        self.overlays.close(OverlayKind::Agents);
        self.overlays.close(OverlayKind::Changes);
        self.overlays.model = None;
        self.overlays.effort = None;
        self.overlays.permissions = None;
        self.overlays.fork = None;
        self.overlays.rename = None;
        self.overlays.yield_queue();
    }
}

fn upsert_subagent(rows: &mut Vec<tools::AgentSnapshot>, snapshot: tools::AgentSnapshot) {
    if snapshot.canonical_path == "/root" {
        return;
    }
    if let Some(slot) = rows
        .iter_mut()
        .find(|row| row.canonical_path == snapshot.canonical_path)
    {
        *slot = snapshot;
    } else {
        rows.push(snapshot);
    }
    subagents_overlay::sort_snapshots_owned(rows);
}

impl SessionView for TuiView {
    fn echo_user(&mut self, text: &str) {
        self.return_to_bottom();
        self.transcript.echo_user(text, Local::now());
        self.dirty = true;
    }

    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        self.return_to_bottom();
        self.transcript
            .echo_skill_user(prompt_id, name, original_input, Local::now());
        self.dirty = true;
    }

    fn begin_turn(&mut self) {
        let now = Instant::now();
        self.transcript.begin_turn(now);
        self.turn_status.begin_turn(now);
        self.dirty = true;
    }

    fn apply_event(&mut self, event: &SessionEvent) {
        // The wrapper is the child stream. Keep it off the parent transcript.
        if let SessionEvent::SubagentTranscript {
            correlation, event, ..
        } = event
        {
            self.note_subagent_transcript(correlation, event);
            return;
        }
        if let SessionEvent::EffectivePermissionModeChanged {
            executor_session_id,
            workspace,
            effective_mode,
            ..
        } = event
        {
            self.note_effective_permission_mode(
                executor_session_id,
                workspace,
                *effective_mode,
                false,
            );
            return;
        }
        if let SessionEvent::Notice { text } = event {
            self.toast(text, Duration::from_secs(2), ToastKind::Info);
            return;
        }
        if matches!(
            event,
            SessionEvent::TurnEnded { .. }
                | SessionEvent::PromptStarted { .. }
                | SessionEvent::BackgroundWakeStarted { .. }
                | SessionEvent::Error { .. }
        ) {
            self.queue_interrupt = None;
        }
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            self.branch_cache.request_refresh();
        }
        match event {
            SessionEvent::PromptStarted { prompt_id, .. } => {
                self.active_parent_turn_id = Some(prompt_id.clone());
            }
            SessionEvent::BackgroundWakeStarted { turn_id, .. } => {
                self.active_parent_turn_id = Some(turn_id.clone());
            }
            SessionEvent::TurnEnded { .. } | SessionEvent::Error { .. } => {
                self.active_parent_turn_id = None;
            }
            _ => {}
        }
        if let SessionEvent::TodosUpdated {
            items, generation, ..
        } = event
        {
            if *generation > self.todo_generation {
                self.todo_generation = *generation;
                self.todos = items.clone();
                self.todo_scroll_manual = false;
                self.todo_scroll = clamp_todo_scroll(self.todos.len(), self.todo_scroll);
            }
        }
        if let SessionEvent::SubagentUpdated { snapshot } = event {
            if snapshot.canonical_path != "/root" {
                upsert_subagent(&mut self.subagents, snapshot.clone());
                self.backfill_subagent_session_ids();
                self.note_subagent_unloaded(snapshot);
                self.recheck_approval_entry();
                self.clear_subagent_cancelling_for_snapshot(snapshot);
                let now_local = Local::now();
                let now_instant = Instant::now();
                for view in &mut self.subagent_view_stack {
                    view.transcript.apply_event(event, now_local, now_instant);
                }
                self.sync_subagents_overlay();
                self.dirty = true;
            }
        }
        #[cfg(test)]
        if let SessionEvent::ToolPhaseChanged {
            call_id,
            phase: protocol::InvocationPhase::WaitingForExecution,
        } = event
        {
            self.waiting_for_execution_calls.push(call_id.clone());
        }
        let now = Instant::now();
        let child_permission = self
            .permission
            .as_ref()
            .is_some_and(|card| card.source_agent_id.is_some());
        if matches!(
            event,
            SessionEvent::Error { .. } | SessionEvent::TurnEnded { .. }
        ) && self.permission.is_some()
            && !child_permission
        {
            permission_overlay::clear_state(self);
            self.transcript.cancel_pending_permission();
        }
        self.turn_status.apply_event(event, now);
        if let SessionEvent::ToolFinished {
            outcome,
            display: Some(display),
            ..
        } = event
        {
            if *outcome == protocol::InvocationOutcome::Succeeded {
                self.record_recent_display(display);
            }
        }
        if let SessionEvent::Usage {
            used_tokens,
            used_known,
            ..
        } = event
        {
            self.used_tokens = used_known.then_some(*used_tokens);
        }
        self.transcript
            .apply_event(event, Local::now(), Instant::now());
        self.note_new_output();
        self.dirty = true;
    }

    fn system(&mut self, text: &str, kind: SystemKind) {
        self.transcript.system(text, kind);
        self.note_new_output();
        self.dirty = true;
    }

    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        match ask {
            Some((name, summary)) => {
                self.install_permission_card_state(PermissionCardInstall {
                    prompt_id: None,
                    name,
                    summary,
                    preview: None,
                    can_allow_session: true,
                    can_guide: true,
                    grant_label: None,
                });
            }
            None => self.clear_permission_card_state(),
        }
    }

    fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
        let can_guide = preview
            .execution_owner
            .as_ref()
            .is_some_and(permission_owner_has_active_turn);
        self.install_permission_card_state(PermissionCardInstall {
            prompt_id: None,
            name,
            summary: &preview.summary,
            preview: Some(preview),
            can_allow_session: preview.requirement.allows_reusable(),
            can_guide,
            grant_label: None,
        });
    }

    fn set_permission_card(&mut self, card: Option<&crate::ui::PermissionCardSnapshot>) {
        match card {
            Some(card) => self.install_permission_card_state(PermissionCardInstall {
                prompt_id: Some(card.prompt_id),
                name: &card.name,
                summary: &card.summary,
                preview: card.preview.as_ref(),
                can_allow_session: card.can_allow_session,
                can_guide: card.can_guide,
                grant_label: card.grant_label.clone(),
            }),
            None => self.clear_permission_card_state(),
        }
    }

    fn set_pending_approval_count(&mut self, prompt_id: uuid::Uuid, count: usize) {
        if let Some(card) = self
            .permission
            .as_mut()
            .filter(|card| card.prompt_id == Some(prompt_id) && card.pending_count != count)
        {
            card.pending_count = count;
            self.dirty = true;
        }
    }

    fn set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool) {
        let Some(state) = self.permission.as_ref() else {
            return;
        };
        if state.prompt_id != Some(prompt_id) || state.guidance_active == active {
            return;
        }
        if active && !state.can_guide {
            return;
        }
        permission_overlay::set_guidance_active(self, active);
        self.dirty = true;
    }

    fn set_question_card(&mut self, card: Option<&crate::ui::QuestionCardSnapshot>) {
        match card {
            Some(card) => {
                self.dismiss_overlays_for_permission();
                self.question = Some(question_overlay::QuestionCardState::new(
                    card.prompt_id,
                    card.questions.clone(),
                ));
                self.dirty = true;
            }
            None => {
                if self.question.take().is_some() {
                    self.restore_queue_if_pending();
                    self.dirty = true;
                }
            }
        }
    }

    fn permission_presented(&self) -> bool {
        self.permission_frame_drawn
    }

    fn stale_permission_hold(&self, pressed_at: Instant) -> bool {
        self.stale_approval_input(pressed_at)
    }

    fn permission_resolved(&mut self, allowed: bool) {
        let child = self
            .permission
            .as_ref()
            .is_some_and(|card| card.source_agent_id.is_some());
        if !child {
            self.transcript.permission_resolved(allowed);
        }
        self.note_new_output();
        permission_overlay::clear_state(self);
        self.turn_status
            .set_permission_waiting(false, Instant::now());
        self.restore_queue_if_pending();
        self.dirty = true;
    }

    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool, auto_approve: bool) {
        let flags = (bypass, accept_edits, auto_approve);
        if !self.permission_root_session_id.is_empty() {
            let root_sid = self.permission_root_session_id.clone();
            let ws = self
                .permission_session_bindings
                .get(&root_sid)
                .cloned()
                .flatten();
            self.permission_session_effective_modes.insert(
                root_sid,
                PermissionModeBindingEntry {
                    workspace: ws,
                    flags,
                },
            );
            self.sync_active_permission_mode();
        } else {
            self.bypass = bypass;
            self.accept_edits = accept_edits;
            self.auto_approve = auto_approve;
            self.dirty = true;
        }
    }

    fn bind_permission_session(
        &mut self,
        session_id: &str,
        workspace: Option<&protocol::WorkspaceIdentity>,
    ) {
        let next_ws = workspace.cloned();
        if !self.permission_root_session_id.is_empty()
            && self.permission_root_session_id != session_id
        {
            self.permission_session_bindings.clear();
            self.permission_session_effective_modes.clear();
        }
        let ws_changed = self
            .permission_session_bindings
            .get(session_id)
            .is_some_and(|prev| prev != &next_ws);
        if ws_changed {
            self.permission_session_effective_modes.remove(session_id);
        }
        self.permission_root_session_id = session_id.to_string();
        self.permission_session_bindings
            .insert(session_id.to_string(), next_ws);
        if self.active_subagent_view().is_none() && ws_changed {
            self.apply_displayed_permission_flags((false, false, false));
        }
        self.sync_active_permission_mode();
    }

    fn permission_view_session_id(&self) -> Option<String> {
        if let Some(child) = self.active_subagent_view() {
            return (!child.session_id.is_empty()).then(|| child.session_id.clone());
        }
        (!self.permission_root_session_id.is_empty())
            .then(|| self.permission_root_session_id.clone())
    }

    fn set_follow_up_behavior(&mut self, behavior: FollowUpBehavior) {
        self.steer = behavior == FollowUpBehavior::Steer;
        self.dirty = true;
    }

    fn set_theme(&mut self, theme: ThemePreference) {
        self.theme = theme;
        self.dirty = true;
    }

    fn set_run_edit_cards(&mut self, cards: RunEditCards) {
        self.run_edit = cards;
        self.transcript.set_run_edit_cards(cards);
        self.sync_open_child_settings();
        self.dirty = true;
    }

    fn set_show_timestamps(&mut self, show: ShowTimestamps) {
        self.transcript.set_show_timestamps(show.enabled());
        self.sync_open_child_settings();
        self.dirty = true;
    }

    fn set_cancelling(&mut self) {
        self.turn_status.set_cancelling(Instant::now());
        self.dirty = true;
    }

    fn clear_cancelling(&mut self) {
        self.turn_status.clear_cancelling();
        self.dirty = true;
    }

    fn set_queue(&mut self, queue: &PromptQueueView) {
        let previous_ids: Vec<String> = self
            .queued
            .iter()
            .map(|row| row.prompt_id.clone())
            .collect();
        let prev_selected = self.overlays.queue.as_ref().map(|pane| pane.selected);
        let prev_len = self.overlays.queue_prev_len;
        if self.queue_interrupt.is_some()
            && (self.queued != queue.queued
                || self.transcript.running_prompt_id() != queue.running_prompt_id.as_deref())
        {
            self.queue_interrupt = None;
        }
        // An edit suspended behind a child must never be rebound to a
        // replacement row or overwrite a newer version. Its stash is already
        // the ordinary root draft, so invalidating it leaves child input alone.
        if let Some(edit) = &self.suspended_queue_edit {
            let old = self
                .queued
                .iter()
                .find(|row| row.prompt_id == edit.prompt_id);
            let new = queue
                .queued
                .iter()
                .find(|row| row.prompt_id == edit.prompt_id);
            if !old.zip(new).is_some_and(|(old, new)| {
                !new.leased
                    && old.kind == new.kind
                    && old.text == new.text
                    && old.image_spans == new.image_spans
            }) {
                self.suspended_queue_edit = None;
            }
        }
        self.queued = queue.queued.clone();
        let new_len = self.queued.len();
        if new_len == 0 {
            self.overlays.hide_queue();
        } else if self.overlays.queue.is_some() {
            let prev_len = self.overlays.queue_prev_len;
            if let Some(pane) = self.overlays.queue.as_mut() {
                pane.selected = pane.selected.min(new_len - 1);
                if new_len > prev_len {
                    pane.selected = newest_queued_index(&previous_ids, &self.queued);
                }
            }
            self.overlays.queue_prev_len = new_len;
        } else if (self.overlays.queue_prev_len == 0 || new_len > self.overlays.queue_prev_len)
            && !self.queue_slot_occupied()
        {
            self.auto_show_unfocused_queue();
        } else {
            self.overlays.queue_prev_len = new_len;
        }
        self.transcript
            .set_running_prompt_id(queue.running_prompt_id.clone());
        if let Some(session) = self.editing_queue.as_ref() {
            let id = session.prompt_id.as_str();
            if queue.queued.iter().any(|row| row.prompt_id == id) {
                if let Some(pane) = self.overlays.queue.as_mut() {
                    if let Some(idx) = queue.queued.iter().position(|row| row.prompt_id == id) {
                        pane.selected = idx;
                    }
                }
            } else if queue.running_prompt_id.as_deref() == Some(id) {
                self.restore_queue_edit_stash();
                self.editing_queue = None;
            } else {
                self.restore_queue_edit_stash();
                self.editing_queue = None;
                self.toast(
                    "queued prompt is no longer in the queue",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
            }
        }
        let selected_now = self.overlays.queue.as_ref().map(|pane| pane.selected);
        // A non-tail delete keeps the same index. Length is what says the row changed.
        if new_len > 0 && (new_len != prev_len || selected_now != prev_selected) {
            self.overlays.reveal_queue();
        }
        self.dirty = true;
    }

    fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
        self.model_provider.clear();
        self.model_provider_count = 0;
        self.thinking_level = None;
        self.dirty = true;
    }

    fn set_model_footer(
        &mut self,
        model_id: &str,
        provider: &str,
        provider_count: usize,
        thinking: Option<&str>,
    ) {
        self.model = model_id.to_string();
        self.model_provider = provider.to_string();
        self.model_provider_count = provider_count;
        self.thinking_level = thinking.map(str::to_string);
        self.dirty = true;
    }

    fn set_header(&mut self, branch: Option<&str>, cwd: &Path) {
        let _ = branch;
        let cwd_changed = self.cwd != cwd;
        self.cwd = cwd.to_path_buf();
        self.transcript.set_cwd(cwd);
        if cwd_changed {
            self.recent_session_files.clear();
            #[cfg(test)]
            {
                self.mention_stub_dir = None;
            }
            self.reset_mention_query_state();
        }
        self.sync_open_child_settings();
        self.cwd_disp = shorten_cwd(cwd, dirs::home_dir().as_deref());
        self.branch_cache.set_cwd(cwd);
        self.branch_cache.request_refresh();
        self.set_branch_segment(self.branch_cache.shown().cloned());
    }

    fn set_context_window(&mut self, window: Option<u64>) {
        self.context_window = window;
        self.dirty = true;
    }

    fn set_auto_compact_threshold_percent(&mut self, percent: u8) {
        self.auto_compact_threshold_percent = percent;
        self.dirty = true;
    }

    fn clear_todos(&mut self) {
        TuiView::clear_todos(self);
    }

    fn set_subagents(&mut self, snapshots: &[tools::AgentSnapshot]) {
        TuiView::set_subagents(self, snapshots);
    }

    fn set_running_tasks(&mut self, tasks: &[tools::RunningTaskSnapshot]) {
        self.replace_running_tasks(tasks);
    }

    fn seed_child_tasks(&mut self, tasks: HashSet<(String, String)>) {
        self.dirty |= self.child_tasks.len() != tasks.len();
        self.child_tasks = tasks;
    }

    fn bind_rail_tasks(&mut self, session_id: &str, binding_generation: u64) {
        self.child_tasks.clear();
        if !session_id.is_empty() {
            self.root_session_id = session_id.to_string();
        }
        self.invalidate_rail_frame();
        self.rail_task_snapshot = Some(crate::ui::RailTaskSnapshot {
            session_id: session_id.into(),
            binding_generation,
            refresh_version: 0,
            state: crate::ui::RailTaskLoadState::Loading,
            records: None,
        });
        self.rail_task_group = Default::default();
        self.rail_task_demand = false;
        self.rail_task_refresh_requested = false;
        self.rail_task_all_requested = false;
        self.dirty = true;
    }

    fn set_rail_task_snapshot(&mut self, snapshot: &crate::ui::RailTaskSnapshot) {
        let Some(bound) = &self.rail_task_snapshot else {
            return;
        };
        if snapshot.session_id != bound.session_id
            || snapshot.binding_generation != bound.binding_generation
            || snapshot.refresh_version < bound.refresh_version
        {
            return;
        }
        // Output and tail previews are not paint inputs. Do not redraw for log growth.
        let changed = snapshot.state != bound.state
            || match (&snapshot.records, &bound.records) {
                (Some(a), Some(b)) => {
                    a.len() != b.len()
                        || !a.iter().zip(b).all(|(a, b)| {
                            a.id == b.id
                                && a.command == b.command
                                && a.description == b.description
                                && a.phase == b.phase
                                && a.termination == b.termination
                        })
                }
                (None, None) => false,
                _ => true,
            };
        if changed {
            self.rail_task_snapshot = Some(snapshot.clone());
            self.dirty = true;
        } else if let Some(bound) = &mut self.rail_task_snapshot {
            bound.refresh_version = snapshot.refresh_version;
        }
    }

    fn take_rail_task_refresh_request(&mut self) -> bool {
        let all = self.rail_task_group.filter == crate::tui::rail::activity::RailFilter::All;
        let opened_all = all && !self.rail_task_all_requested;
        self.rail_task_all_requested = all;
        std::mem::take(&mut self.rail_task_refresh_requested) || opened_all
    }

    fn rail_task_metadata_demand(&self) -> bool {
        // Task 3's successful-frame commit owns visibility and revokes this flag
        // when geometry or overlays change. Unrelated metadata dirtiness is not a
        // visibility transition: treating it as one would renew failed history.
        self.rail_task_demand && self.rail_frame_valid && !self.modal_card_open()
    }

    fn set_rewind_preview(&mut self, preview: shell::RewindPreview) {
        self.overlays.rewind_preview = preview;
    }

    fn bind_changes(&mut self, session_id: &str) {
        if !session_id.is_empty() {
            self.root_session_id = session_id.to_string();
        }
        TuiView::bind_changes(self, session_id);
    }

    fn set_changes(&mut self, snapshot: &tools::TurnDiffSnapshot) {
        TuiView::set_changes(self, snapshot);
    }

    fn set_changes_parent_name(&mut self, name: Option<&str>) {
        let next = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        if self.bound_changes_parent_name != next {
            self.bound_changes_parent_name = next;
            self.dirty = true;
        }
    }

    fn needs_running_task_poll(&self) -> bool {
        !self.running.is_empty()
    }

    fn bind_subagent_reader(&mut self, reader: Option<Arc<dyn tools::AgentControl>>) {
        self.subagent_reader = reader;
        self.reset_mention_query_state();
        self.sync_open_child_settings();
    }

    fn replace_items(&mut self, items: &[ConversationItem]) {
        self.invalidate_rail_frame();
        if self.overlays.prompt_history.is_some() {
            self.close_modal();
        }
        self.transcript
            .replace_items_with_subagents(items, &self.subagents);
        for item in items {
            let ConversationItem::ToolResult(result) = item else {
                continue;
            };
            let succeeded = result.outcome.map_or_else(
                || result.ok.unwrap_or(false),
                |outcome| outcome == protocol::InvocationOutcome::Succeeded,
            );
            if !succeeded {
                continue;
            }
            let Some(display_value) = &result.display else {
                continue;
            };
            let Ok(display) =
                serde_json::from_value::<tools::ToolDisplayData>(display_value.clone())
            else {
                continue;
            };
            self.record_recent_display(&display);
        }
        self.activity_state.clear();
        self.activity_units.clear();
        self.session_epoch = self.session_epoch.saturating_add(1);
        self.return_to_bottom();
        self.selection = None;
        self.text_selection = None;
        self.last_text_click = None;
        self.geometry.header_hits.clear();
        self.geometry.body_hits.clear();
        self.anchor = None;
        self.dirty = true;
    }

    fn set_history_notice(&mut self, notice: Option<crate::ui::HistoryNotice>) {
        if let Some(crate::ui::HistoryNotice::Outdated(message)) = &self.history_notice {
            if self
                .toast
                .as_ref()
                .is_some_and(|toast| toast.text == *message)
            {
                self.toast = None;
            }
        }
        self.history_notice = notice;
        self.dirty = true;
    }

    fn reset_for_session(&mut self) {
        self.question = None;
        self.geometry.queue_selection = None;
        self.history_notice = None;
        // A fresh result channel isolates late clipboard completions from older sessions.
        (self.copy_tx, self.copy_rx) = tokio::sync::mpsc::unbounded_channel();
        self.copy_in_flight = 0;
        self.pending_copy = None;
        self.text_selection = None;
        self.last_text_click = None;
        self.input_drag = None;
        self.input_click_range = None;
        self.toast = None;
        self.notifications.clear();
        self.cancel_rail_control_arm();
        self.input.clear_last_kill();
        if self.overlays.prompt_history.is_some() {
            self.close_modal();
        }
        self.root_session_id.clear();
        self.child_tasks.clear();
        self.active_parent_turn_id = None;
        self.turn_status.clear();
        self.bound_changes_parent_name = None;
        self.suspended_queue_edit = None;
        self.child_reading.clear();
        self.subagent_view_stack.clear();
        self.subagent_mirrors.clear();
        self.subagent_seen_resident.clear();
        self.subagent_reloaded_needs_disk.clear();
        self.subagent_open_request = None;
        self.subagent_open_from_list = false;
        self.session_drafts.clear();
        self.active_draft_generation = 0;
        self.subagent_cancelling.clear();
        self.subagent_cancelling_turns.clear();
        self.recent_session_files.clear();
        self.sync_subagent_scope();
        self.overlays.last_opened_subagent_session_id = None;
        self.rail_task_snapshot = None;
        self.rail_task_group = Default::default();
        self.rail_subagent_group = Default::default();
        self.rail_running_cells.clear();
        self.rail_has_elapsed_rows = false;
        self.last_rail_elapsed_sec = None;
        self.rail_frame_valid = false;
        self.rail_task_demand = false;
        self.rail_task_refresh_requested = false;
        self.rail_task_all_requested = false;
        self.dirty = true;
    }

    fn reset_usage(&mut self) {
        self.used_tokens = None;
        self.dirty = true;
    }

    fn frame_interval(&self) -> Duration {
        Duration::from_millis(16)
    }

    fn branch_poll_interval(&self) -> Option<Duration> {
        Some(crate::tui::BRANCH_REFRESH_INTERVAL)
    }

    fn needs_frame(&self) -> bool {
        self.dirty
            || self.text_selection.is_some_and(|s| s.scroll.is_some())
            || self.tool_animation_active()
            || self.turn_status.animation_active()
            || self.toast.as_ref().is_some_and(|toast| toast.visible)
            || self.copy_in_flight > 0
            || self.paste_in_flight > 0
            || self.branch_cache.refresh_requested()
            || self.branch_cache.probe_in_flight()
            || self
                .overlays
                .prompt_history
                .as_ref()
                .is_some_and(|history| history.loading())
            || self.rail_animation_active()
            || self.rail_elapsed_active()
            || self.mention_engine.has_in_flight()
    }

    fn tick(&mut self, now: Instant) {
        self.tick_drag_scroll(now);
        self.poll_branch(now);
        self.poll_prompt_history();
        self.poll_mention_updates();
        self.drain_copy_results();
        self.drain_paste_results();
        if self
            .toast
            .as_ref()
            .is_some_and(|toast| toast.visible && now >= toast.until)
        {
            self.toast = None;
            self.dirty = true;
        }
        let tool_active = self.tool_animation_active();
        let agent_frame = (now
            .saturating_duration_since(self.agent_animation_epoch)
            .as_millis()
            / 100) as u64;
        let agent_animate =
            self.visible_running_agent && tool_active && self.agent_frame != agent_frame;
        self.agent_frame = agent_frame;
        let tool_animate = (tool_active || self.rail_animation_active())
            && now.saturating_duration_since(self.last_animation_frame) >= TOOL_ANIMATION_INTERVAL;
        if tool_animate {
            self.animation_tick = (self.animation_tick + 1) % TOOL_ANIMATION_STEPS;
            self.last_animation_frame = now;
        }
        let status_animate = self.turn_status.advance(now);
        let elapsed_animate = self.rail_elapsed_active()
            && self.last_rail_elapsed_sec != Some(chrono::Utc::now().timestamp());
        if self.dirty || tool_animate || agent_animate || status_animate || elapsed_animate {
            let _ = self.draw_frame(now);
        }
    }

    fn input_is_empty(&self) -> bool {
        self.input.is_empty()
    }

    fn input_text(&self) -> String {
        self.input.buffer().to_string()
    }

    fn clear_input(&mut self) {
        self.cancel_esc_arm();
        self.input.clear();
        self.note_composer_replaced();
        self.sync_active_draft_version();
        self.sync_mention_list();
        self.dirty = true;
    }

    fn set_input(&mut self, text: &str) {
        self.cancel_esc_arm();
        self.input.set_text(text);
        self.note_composer_replaced();
        self.sync_active_draft_version();
        self.focus = Focus::Input;
        self.sync_mention_list();
        self.dirty = true;
    }

    fn take_input(&mut self) -> Option<String> {
        self.cancel_esc_arm();
        if !self.input.image_spans().is_empty() {
            return None;
        }
        let text = self.input.submit();
        self.note_composer_replaced();
        self.sync_active_draft_version();
        self.sync_mention_list();
        self.dirty = true;
        text
    }

    fn input_draft(&self) -> ComposerDraft {
        let (text, image_spans) = self.input.materialized_draft();
        ComposerDraft {
            text,
            image_spans,
            image_counter: self.input.image_counter(),
        }
    }

    fn set_input_draft(&mut self, draft: &ComposerDraft) {
        self.cancel_esc_arm();
        self.input
            .restore_draft(&draft.text, &draft.image_spans, draft.image_counter);
        self.note_composer_replaced();
        self.sync_active_draft_version();
        self.focus = Focus::Input;
        self.sync_mention_list();
        self.dirty = true;
    }

    fn root_input_draft(&self) -> ComposerDraft {
        if self.subagent_view_stack.is_empty() {
            return self.input_draft();
        }
        self.session_drafts
            .get("")
            .map(|root| root.draft.clone())
            .unwrap_or_default()
    }

    fn restore_root_input_draft(&mut self, draft: ComposerDraft) {
        if self.subagent_view_stack.is_empty() {
            if draft.text.is_empty() {
                self.clear_input();
            } else {
                self.set_input_draft(&draft);
            }
            return;
        }
        let root = self.session_drafts.entry(String::new()).or_default();
        let draft = if draft.text.is_empty() {
            ComposerDraft::default()
        } else {
            draft
        };
        if root.draft != draft {
            root.generation = root.generation.saturating_add(1);
            root.draft = draft;
        }
    }

    fn take_input_submission(&mut self) -> Option<Submission> {
        self.cancel_esc_arm();
        let composer_was_empty =
            self.input.buffer().is_empty() && self.input.image_spans().is_empty();
        let had_parked = self.input.has_pending_continuation();
        let submission = self.input.take_submission();
        let empty_noop = submission.is_none() && composer_was_empty && !had_parked;
        if !empty_noop {
            self.note_composer_replaced();
            self.sync_active_draft_version();
            self.sync_mention_list();
            self.dirty = true;
        }
        submission
    }

    fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
        if operation.is_some() {
            self.turn_status.clear_cancelling();
        }
        self.turn_status.set_ui_operation(operation, Instant::now());
        self.dirty = true;
    }

    fn set_session_image_store(
        &mut self,
        session_id: &str,
        store: Option<Arc<chat::SessionImageStore>>,
    ) {
        self.install_session_image_store(session_id, store);
    }

    fn set_session_replace_pending(&mut self, pending: bool) {
        self.replace_pending = pending;
        self.dirty = true;
    }

    fn set_prompt_history_directory(&mut self, directory: Option<&Path>) {
        self.prompt_history_directory = directory.map(Path::to_owned);
    }

    fn worktree_revision(&self) -> Option<u64> {
        (self.focus == Focus::Input
            && self.input.is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
            && self.editing_queue.is_none()
            && !self.replace_pending
            && !self.card_slot_occupied()
            && !self.overlays.queue_focused()
            && self.subagent_view_stack.is_empty())
        .then_some(self.active_draft_generation)
    }

    fn background_notice(&mut self, text: &str) {
        self.show_background_notice(text);
    }

    fn shows_subagent_tasks(&self, owner: &shell::AgentEventCorrelation) -> bool {
        self.active_subagent_view().is_some_and(|child| {
            child.live
                && (self.root_session_id.is_empty()
                    || self.root_session_id == owner.root_session_id)
                && if child.session_id.is_empty() {
                    child.agent_path == owner.agent_path
                } else {
                    child.session_id == owner.session_id
                }
        })
    }

    fn background_task_error(
        &mut self,
        text: &str,
        summary: &str,
        exit_code: Option<i32>,
        subagent: Option<&shell::AgentEventCorrelation>,
    ) {
        use notifications::{NoticeSource, TaskOrigin};

        let message = tools::redact_display_text(text);
        let streaming = matches!(
            self.transcript.entries().last(),
            Some(
                TranscriptEntry::Assistant { live: true, .. }
                    | TranscriptEntry::Thought { live: true, .. }
            )
        );
        if subagent.is_none() && !streaming {
            self.system(&message, SystemKind::Error);
            if self.active_subagent_view().is_none() {
                return;
            }
        }
        let summary = tools::redact_display_text(summary);
        let (origin, summary, message) = match (subagent, self.active_subagent_view()) {
            (Some(_), Some(view)) => {
                // Keep the reason ahead of a potentially long path in the child's own view.
                let path = tools::redact_display_text(&view.agent_path);
                (
                    TaskOrigin::Subagent {
                        session_id: view.session_id.clone(),
                        path: view.agent_path.clone(),
                    },
                    format!("{summary} · {path}"),
                    format!("{path} · {message}"),
                )
            }
            (Some(_), None) => return,
            (None, Some(_)) => {
                let (origin, source) = if self.subagent_view_stack.len() == 1 {
                    (TaskOrigin::Parent, "Parent")
                } else {
                    (TaskOrigin::Root, "Root")
                };
                (
                    origin,
                    format!("{source} · {summary}"),
                    format!("{source} · {message}"),
                )
            }
            (None, None) => (TaskOrigin::Local, summary, message),
        };
        self.post_notice_with_detail(
            &summary,
            &message,
            Duration::from_secs(4),
            ToastKind::Danger,
            NoticeSource::TaskFailure { origin, exit_code },
        );
    }

    fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
        self.show_toast(text, duration, kind);
    }

    fn setting_toast(
        &mut self,
        id: crate::settings_menu::SettingId,
        text: &str,
        duration: Duration,
        kind: ToastKind,
    ) {
        self.post_notice(
            text,
            duration,
            kind,
            notifications::NoticeSource::Setting(id),
        );
    }

    fn hosts_overlays(&self) -> bool {
        true
    }

    fn overlay_open(&self, kind: OverlayKind) -> bool {
        self.overlays.is_open(kind)
    }

    fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
        self.handle_overlay_command(cmd)
    }

    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        self.skill_slash = entries.to_vec();
        self.input.set_skill_slash_entries(entries);
        self.dirty = true;
    }

    fn add_exit_warnings(&mut self, warnings: Vec<String>) {
        self.exit_warnings.extend(warnings);
    }

    fn subagent_submit_settled(
        &mut self,
        session_id: &str,
        draft_generation: u64,
        outcome: Result<(), String>,
    ) {
        TuiView::subagent_submit_settled(self, session_id, draft_generation, outcome);
    }

    fn subagent_cancel_settled(
        &mut self,
        session_id: &str,
        expected_turn_id: Option<&str>,
        outcome: shell::HostCancelOutcome,
    ) {
        TuiView::subagent_cancel_settled(self, session_id, expected_turn_id, outcome);
    }

    fn upgrade_subagent_to_live(&mut self, session_id: &str, agent_path: &str) {
        self.upgrade_replayed_subagent_view_to_live(session_id, agent_path);
        self.sync_open_child_settings();
        self.sync_subagent_scope();
    }
}

fn permission_owner_has_active_turn(owner: &protocol::ExecutionOwner) -> bool {
    !owner.session_id.trim().is_empty()
        && owner
            .executor_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        && owner
            .turn_id
            .as_deref()
            .is_some_and(|turn_id| !turn_id.trim().is_empty())
}

struct PermissionCardInstall<'a> {
    prompt_id: Option<uuid::Uuid>,
    name: &'a str,
    summary: &'a str,
    preview: Option<&'a tools::PermissionPreview>,
    can_allow_session: bool,
    can_guide: bool,
    grant_label: Option<String>,
}

impl TuiView {
    fn clear_permission_card_state(&mut self) {
        self.cancel_esc_arm();
        permission_overlay::clear_state(self);
        self.turn_status
            .set_permission_waiting(false, Instant::now());
        self.restore_queue_if_pending();
        self.dirty = true;
    }

    fn install_permission_card_state(&mut self, params: PermissionCardInstall<'_>) {
        let PermissionCardInstall {
            prompt_id,
            name,
            summary,
            preview,
            can_allow_session,
            can_guide,
            grant_label,
        } = params;
        self.cancel_esc_arm();
        // Enter and y may still be intended for the pending-message list.
        // Retire the old confirmation before the approval can take input.
        self.queue_interrupt = None;
        let focus = if self.overlays.queue_focused()
            || self
                .permission
                .as_ref()
                .is_some_and(|state| state.focus == PermissionFocus::Queue)
        {
            self.dismiss_overlays_for_permission();
            PermissionFocus::Queue
        } else if self.interrupted_editor().is_some() {
            // The permission frame hides the overlay. Preserve its editor and
            // query so that resolving the request resumes the same interaction.
            self.invalidate_rail_frame();
            self.overlays.disarm_resume_delete();
            PermissionFocus::Overlay
        } else {
            let editing = self.editing_permission_draft()
                || (self.composer_has_focus()
                    && (!self.input.is_empty() || !self.input.image_spans().is_empty()));
            self.dismiss_overlays_for_permission();
            if editing {
                PermissionFocus::Composer
            } else {
                PermissionFocus::Review
            }
        };
        permission_overlay::clear_state(self);

        let mut state = PermissionCardState::new(name, summary);
        state.focus = focus;
        state.prompt_id = prompt_id;
        state.plain_ask = prompt_id.is_none() && preview.is_none();
        if !state.plain_ask {
            // A snapshot summary alone does not establish a shell command.
            state.command = None;
        }
        state.root_session_id.clone_from(&self.root_session_id);
        state.can_allow_session = can_allow_session;
        state.can_guide = can_guide;
        state.grant_label = grant_label;

        let mut source_agent = None;
        if let Some(preview) = preview {
            // Presence marks a child request even if none of its identifiers
            // can be displayed. Navigation still needs the actual session and path.
            let sources = [
                &preview.source_agent_path,
                &preview.source_session_id,
                &preview.source_agent_id,
            ];
            source_agent = sources
                .into_iter()
                .flatten()
                .find(|s| !s.trim().is_empty())
                .cloned()
                .or_else(|| sources.iter().any(|id| id.is_some()).then(String::new));
            // Child calls can share IDs with parent calls. Never bind a child
            // preview to a parent entry, even if the IDs match.
            if source_agent.is_none() {
                self.transcript.set_permission_preview(name, preview);
            }
            state.requirement = preview.requirement;
            state.source_agent_id = source_agent.clone();
            state.source_agent_path = preview
                .source_agent_path
                .clone()
                .filter(|path| !path.trim().is_empty());
            state
                .source_session_id
                .clone_from(&preview.source_session_id);
            state.classifier_reason = preview
                .classifier_reason
                .as_deref()
                .map(crate::tui::transcript::sanitize_user_visible)
                .map(|reason| {
                    reason
                        .replace(['\u{2028}', '\u{2029}'], " ")
                        .trim()
                        .to_string()
                })
                .filter(|reason| !reason.is_empty());
            match &preview.display {
                Some(tools::ToolDisplayData::Execute(display)) => {
                    state.command = Some(display.command.clone());
                }
                Some(tools::ToolDisplayData::Mcp(mcp)) => {
                    state.command = None;
                    state.mcp_display = Some(mcp.clone());
                }
                _ => {
                    state.command = None;
                }
            }
            if let Some(tools::ToolDisplayData::PermissionDetails(details)) = &preview.display {
                state.details = Some(crate::tui::transcript::sanitize_user_visible(details));
            }
            if let Some(tools::ToolDisplayData::Edit(edit)) = &preview.display {
                state.edit_preview = true;
                state.summary = tools::terminal_file_path(Some(&self.cwd), &edit.path);
                if name == "edit_file"
                    || source_agent.is_some()
                    || self.active_subagent_view().is_some()
                {
                    // Child mirrors receive the prepared call, not the diff from
                    // preflight. Render the latter once for this prompt only.
                    state.inline_edit = crate::tui::tool_renderers::edit_lines(edit);
                    if source_agent.is_none() {
                        // Only this exact root preflight may replace the inline copy on return.
                        state.root_edit_entry =
                            self.transcript
                                .entries()
                                .iter()
                                .rev()
                                .find_map(|entry| match entry {
                                    TranscriptEntry::Tool {
                                        id,
                                        call_id: Some(call),
                                        display,
                                        status: ToolStatus::AwaitingApproval,
                                        ..
                                    } if call == &preview.call_id
                                        && display == &preview.display =>
                                    {
                                        Some(*id)
                                    }
                                    _ => None,
                                });
                        if self.active_subagent_view().is_none() && state.root_edit_entry.is_some()
                        {
                            state.root_edit_visible = Some(false);
                        }
                    }
                }
            }
        } else {
            self.transcript.set_permission_ask(name, summary);
        }

        self.permission = Some(state);
        self.last_text_click = None;
        self.note_new_output();
        // A child ask stays on screen after the parent turn ends. It must not
        // light the parent status line while the session is idle.
        if source_agent.is_none() {
            self.turn_status
                .set_permission_waiting(true, Instant::now());
        }
        self.dirty = true;
    }
}

#[cfg(test)]
mod rail_task_tests {
    use super::*;
    use crate::ui::{RailTaskLoadState, RailTaskSnapshot};

    #[test]
    fn rail_task_history_view_rejects_wrong_binding_and_old_versions_and_resets() {
        let mut view = TuiView::headless_for_test(100, 30);
        view.bind_rail_tasks("A", 3);
        let mut snapshot = RailTaskSnapshot {
            session_id: "A".into(),
            binding_generation: 1,
            refresh_version: 9,
            state: RailTaskLoadState::Ready,
            records: Some(vec![]),
        };
        view.set_rail_task_snapshot(&snapshot);
        assert!(view.rail_task_snapshot.as_ref().unwrap().records.is_none());
        snapshot.binding_generation = 3;
        view.set_rail_task_snapshot(&snapshot);
        snapshot.refresh_version = 8;
        snapshot.state = RailTaskLoadState::Failed;
        view.set_rail_task_snapshot(&snapshot);
        assert_eq!(
            view.rail_task_snapshot.as_ref().unwrap().state,
            RailTaskLoadState::Ready
        );
        view.rail_task_group.filter = crate::tui::rail::activity::RailFilter::All;
        assert!(view.take_rail_task_refresh_request());
        assert!(!view.take_rail_task_refresh_request());
        view.rail_task_demand = true;
        view.reset_for_session();
        assert!(view.rail_task_snapshot.is_none());
        assert_eq!(view.rail_task_group, Default::default());
        assert!(!view.rail_task_metadata_demand());
        assert!(!view.take_rail_task_refresh_request());
    }
}
