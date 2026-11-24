use std::collections::HashSet;

use super::*;

/// One resident child's display events. Dropped when that child unloads
/// unless its transcript is currently on screen.
pub(super) struct SubagentTranscriptView {
    agent_id: String,
    transcript: TranscriptModel,
    /// Still accepts `SubagentTranscript`. File replay and an unload while
    /// open both clear this.
    live: bool,
    missing: bool,
    follow: bool,
    scroll: usize,
    /// Source position of `scroll`. `None` while following the tail.
    anchor: Option<ScrollAnchor>,
    scrollback: ScrollbackCache,
}

const ID_SUFFIX_CHARS: usize = 8;

impl TuiView {
    pub(super) fn note_subagent_transcript(&mut self, agent_id: &str, event: &SessionEvent) {
        if !self.accepts_subagent_mirror(agent_id) {
            return;
        }
        self.subagent_mirrors
            .entry(agent_id.to_string())
            .or_default()
            .push(event.clone());
        let paints = self
            .subagent_view
            .as_ref()
            .is_some_and(|view| view.agent_id == agent_id && view.live);
        if !paints {
            return;
        }
        if let Some(view) = self.subagent_view.as_mut() {
            apply_child_event(&mut view.transcript, event);
        }
        self.dirty = true;
    }

    pub(super) fn note_subagent_unloaded(&mut self, snapshot: &tools::AgentSnapshotV2) {
        if snapshot.resident {
            self.subagent_seen_resident
                .insert(snapshot.canonical_path.clone());
            return;
        }
        // `record_accept` publishes this row before commit, while `resident`
        // is still false. That is not an unload until a resident snapshot
        // has already been seen; the following `PromptStarted` must land.
        if !self.subagent_seen_resident.contains(&snapshot.canonical_path) {
            return;
        }
        self.freeze_or_drop_mirror(&snapshot.canonical_path);
    }

    pub(super) fn reconcile_subagent_mirrors(&mut self) {
        self.sync_seen_resident();
        if let Some(request) = self.subagent_open_request.clone() {
            let known = self
                .subagents
                .iter()
                .any(|row| row.canonical_path == request);
            if !known {
                self.subagent_open_request = None;
            }
        }
        if let Some(id) = self
            .subagent_view
            .as_ref()
            .map(|view| view.agent_id.clone())
        {
            let known = self.subagents.iter().any(|row| row.canonical_path == id);
            if !known {
                // A replaced session's snapshot list no longer contains this child.
                self.subagent_view = None;
                self.subagent_mirrors.remove(&id);
            } else {
                let resident = self
                    .subagents
                    .iter()
                    .any(|row| row.canonical_path == id && row.resident);
                // Only a fall from resident freezes an open view. The first
                // non-resident snapshot still accepts the child stream.
                if !resident && self.subagent_seen_resident.contains(&id) {
                    if let Some(view) = self.subagent_view.as_mut() {
                        view.live = false;
                    }
                }
            }
        }
        let open = self
            .subagent_view
            .as_ref()
            .map(|view| view.agent_id.clone());
        self.subagent_mirrors.retain(|id, _| {
            if open.as_deref() == Some(id.as_str()) {
                return true;
            }
            match self.subagents.iter().find(|row| row.canonical_path == *id) {
                Some(row) if row.resident => true,
                Some(_) => !self.subagent_seen_resident.contains(id),
                None => false,
            }
        });
    }

    fn sync_seen_resident(&mut self) {
        let listed: HashSet<String> = self
            .subagents
            .iter()
            .map(|row| row.canonical_path.clone())
            .collect();
        self.subagent_seen_resident.retain(|id| listed.contains(id));
        for row in &self.subagents {
            if row.resident {
                self.subagent_seen_resident.insert(row.canonical_path.clone());
            }
        }
    }

    pub(super) fn sync_open_child_settings(&mut self) {
        let show = self.transcript.show_timestamps();
        let cwd = self.cwd.clone();
        let cards = self.run_edit;
        if let Some(view) = self.subagent_view.as_mut() {
            view.transcript.set_cwd(&cwd);
            view.transcript.set_show_timestamps(show);
            view.transcript.set_run_edit_cards(cards);
        }
    }

    pub(super) fn consume_subagent_open_request(&mut self) {
        let Some(agent_id) = self.subagent_open_request.clone() else {
            return;
        };
        self.subagent_open_request = None;
        let resident = self
            .subagents
            .iter()
            .any(|row| row.canonical_path == agent_id && row.resident);
        if resident {
            self.open_live_subagent(agent_id);
            return;
        }
        let loaded = self
            .subagent_reader
            .as_ref()
            .and_then(|reader| reader.read_transcript(&agent_id).ok());
        match loaded {
            Some(items) => self.open_replayed_subagent(agent_id, items),
            None => self.open_missing_subagent(agent_id),
        }
    }

