use super::*;

impl TuiView {
    pub(super) fn painted_column_width(&self) -> usize {
        self.frame_stack_cols.unwrap_or_else(|| self.content_cols())
    }

    pub(super) fn sync_scrollback(&mut self) {
        let width = self.painted_column_width();
        let keep_visible = if self.scrollback.session_epoch() == Some(self.session_epoch) {
            self.scrollback
                .keep_visible_members(self.selection, self.anchor.as_ref())
        } else {
            HashSet::new()
        };
        let old_targets = self.scrollback.interactive_targets();
        let units = scan_activity(self.transcript.entries());
        let mapping = self.activity_state.reconcile(
            &self.activity_units,
            &units,
            self.transcript.entries(),
            &keep_visible,
        );
        self.activity_units = units;
        if let Some(selected) = self.selection {
            self.selection = Some(mapping.get(&selected).copied().unwrap_or(selected));
        }
        if let Some(anchor) = &mut self.anchor {
            if let Some(mapped) = mapping.get(&anchor.target) {
                anchor.target = *mapped;
                anchor.visual = None;
            } else if let InteractionTarget::Member(id) = anchor.target {
                if let Some(group_id) = group_id_of(&self.activity_units, id) {
                    if !self.activity_state.expanded(group_id) {
                        anchor.target = InteractionTarget::GroupHeader(group_id);
                        anchor.point = AnchorPoint::Header;
                        anchor.visual = None;
                    }
                }
            }
        }
        self.scrollback.sync_activity(
            &self.transcript,
            width,
            Some(&self.cwd),
            &self.activity_units,
            &self.activity_state,
            self.session_epoch,
        );
        let new_targets = self.scrollback.interactive_targets();
        self.selection = resolved_selection(
            self.selection,
            &self.activity_units,
            &old_targets,
            &new_targets,
        );
        if let Some(anchor) = self.anchor {
            if !self.follow {
                let resolved = self.scrollback.resolve(&self.transcript, &anchor);
                let max = self
                    .scrollback
                    .total_lines()
                    .saturating_sub(self.page.max(1) as usize);
                self.scroll = resolved.min(max);
            }
        }
        if self
            .text_selection
            .is_some_and(|state| state.generation != self.scrollback.generation())
        {
            self.text_selection = None;
        }
        self.last_total = self.scrollback.total_lines();
    }

