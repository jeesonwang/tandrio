use super::super::sticky::ViewportSlot;
use super::super::text_selection::{click_selection, drag_hit, drag_range, word_at};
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

    /// Clicks still use insertion stops. During a drag a hit covers the whole
    /// grapheme, while either margin is a zero-width boundary.
    fn input_cell(&self, pos: Position) -> Option<InputHit> {
        let inner = self.geometry.input_area.inner(Margin::new(1, 1));
        let inner_width = usize::from(inner.width).max(1);
        let prefix_width = if inner_width >= 2 { 2 } else { 0 };
        let content_width = inner_width.saturating_sub(prefix_width).max(1);
        let stops = &self.geometry.input_stops;
        let first = stops.first()?;
        let last = stops.last()?;
        let row = usize::from(pos.y.saturating_sub(inner.y));
        let col = usize::from(pos.x.saturating_sub(inner.x));
        if pos.y < inner.y || row < first.1 {
            return Some(InputHit {
                range: first.0..first.0,
                edge: Edge::Before,
            });
        }
        if row > last.1 {
            let end = self.input_grapheme_end(last.0);
            return Some(InputHit {
                range: end..end,
                edge: Edge::After,
            });
        }
        let first_on_row = stops.partition_point(|&(_, r, _)| r < row);
        let start = stops.get(first_on_row)?;
        if pos.x < inner.x || col < start.2 {
            return Some(InputHit {
                range: start.0..start.0,
                edge: Edge::Before,
            });
        }
        let index = stops.partition_point(|&(_, r, x)| (r, x) <= (row, col));
        let &(byte, _, x) = stops.get(index.checked_sub(1)?)?;
        let end = self.input_grapheme_end(byte);
        let width = input_grapheme_width(
            self.input.buffer().get(byte..end)?,
            x.saturating_sub(prefix_width),
        )
        .min(content_width);
        if col >= x + width {
            Some(InputHit {
                range: end..end,
                edge: Edge::After,
            })
        } else {
            Some(InputHit {
                range: byte..end,
                edge: Edge::Cell,
            })
        }
    }

    fn input_grapheme_end(&self, byte: usize) -> usize {
        self.input
            .buffer()
            .get(byte..)
            .and_then(|tail| tail.graphemes(true).next())
            .filter(|g| *g != "\n")
            .map_or(byte, |g| byte + g.len())
    }

    pub(super) fn begin_input_drag(&mut self, pos: Position) {
        if let (Some(cursor), Some(origin)) = (self.input_hit(pos), self.input_cell(pos)) {
            self.input_drag = Some(InputDrag {
                press: pos,
                cursor,
                origin,
                range: cursor..cursor,
            });
        }
    }

    pub(super) fn update_input_drag(&mut self, pos: Position) {
        let Some(cell) = self.input_cell(pos) else {
            return;
        };
        let bytes = self.input.buffer().as_bytes();
        if let Some(drag) = self.input_drag.as_mut() {
            if pos == drag.press {
                drag.range = drag.cursor..drag.cursor;
                return;
            }
            let (first, last) = if (drag.origin.range.start, drag.origin.range.end)
                <= (cell.range.start, cell.range.end)
            {
                (&drag.origin, &cell)
            } else {
                (&cell, &drag.origin)
            };
            let mut start = first.range.start;
            let mut end = last.range.end;
            if first.edge == Edge::After && bytes.get(start) == Some(&b'\n') {
                start += 1;
            }
            if last.edge == Edge::Before && end > 0 && bytes.get(end - 1) == Some(&b'\n') {
                end -= 1;
            }
            drag.range = if start < end {
                start..end
            } else {
                drag.cursor..drag.cursor
            };
        }
    }

    fn count_click(&mut self, position: Position, target: ClickTarget, now: Instant) -> u8 {
        let count = self
            .last_text_click
            .take()
            .filter(|click| {
                click.target == target
                    && click.position == position
                    && now
                        .checked_duration_since(click.at)
                        .is_some_and(|d| d < Duration::from_millis(300))
            })
            .map_or(1, |click| click.count + 1);
        if count < 3 {
            self.last_text_click = Some(TextClick {
                at: now,
                position,
                target,
                count,
            });
        }
        count
    }

    pub(super) fn finish_input_drag(&mut self, pos: Position, now: Instant) {
        self.update_input_drag(pos);
        let Some(drag) = self.input_drag.take() else {
            return;
        };
        if self.modal_card_open() {
            return;
        }
        let mut range = drag.range;
        if range.is_empty() {
            self.input.place_cursor(drag.cursor);
            self.sync_mention_list();
            if pos != drag.press || drag.origin.range.is_empty() || self.pointer_dragged {
                self.last_text_click = None;
                return;
            }
            let byte = drag.origin.range.start;
            let clicks = self.count_click(pos, ClickTarget::Composer(byte), now);
            let buffer = self.input.buffer();
            let Some(before) = buffer.get(..byte) else {
                return;
            };
            let start = before.rfind('\n').map_or(0, |i| i + 1);
            let end = buffer[byte..].find('\n').map_or(buffer.len(), |i| byte + i);
            range = match clicks {
                2 => {
                    let Some(word) = word_at(&buffer[start..end], byte - start) else {
                        return;
                    };
                    start + word.start..start + word.end
                }
                3 => start..end,
                _ => return,
            };
            self.input_click_range = Some(range.clone());
        }
        if let Some(text) = self.input.buffer().get(range) {
            self.spawn_copy(CopyKind::Selection, text.to_owned());
        }
    }

    pub(super) fn input_highlights(
        &self,
        layout: &InputLayout,
    ) -> Vec<(usize, std::ops::Range<usize>)> {
        let Some(range) = self
            .input_drag
            .as_ref()
            .map(|drag| &drag.range)
            .or(self.input_click_range.as_ref())
        else {
            return Vec::new();
        };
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
        if self.permission.is_some() {
            let preview = self.permission.as_ref().is_some_and(|s| s.edit_preview)
                && self
                    .geometry
                    .card_layout
                    .as_ref()
                    .is_some_and(|layout| row < layout.outer.y);
            if !preview {
                permission_overlay::begin_text_selection(self, column, row);
                return;
            }
            if self.active_subagent_view().is_some() {
                return;
            }
        }
        if self.overlays.session_confirm.is_some()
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
        if !self.transcript_drag_area_contains(column, row) {
            return;
        }
        self.sync_selection_cache();
        let slots = self.selection_slots();
        let Some(slot) = slots.get(usize::from(row - self.geometry.transcript_area.y)) else {
            return;
        };
        if self.selection_cache().total_lines() == 0 {
            return;
        }
        let pinned = if let ViewportSlot::Header(index) = slot {
            // Stay within this pinned prompt, never through the hidden history.
            let mut start = *index;
            let mut end = start + 1;
            while start > 0 && slots.contains(&ViewportSlot::Header(start - 1)) {
                start -= 1;
            }
            while slots.contains(&ViewportSlot::Header(end)) {
                end += 1;
            }
            Some((start, end))
        } else {
            None
        };
        let mut state = TextSelectionState {
            pinned,
            generation: self.selection_cache().generation(),
            held: true,
            press_row: row,
            pointer: Position::new(column, row),
            ..Default::default()
        };
        let anchor = self.transcript_hit(Position::new(column, row), &slots, &state);
        state.anchor = anchor;
        state.started_blank = anchor.is_none();
        self.text_selection = Some(state);
    }

    fn transcript_drag_area_contains(&self, column: u16, row: u16) -> bool {
        // Include the message box margins, but never borrow a press from another pane.
        let area = self.geometry.transcript_area;
        let pos = Position::new(column, row);
        area.width > 0
            && (area.y..area.bottom()).contains(&row)
            && column < self.width
            && (self.geometry.rail_area.width == 0 || column < self.geometry.rail_area.x)
            && !self.geometry.cue_area.contains(pos)
            && !self.geometry.confirmation_area.contains(pos)
    }

    pub(super) fn selection_cache(&self) -> &ScrollbackCache {
        self.active_subagent_view()
            .map_or(&self.scrollback, |child| &child.scrollback)
    }

    fn sync_selection_cache(&mut self) {
        if self.active_subagent_view().is_some() {
            self.sync_child_scrollback(self.transcript_column_width());
        } else {
            self.sync_scrollback();
        }
    }

    fn selection_scroll(&self) -> usize {
        let height = usize::from(self.geometry.transcript_area.height);
        if self.follow {
            self.transcript_follow_offset(height)
        } else {
            self.scroll
                .min(self.scrollback.total_lines().saturating_sub(height))
        }
    }

    fn selection_slots(&self) -> Vec<ViewportSlot> {
        let height = usize::from(self.geometry.transcript_area.height);
        if let Some(child) = self.active_subagent_view() {
            child.selection_slots(height)
        } else {
            self.transcript_slots(self.selection_scroll(), height)
        }
    }

    pub(super) fn transcript_selection(&self) -> Option<TextSelection> {
        self.text_selection.and_then(|state| state.selection)
    }

    pub(super) fn transcript_hit(
        &self,
        pos: Position,
        slots: &[ViewportSlot],
        state: &TextSelectionState,
    ) -> Option<TextHit> {
        let area = self.geometry.transcript_area;
        let last_row = slots.len().checked_sub(1)?;
        let column = i32::from(pos.x) - i32::from(area.x);
        let cache = self.selection_cache();
        let line = |i| cache.selectable_line(i);
        if let Some((start, end)) = state.pinned {
            let (index, col) = if pos.y < area.y {
                (start, -1)
            } else if pos.y >= area.bottom() {
                (end - 1, i32::MAX)
            } else {
                let row = usize::from(pos.y - area.y).min(last_row);
                let pin_first_row = slots.iter().position(
                    |slot| matches!(slot, ViewportSlot::Header(i) if (start..end).contains(i)),
                );
                match slots[row] {
                    ViewportSlot::Header(i) if (start..end).contains(&i) => (i, column),
                    ViewportSlot::Header(i) if i < start => (start, -1),
                    ViewportSlot::Gap if pin_first_row.is_some_and(|first| row < first) => {
                        (start, -1)
                    }
                    _ => (end - 1, i32::MAX),
                }
            };
            return drag_hit(start..end, index, col, state.anchor, line);
        }
        let rows = content_span(slots)?;
        let (index, column) = if pos.y < area.y {
            state.anchor?;
            (rows.start, -1)
        } else if pos.y >= area.bottom() {
            state.anchor?;
            (rows.end.saturating_sub(1), i32::MAX)
        } else {
            let row = usize::from(pos.y - area.y).min(last_row);
            match slots[row] {
                ViewportSlot::Content(i) => (i, column),
                _ if state.anchor.is_none() => return None,
                _ => (rows.start, -1),
            }
        };
        let mut hit = drag_hit(rows, index, column, state.anchor, line)?;
        // A drag may end over the rail, but crossing the separator alone
        // must not turn the last character into a selection.
        if self.geometry.rail_area.contains(pos)
            && state.anchor.is_some_and(|a| a.point == hit.point)
        {
            hit.edge = state.anchor?.edge;
        }
        Some(hit)
    }

    pub(super) fn update_text_selection(&mut self, column: u16, row: u16) {
        if self.permission_text_selection.is_some() {
            permission_overlay::update_text_selection(self, column, row);
            return;
        }
        if !self.text_selection.is_some_and(|s| s.held) {
            return;
        }
        self.sync_selection_cache();
        let Some(mut state) = self.text_selection else {
            return;
        };
        if state.anchor.is_none() && !self.transcript_drag_area_contains(column, row) {
            return;
        }
        let pos = Position::new(column, row);
        state.pointer = pos;
        let slots = self.selection_slots();
        if let Some(hit) = self.transcript_hit(pos, &slots, &state) {
            let anchor = *state.anchor.get_or_insert(hit);
            state.selection = if hit == anchor
                && hit.edge == Edge::Cell
                && state.started_blank
                && self.pointer_dragged
            {
                Some(TextSelection {
                    anchor: hit.point,
                    head: hit.point,
                })
            } else {
                drag_range(anchor, hit, |i| self.selection_cache().selectable_line(i))
            };
        }
        self.text_selection = Some(state);
    }

    pub(super) fn finish_text_selection(&mut self, column: u16, row: u16, now: Instant) {
        let pos = Position::new(column, row);
        // A stream may have extended the line under an unmoved mouse.
        // Revalidate the highlighted cells without growing the range on release.
        if self
            .text_selection
            .is_some_and(|s| s.held && s.pointer == pos)
        {
            self.sync_selection_cache();
        } else {
            self.update_text_selection(column, row);
        }
        if self.permission_text_selection.is_some() {
            self.finish_permission_selection(pos, now);
            return;
        }
        let Some(mut state) = self.text_selection.filter(|s| s.held) else {
            self.last_text_click = None;
            return;
        };
        state.held = false;
        state.scroll = None;
        let plain_click = !self.pointer_dragged
            && state.selection.is_none()
            && self.permission.is_none()
            && !self
                .geometry
                .header_hits
                .iter()
                .any(|(_, rect)| rect.contains(pos));
        if let Some(hit) = state.anchor.filter(|a| plain_click && a.edge == Edge::Cell) {
            let count = self.count_click(
                pos,
                ClickTarget::Transcript(hit.point, state.generation),
                now,
            );
            if count >= 2 {
                let cache = self.selection_cache();
                let (start, end) = state.pinned.unwrap_or((0, cache.total_lines()));
                // A word boundary can join gutter padding to a real source space.
                let cell = TextSelection {
                    anchor: hit.point,
                    head: hit.point,
                };
                if count != 2 || cache.selected_cells(cell, hit.point.line).next().is_some() {
                    state.selection =
                        click_selection(hit.point, count, start..end, |i| cache.selectable_line(i));
                }
            }
        } else {
            self.last_text_click = None;
        }
        let Some(text) = state
            .selection
            .and_then(|range| self.selection_cache().selected_text(range))
            .filter(|text| !text.is_empty())
        else {
            self.text_selection = None;
            return;
        };
        self.text_selection = Some(state);
        self.spawn_copy(CopyKind::Selection, text);
    }

    fn finish_permission_selection(&mut self, pos: Position, now: Instant) {
        if let Some(state) = self.permission_text_selection.as_mut() {
            state.held = false;
        }
        // Footer double-clicks are actions. Only the review body owns text clicks.
        let body = self
            .geometry
            .card_layout
            .as_ref()
            .is_some_and(|layout| layout.body.contains(pos));
        let hit = self
            .permission_text_selection
            .as_ref()
            .filter(|s| body && !self.pointer_dragged && s.selection.is_none())
            .and_then(|s| s.anchor)
            .filter(|hit| hit.edge == Edge::Cell);
        if let Some(hit) = hit {
            let count = self.count_click(pos, ClickTarget::Permission(hit.point), now);
            if count >= 2 {
                if let Some(state) = self.permission_text_selection.as_mut() {
                    state.selection =
                        click_selection(hit.point, count, 0..state.lines.len(), |i| {
                            state.lines.get(i)?.as_ref()
                        });
                }
            }
        } else {
            self.last_text_click = None;
        }
        if self
            .permission_text_selection
            .as_ref()
            .is_some_and(|s| s.selection.is_none())
        {
            self.permission_text_selection = None;
        }
    }

    fn scroll_direction(&self, pos: Position) -> i32 {
        let area = self.geometry.transcript_area;
        if area.width == 0
            || (self.geometry.rail_area.width > 0 && pos.x >= self.geometry.rail_area.x)
        {
            return 0;
        }
        let top = if self.active_subagent_view().is_some() {
            1
        } else {
            self.sticky_header_rows_at(self.selection_scroll(), usize::from(area.height))
        };
        let content_top = area.y.saturating_add(top as u16);
        let content_bottom = area.bottom().saturating_sub(1);
        if content_top.saturating_add(1) >= content_bottom {
            return 0;
        }
        if pos.y <= content_top {
            -1
        } else if pos.y >= content_bottom {
            1
        } else {
            0
        }
    }

    pub(super) fn track_drag_scroll(&mut self, pos: Position, now: Instant) {
        let direction = self.scroll_direction(pos);
        if let Some(state) = self.text_selection.as_mut() {
            state.scroll = if direction != 0
                && state.held
                && state.anchor.is_some()
                && state.pinned.is_none()
                && pos.y != state.press_row
                && self.permission.is_none()
            {
                Some((pos, state.scroll.map_or(now, |(_, last)| last)))
            } else {
                None
            };
        }
    }

    pub(super) fn tick_drag_scroll(&mut self, now: Instant) {
        let Some((pos, last)) = self.text_selection.and_then(|state| state.scroll) else {
            return;
        };
        if self.permission.is_some()
            || self.modal_overlay_open()
            || self.modal_card_open()
            || self.slash_card_open()
            || self.mention_card_open()
            || self.rail_press
        {
            self.text_selection = None;
            return;
        }
        if now.saturating_duration_since(last) < Duration::from_millis(70) {
            return;
        }
        let direction = self.scroll_direction(pos);
        let before = self.selection_slots();
        if direction != 0 {
            if self.active_subagent_view().is_some() {
                self.scroll_subagent_view(direction);
            } else {
                self.scroll_by(direction);
            }
        }
        let changed = self.selection_slots() != before;
        if let Some(state) = self.text_selection.as_mut() {
            state.scroll = changed.then_some((pos, now));
        }
        if changed {
            self.update_text_selection(pos.x, pos.y);
            self.dirty = true;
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