    pub(super) fn handle_subagent_view_key(&mut self, key: &KeyEvent) -> bool {
        if self.subagent_view.is_none() || !key.modifiers.is_empty() {
            return false;
        }
        // The composer, slash card, and mention card keep their own keys.
        let parent_nav =
            self.focus == Focus::Input || self.slash_card_open() || self.mention_card_open();
        match key.code {
            KeyCode::Esc => {
                self.close_subagent_view();
                true
            }
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Tab
                if parent_nav =>
            {
                false
            }
            KeyCode::Up => {
                self.scroll_subagent_view(-1);
                true
            }
            KeyCode::Down => {
                self.scroll_subagent_view(1);
                true
            }
            KeyCode::PageUp => {
                self.scroll_subagent_view(-(self.subagent_body_rows() as i32));
                true
            }
            KeyCode::PageDown => {
                self.scroll_subagent_view(self.subagent_body_rows() as i32);
                true
            }
            KeyCode::Home => {
                self.subagent_view_home();
                true
            }
            KeyCode::End => {
                self.subagent_view_end();
                true
            }
            KeyCode::Enter if self.focus != Focus::Input => true,
            // Left/Right would collapse a hidden parent row. A letter, including
            // `[` and `]`, goes to the parent composer.
            KeyCode::Left | KeyCode::Right if self.focus != Focus::Input => true,
            KeyCode::Tab => true,
            KeyCode::Char(c) if !c.is_control() && self.focus != Focus::Input => {
                self.focus = Focus::Input;
                let _ = self.handle_input_key(*key);
                true
            }
            _ => false,
        }
    }

    pub(super) fn scroll_subagent_view(&mut self, delta: i32) {
        if self.subagent_view.is_none()
            || self.subagent_view.as_ref().is_some_and(|view| view.missing)
        {
            return;
        }
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let page = self.subagent_body_rows();
        let Some(view) = self.subagent_view.as_mut() else {
            return;
        };
        let max = view.scrollback.total_lines().saturating_sub(page);
        // `sync` leaves an unclamped resolve. Clamp before the step so
        // `anchor_at` is not handed an offset past the cached lines.
        if delta < 0 {
            if view.follow {
                view.follow = false;
                view.scroll = max;
            }
            view.scroll = view.scroll.min(max);
            view.scroll = view.scroll.saturating_sub((-delta) as usize);
        } else if view.follow {
            return;
        } else {
            view.scroll = view.scroll.min(max);
            view.scroll = view.scroll.saturating_add(delta as usize).min(max);
            if view.scroll >= max {
                view.follow = true;
            }
        }
        if view.follow {
            view.anchor = None;
        } else {
            view.anchor = view.scrollback.anchor_at(view.scroll);
        }
        self.dirty = true;
    }