    pub(super) fn visible_transcript_lines(
        &self,
        offset: usize,
        height: usize,
    ) -> Vec<Line<'static>> {
        let width = self.painted_column_width();
        let mut highlighted = false;
        self.scrollback
            .visible_painted(offset, height)
            .into_iter()
            .enumerate()
            .map(|(row, line)| {
                let selected = self.focus == Focus::Scrollback
                    && self.selection.is_some_and(|selected| {
                        self.scrollback
                            .line_hit(offset.saturating_add(row))
                            .is_some_and(|hit| hit.target == selected && hit.interactive_header)
                    });
                let rendered = paint_entry_line(
                    line.clone(),
                    width,
                    self.animation_tick,
                    self.turn_status.animation_tick(),
                    self.turn_status.streaming_reply_active(),
                    selected,
                    self.theme,
                );
                if selected && !highlighted {
                    highlighted = true;
                    highlight_selected_line(rendered, width)
                } else {
                    rendered
                }
            })
            .collect()
    }

    pub(super) fn message_selection_box_cells(
        &self,
        offset: usize,
        height: usize,
        transcript: Rect,
    ) -> Vec<(u16, u16, &'static str)> {
        const V: &str = "│";
        const TL: &str = "╭";
        const TR: &str = "╮";
        const BL: &str = "╰";
        const BR: &str = "╯";

        if self.focus != Focus::Scrollback {
            return Vec::new();
        }
        if outer_hpad(self.width) == 0 {
            return Vec::new();
        }
        let Some(InteractionTarget::Member(id)) = self.selection else {
            return Vec::new();
        };
        if !matches!(
            self.transcript.entry(id),
            Some(TranscriptEntry::User { .. } | TranscriptEntry::Assistant { .. })
        ) {
            return Vec::new();
        }
        let selection = InteractionTarget::Member(id);
        let rows: Vec<usize> = (0..height)
            .filter(|&row| {
                self.scrollback
                    .line_hit(offset.saturating_add(row))
                    .is_some_and(|hit| hit.target == selection)
            })
            .collect();
        let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
            return Vec::new();
        };

        let continues_above = first == 0
            && offset > 0
            && self
                .scrollback
                .line_hit(offset - 1)
                .is_some_and(|hit| hit.target == selection);
        let continues_below = last + 1 == height
            && self
                .scrollback
                .line_hit(offset.saturating_add(height))
                .is_some_and(|hit| hit.target == selection);

        let left_x = 0u16;
        let right_x = self.width.saturating_sub(1);
        let mut cells = Vec::new();
        for row in first..=last {
            let y = transcript.y.saturating_add(row as u16);
            cells.push((left_x, y, V));
            cells.push((right_x, y, V));
        }
        let first_y = transcript.y.saturating_add(first as u16);
        let last_y = transcript.y.saturating_add(last as u16);
        if !continues_above && first_y > 0 {
            let y = first_y - 1;
            cells.push((left_x, y, TL));
            cells.push((right_x, y, TR));
        }
        if !continues_below {
            let y = last_y.saturating_add(1);
            cells.push((left_x, y, BL));
            cells.push((right_x, y, BR));
        }
        cells
    }

    pub(super) fn selection_highlights(
        &self,
        offset: usize,
        height: usize,
    ) -> Vec<(usize, std::ops::Range<usize>)> {
        let Some(state) = self.text_selection.filter(|state| state.dragging) else {
            return Vec::new();
        };
        (0..height)
            .filter_map(|row| {
                self.scrollback
                    .selected_cells(state.selection, offset.saturating_add(row))
                    .map(|cells| (row, cells))
            })
            .collect()
    }

    pub(super) fn rebuild_hits(&mut self, offset: usize, height: usize) {
        self.geometry.header_hits.clear();
        self.geometry.body_hits.clear();
        let area = self.geometry.transcript_area;
        for row in 0..height {
            let Some(hit) = self.scrollback.line_hit(offset.saturating_add(row)) else {
                continue;
            };
            if !hit.interactive {
                continue;
            }
            let Some(rect) = self.clip_rail_hit(Rect {
                x: 0,
                y: area.y.saturating_add(row as u16),
                width: self.width.max(1),
                height: 1,
            }) else {
                continue;
            };
            if hit.interactive_header {
                self.geometry.header_hits.push((hit.target, rect));
            } else {
                self.geometry.body_hits.push((hit.target, rect));
            }
        }
        self.push_message_box_corner_hits(offset, height);
    }

    pub(super) fn push_message_box_corner_hits(&mut self, offset: usize, height: usize) {
        let mut ordered = Vec::new();
        if let Some(target) = self.selection {
            if self.is_boxed_message(target) {
                ordered.push(target);
            }
        }
        for row in 0..height {
            let Some(hit) = self.scrollback.line_hit(offset.saturating_add(row)) else {
                continue;
            };
            if !hit.interactive || !self.is_boxed_message(hit.target) {
                continue;
            }
            if !ordered.contains(&hit.target) {
                ordered.push(hit.target);
            }
        }
        for target in ordered {
            self.push_corners_for_target(target, offset, height);
        }
    }

    pub(super) fn is_boxed_message(&self, target: InteractionTarget) -> bool {
        let InteractionTarget::Member(id) = target else {
            return false;
        };
        matches!(
            self.transcript.entry(id),
            Some(TranscriptEntry::User { .. } | TranscriptEntry::Assistant { .. })
        )
    }

    pub(super) fn push_corners_for_target(
        &mut self,
        target: InteractionTarget,
        offset: usize,
        height: usize,
    ) {
        let rows: Vec<usize> = (0..height)
            .filter(|&row| {
                self.scrollback
                    .line_hit(offset.saturating_add(row))
                    .is_some_and(|hit| hit.target == target)
            })
            .collect();
        let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
            return;
        };
        let area = self.geometry.transcript_area;
        if first > 0 {
            let above = first - 1;
            if self
                .scrollback
                .line_hit(offset.saturating_add(above))
                .is_none()
            {
                self.push_body_hit_row(area.y.saturating_add(above as u16), target);
            }
        } else if area.y > 0 {
            self.push_body_hit_row(area.y - 1, target);
        }
        if last + 1 < height {
            let below = last + 1;
            if self
                .scrollback
                .line_hit(offset.saturating_add(below))
                .is_none()
            {
                self.push_body_hit_row(area.y.saturating_add(below as u16), target);
            }
        }
    }

    pub(super) fn push_body_hit_row(&mut self, y: u16, target: InteractionTarget) {
        if self.hit_row_blocked(y) {
            return;
        }
        let Some(rect) = self.clip_rail_hit(Rect {
            x: 0,
            y,
            width: self.width.max(1),
            height: 1,
        }) else {
            return;
        };
        self.geometry.body_hits.push((target, rect));
    }

    /// Transcript hits must not extend into the rail. Rows outside the rail
    /// keep the full terminal width, including the message-box corners.
    fn clip_rail_hit(&self, rect: Rect) -> Option<Rect> {
        let rail = self.geometry.rail_area;
        if rail.width == 0 || rail.height == 0 || rect.y < rail.y || rect.y >= rail.bottom() {
            return Some(rect);
        }
        if rect.x >= rail.x && rect.x < rail.right() {
            return None;
        }
        if rect.right() > rail.x && rect.x < rail.x {
            let width = rail.x.saturating_sub(rect.x);
            if width == 0 {
                return None;
            }
            return Some(Rect { width, ..rect });
        }
        Some(rect)
    }

    pub(super) fn hit_row_blocked(&self, y: u16) -> bool {
        let pos = Position::new(0, y);
        if self.geometry.input_area.height > 0 && self.geometry.input_area.contains(pos) {
            return true;
        }
        if self.geometry.cue_area.height > 0 && self.geometry.cue_area.contains(pos) {
            return true;
        }
        if self.geometry.confirmation_area.height > 0
            && self.geometry.confirmation_area.contains(pos)
        {
            return true;
        }
        let header_row = outer_vpad(self.height);
        y == header_row && self.geometry.transcript_area.y > header_row
    }
}
