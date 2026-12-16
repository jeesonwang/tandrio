use super::super::sticky::ViewportSlot;
use super::*;

impl TuiView {
    pub(super) fn input_hit(&self, pos: Position) -> Option<usize> {
        let inner = self.geometry.input_area.inner(Margin::new(1, 1));
        if !inner.contains(pos) {
            return None;
        }
        let row = usize::from(pos.y - inner.y);
        let col = usize::from(pos.x - inner.x);
        self.geometry
            .input_stops
            .iter()
            .filter(|(_, r, _)| *r == row)
            .min_by_key(|(_, _, x)| x.abs_diff(col))
            .map(|&(byte, _, _)| byte)
    }

    pub(super) fn input_highlights(
        &self,
        layout: &InputLayout,
    ) -> Vec<(usize, std::ops::Range<usize>)> {
        let Some((a, b)) = self.input_drag else {
            return Vec::new();
        };
        let range = a.min(b)..a.max(b);
        let mut highlights = Vec::new();
        for (row, line) in layout.lines.iter().enumerate() {
            let mut stops = layout.stops.iter().filter(|(_, r, _)| *r == row);
            let Some(&(_, _, start)) = stops.find(|(byte, _, _)| range.contains(byte)) else {
                continue;
            };
            let end = stops
                .find(|(byte, _, _)| *byte >= range.end)
                .map_or_else(|| line.width(), |&(_, _, col)| col);
            highlights.push((row, start..end));
        }
        highlights
    }

    pub(super) fn begin_text_selection(&mut self, column: u16, row: u16) {
        if !self.subagent_view_stack.is_empty() {
            if self.permission.is_some()
                && !(self.permission.as_ref().is_some_and(|s| s.edit_preview)
                    && self
                        .geometry
                        .card_layout
                        .as_ref()
                        .is_some_and(|layout| row < layout.outer.y))
            {
                permission_overlay::begin_text_selection(self, column, row);
            }
            return;
        }
        if self.permission.is_some()
            && !(self.permission.as_ref().is_some_and(|s| s.edit_preview)
                && self
                    .geometry
                    .card_layout
                    .as_ref()
                    .is_some_and(|layout| row < layout.outer.y))
        {
            permission_overlay::begin_text_selection(self, column, row);
            return;
        }
        if self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.mcps_or_skills_open()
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
            || self.overlays.queue_focused()
            || self.slash_card_open()
            || (self.mention_card_open()
                && self
                    .geometry
                    .card_layout
                    .as_ref()
                    .is_some_and(|layout| layout.outer.contains(Position::new(column, row))))
        {
            return;
        }
        if self.geometry.cue_area.height > 0
            && self.geometry.cue_area.contains(Position::new(column, row))
        {
            return;
        }
        self.sync_scrollback();
        let Some(point) = self.text_point_at(column, row, true, None) else {
            return;
        };
        self.text_selection = Some(TextSelectionState {
            selection: TextSelection {
                anchor: point,
                head: point,
            },
            dragging: false,
            generation: self.scrollback.generation(),
        });
    }

    pub(super) fn update_text_selection(&mut self, column: u16, row: u16) {
        if self.permission_text_selection.is_some() {
            permission_overlay::update_text_selection(self, column, row);
            return;
        }
        self.sync_scrollback();
        let Some(anchor) = self.text_selection.map(|state| state.selection.anchor) else {
            return;
        };
        let Some(point) = self.text_point_at(column, row, false, Some(anchor)) else {
            return;
        };
        if let Some(state) = self.text_selection.as_mut() {
            state.selection.head = point;
            state.dragging = !state.selection.is_empty();
        }
    }

    pub(super) fn finish_text_selection(&mut self, column: u16, row: u16) {
        self.update_text_selection(column, row);
        if let Some(state) = self.permission_text_selection.as_ref() {
            if !state.dragging {
                self.permission_text_selection = None;
            }
            return;
        }
        let Some(state) = self.text_selection else {
            return;
        };
        if !state.dragging {
            self.text_selection = None;
            return;
        }
        let Some(text) = self.scrollback.selected_text(state.selection) else {
            self.text_selection = None;
            return;
        };
        if text.is_empty() {
            self.text_selection = None;
            return;
        }
        self.spawn_copy(CopyKind::Selection, text);
    }

    pub(super) fn text_point_at(
        &self,
        column: u16,
        row: u16,
        exact: bool,
        anchor: Option<TextPoint>,
    ) -> Option<TextPoint> {
        let area = self.geometry.transcript_area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        if exact && !area.contains(Position::new(column, row)) {
            return None;
        }
        let row = row.clamp(area.y, area.bottom().saturating_sub(1));
        let column = column.clamp(area.x, area.right().saturating_sub(1));
        let column = column.saturating_sub(area.x) as usize;
        let page = area.height as usize;
        let slots = self.transcript_slots(self.scroll, page);
        let row_index = usize::from(row.saturating_sub(area.y)).min(slots.len().saturating_sub(1));
        let content = content_span(&slots)?;
        match slots.get(row_index) {
            Some(ViewportSlot::Content(index)) if exact => {
                self.scrollback.text_point(*index, column, true)
            }
            Some(ViewportSlot::Content(index)) => self
                .scrollback
                .nearest_text_point(*index, column, anchor?, content),
            Some(ViewportSlot::Header(_) | ViewportSlot::Gap) | None if exact => None,
            _ => self
                .scrollback
                .nearest_text_point(content.start, column, anchor?, content),
        }
    }
}

fn content_span(slots: &[ViewportSlot]) -> Option<std::ops::Range<usize>> {
    let mut lines = slots.iter().filter_map(|slot| match slot {
        ViewportSlot::Content(index) => Some(*index),
        ViewportSlot::Header(_) | ViewportSlot::Gap => None,
    });
    let start = lines.next()?;
    let last = lines.next_back().unwrap_or(start);
    Some(start..last.saturating_add(1))
}