    pub(super) fn child_transcript_lines(
        &mut self,
        height: usize,
        width: usize,
    ) -> Vec<Line<'static>> {
        if height == 0 || self.subagent_view.is_none() {
            return Vec::new();
        }
        let header = pad_line_to_width(self.subagent_header_line(width), width);
        let mut lines = vec![header];
        let body_rows = height.saturating_sub(1);
        if body_rows == 0 {
            return lines;
        }
        if self.subagent_view.as_ref().is_some_and(|view| view.missing) {
            lines.push(pad_line_to_width(Line::from("No transcript"), width));
            while lines.len() < height {
                lines.push(pad_line_to_width(Line::default(), width));
            }
            return lines;
        }
        self.sync_child_scrollback(width);
        let painted = {
            let view = self.subagent_view.as_mut().expect("child view");
            let total = view.scrollback.total_lines();
            let max_off = total.saturating_sub(body_rows);
            let offset = if view.follow {
                view.anchor = None;
                view.scrollback.follow_offset(body_rows)
            } else {
                let offset = view.scroll.min(max_off);
                view.scroll = offset;
                view.anchor = view.scrollback.anchor_at(offset);
                offset
            };
            view.scrollback
                .visible_painted(offset, body_rows)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        };
        let tick = self.animation_tick;
        let status_tick = self.turn_status.animation_tick();
        let theme = self.theme;
        for line in painted {
            lines.push(paint_entry_line(
                line,
                width,
                tick,
                status_tick,
                false,
                false,
                theme,
            ));
        }
        while lines.len() < height {
            lines.push(pad_line_to_width(Line::default(), width));
        }
        lines
    }

    fn accepts_subagent_mirror(&self, agent_id: &str) -> bool {
        // An open view that already unloaded stays frozen: no live events,
        // and no file reread. A closed view, and any agent not yet seen
        // resident, still takes the stream (including `PromptStarted`).
        !self
            .subagent_view
            .as_ref()
            .is_some_and(|view| view.agent_id == agent_id && !view.live)
    }

    fn freeze_or_drop_mirror(&mut self, agent_id: &str) {
        let open = self
            .subagent_view
            .as_ref()
            .is_some_and(|view| view.agent_id == agent_id);
        if open {
            if let Some(view) = self.subagent_view.as_mut() {
                view.live = false;
            }
            return;
        }
        self.subagent_mirrors.remove(agent_id);
    }

    pub(crate) fn open_live_subagent(&mut self, agent_id: String) {
        let events = self
            .subagent_mirrors
            .get(&agent_id)
            .cloned()
            .unwrap_or_default();
        let mut transcript = self.fresh_child_transcript();
        for event in &events {
            apply_child_event(&mut transcript, event);
        }
        self.install_subagent_view(agent_id, transcript, true, false);
    }

    fn open_replayed_subagent(&mut self, agent_id: String, items: Vec<ConversationItem>) {
        self.subagent_mirrors.remove(&agent_id);
        let mut transcript = self.fresh_child_transcript();
        transcript.replace_items(&items);
        self.install_subagent_view(agent_id, transcript, false, false);
    }

    fn open_missing_subagent(&mut self, agent_id: String) {
        self.subagent_mirrors.remove(&agent_id);
        let transcript = self.fresh_child_transcript();
        self.install_subagent_view(agent_id, transcript, false, true);
    }

    fn install_subagent_view(
        &mut self,
        agent_id: String,
        transcript: TranscriptModel,
        live: bool,
        missing: bool,
    ) {
        if let Some(previous) = self.subagent_view.take() {
            if previous.agent_id != agent_id {
                self.drop_mirror_if_unresident(&previous.agent_id);
            }
        }
        self.text_selection = None;
        self.subagent_view = Some(SubagentTranscriptView {
            agent_id,
            transcript,
            live,
            missing,
            follow: true,
            scroll: 0,
            anchor: None,
            scrollback: ScrollbackCache::new(),
        });
        self.dirty = true;
    }

    fn fresh_child_transcript(&self) -> TranscriptModel {
        let mut transcript = TranscriptModel::default();
        transcript.set_cwd(&self.cwd);
        transcript.set_show_timestamps(self.transcript.show_timestamps());
        transcript.set_run_edit_cards(self.run_edit);
        transcript
    }

    pub(crate) fn close_subagent_view(&mut self) {
        let Some(view) = self.subagent_view.take() else {
            return;
        };
        let agent_id = view.agent_id;
        self.drop_mirror_if_unresident(&agent_id);
        self.text_selection = None;
        self.dirty = true;
        let target = self
            .transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::SubagentRow {
                    id,
                    agent_id: row_id,
                    ..
                } if row_id == &agent_id => Some(InteractionTarget::Member(*id)),
                _ => None,
            });
        if let Some(target) = target {
            self.focus = Focus::Scrollback;
            self.select_target(target);
        }
    }

    fn drop_mirror_if_unresident(&mut self, agent_id: &str) {
        let resident = self
            .subagents
            .iter()
            .any(|row| row.canonical_path == agent_id && row.resident);
        if resident || !self.subagent_seen_resident.contains(agent_id) {
            return;
        }
        self.subagent_mirrors.remove(agent_id);
    }

    fn subagent_body_rows(&self) -> usize {
        self.page.max(1).saturating_sub(1).max(1) as usize
    }

    fn subagent_view_home(&mut self) {
        if self.subagent_view.as_ref().is_some_and(|view| view.missing) {
            return;
        }
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        if let Some(view) = self.subagent_view.as_mut() {
            view.follow = false;
            view.scroll = 0;
            view.anchor = view.scrollback.anchor_at(0);
            self.dirty = true;
        }
    }

    fn subagent_view_end(&mut self) {
        if let Some(view) = self.subagent_view.as_mut() {
            view.follow = true;
            view.anchor = None;
            self.dirty = true;
        }
    }

    fn sync_child_scrollback(&mut self, width: usize) {
        let cwd = self.cwd.clone();
        let Some(view) = self.subagent_view.as_mut() else {
            return;
        };
        if view.missing {
            return;
        }
        let units = scan_activity(view.transcript.entries());
        let state = ActivityState::default();
        view.scrollback.sync_activity(
            &view.transcript,
            width.max(1),
            Some(&cwd),
            &units,
            &state,
            0,
        );
        if view.follow {
            view.anchor = None;
            return;
        }
        let Some(anchor) = view.anchor else {
            return;
        };
        // This frame's body height is not known yet. Clamping with the
        // previous page pulls an anchor in the closing-rail gap upward
        // and then saves that earlier text.
        view.scroll = view.scrollback.resolve(&view.transcript, &anchor);
    }

    fn subagent_header_line(&self, width: usize) -> Line<'static> {
        let Some(view) = self.subagent_view.as_ref() else {
            return Line::default();
        };
        let snap = self
            .subagents
            .iter()
            .find(|row| row.canonical_path == view.agent_id);
        let task = snap.and_then(|row| row.task_line.as_deref()).unwrap_or("");
        let status = snap
            .map(|row| row.status)
            .unwrap_or(tools::AgentStatus::Running);
        header_line(
            task,
            status_word(status),
            &view.agent_id,
            width,
            palette(self.theme).dim,
        )
    }
}

fn apply_child_event(transcript: &mut TranscriptModel, event: &SessionEvent) {
    let now = Local::now();
    let tick = Instant::now();
    match event {
        SessionEvent::PromptStarted {
            prompt_id,
            text,
            skill_name,
        } => {
            transcript.begin_turn(tick);
            match skill_name {
                Some(name) => transcript.echo_skill_user(prompt_id, name, text, now),
                None => transcript.echo_user(text, now),
            }
        }
        SessionEvent::PromptSteered { text, .. } => {
            transcript.echo_user(text, now);
        }
        other => transcript.apply_event(other, now, tick),
    }
}

#[cfg(test)]
impl TuiView {
    pub(super) fn child_anchor_source_offset(&self) -> Option<u64> {
        let view = self.subagent_view.as_ref()?;
        match view.anchor?.point {
            AnchorPoint::Content { source_offset, .. } => Some(source_offset),
            _ => None,
        }
    }

    pub(super) fn child_top_covers(&self, offset: u64) -> bool {
        let Some(view) = self.subagent_view.as_ref() else {
            return false;
        };
        view.scrollback
            .visible_painted(view.scroll, 1)
            .first()
            .is_some_and(|line| {
                line.spans.iter().any(|span| {
                    span.source_range
                        .as_ref()
                        .is_some_and(|range| range.start <= offset && offset < range.end)
                })
            })
    }

    pub(super) fn child_is_following(&self) -> bool {
        self.subagent_view.as_ref().is_some_and(|view| view.follow)
    }
}

fn status_word(status: tools::AgentStatus) -> &'static str {
    match status {
        tools::AgentStatus::PendingInit | tools::AgentStatus::Running => "running",
        tools::AgentStatus::Completed => "completed",
        tools::AgentStatus::Errored => "failed",
        tools::AgentStatus::Shutdown => "shutdown",
        tools::AgentStatus::Interrupted => "interrupted",
    }
}

fn header_line(
    task: &str,
    status: &str,
    agent_id: &str,
    width: usize,
    dim: (u8, u8, u8),
) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let task = task.lines().next().unwrap_or("").trim();
    let left = if task.is_empty() {
        status.to_string()
    } else {
        format!("{task} · {status}")
    };
    let suffix = id_suffix(agent_id);
    let suffix_width = UnicodeWidthStr::width(suffix.as_str());
    let left_width = UnicodeWidthStr::width(left.as_str());
    if !suffix.is_empty() && left_width + 2 + suffix_width <= width {
        let pad = width - left_width - suffix_width;
        return Line::from(vec![
            Span::raw(left),
            Span::raw(" ".repeat(pad)),
            Span::styled(suffix, Style::default().fg(rgb(dim))),
        ]);
    }
    Line::from(Span::raw(fit_header_without_id(task, status, &left, width)))
}

fn fit_header_without_id(task: &str, status: &str, left: &str, width: usize) -> String {
    if task.is_empty() {
        return truncate_ellipsis(left, width);
    }
    let status_part = format!(" · {status}");
    let status_width = UnicodeWidthStr::width(status_part.as_str());
    if status_width >= width {
        return truncate_ellipsis(left, width);
    }
    let task_width = width - status_width;
    let task_shown = if UnicodeWidthStr::width(task) <= task_width {
        task.to_string()
    } else {
        truncate_ellipsis(task, task_width)
    };
    format!("{task_shown}{status_part}")
}

fn id_suffix(agent_id: &str) -> String {
    if agent_id.is_empty() {
        return String::new();
    }
    let tail: String = agent_id
        .chars()
        .rev()
        .take(ID_SUFFIX_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}
