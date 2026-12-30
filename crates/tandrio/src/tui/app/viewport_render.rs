use super::super::sticky::{
    header_rows, prompts_from_user_spans, viewport_slots, PromptDescriptor, ViewportSlot,
};
use super::*;

impl TuiView {
    pub(super) fn transcript_column_width(&self) -> usize {
        let stack = self.painted_column_width();
        stack
            .saturating_sub(usize::from(stack < self.content_cols()))
            .max(1)
    }

    pub(super) fn first_content_line(&self, scroll: usize, page: usize) -> Option<usize> {
        self.transcript_slots(scroll, page)
            .into_iter()
            .find_map(|slot| match slot {
                ViewportSlot::Content(line) => Some(line),
                _ => None,
            })
    }

    pub(super) fn restore_visible_anchor(&mut self, anchor: ScrollAnchor, page: usize) {
        let line = self.scrollback.resolve(&self.transcript, &anchor);
        self.scroll = super::super::sticky::scroll_to_uncover(line, page, &self.sticky_prompts())
            .min(self.scrollback.total_lines().saturating_sub(page));
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    pub(super) fn painted_column_width(&self) -> usize {
        self.frame_stack_cols.unwrap_or_else(|| self.content_cols())
    }

    pub(super) fn sticky_prompts(&self) -> Vec<PromptDescriptor> {
        prompts_from_user_spans(&self.scrollback.user_prompt_spans())
    }

    pub(super) fn transcript_slots(&self, scroll: usize, page: usize) -> Vec<ViewportSlot> {
        viewport_slots(scroll, page, &self.sticky_prompts())
    }

    pub(super) fn sticky_header_rows_at(&self, scroll: usize, page: usize) -> usize {
        header_rows(scroll, page, &self.sticky_prompts())
    }

    pub(super) fn sync_scrollback(&mut self) {
        self.sync_scrollback_at_width(self.transcript_column_width());
    }

    pub(super) fn sync_scrollback_at_width(&mut self, width: usize) {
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
                    if !self.activity_state.expanded(group_id)
                        && self
                            .transcript
                            .entry(id)
                            .and_then(TranscriptEntry::activity_collapsed)
                            == Some(true)
                    {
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
        if self.subagent_view_stack.is_empty() {
            TextSelectionState::reconcile(&mut self.text_selection, &self.scrollback);
            TextClick::reconcile(&mut self.last_text_click, &self.scrollback);
        }
        self.last_total = self.scrollback.total_lines();
    }

    pub(super) fn visible_transcript_lines(&self, slots: &[ViewportSlot]) -> Vec<Line<'static>> {
        let width = self.transcript_column_width();
        let mut highlighted = false;
        slots
            .iter()
            .map(|slot| {
                let Some(index) = slot.line() else {
                    return pad_line_to_width(Line::default(), width);
                };
                let Some(line) = self.scrollback.painted_line(index) else {
                    return pad_line_to_width(Line::default(), width);
                };
                let selected = self.focus == Focus::Scrollback
                    && self.selection.is_some_and(|selected| {
                        self.scrollback
                            .line_hit(index)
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
                    highlight_selected_line(self.theme, rendered, width)
                } else {
                    rendered
                }
            })
            .collect()
    }

    pub(super) fn message_selection_box_cells(
        &self,
        slots: &[ViewportSlot],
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
        let same = |index: usize| {
            self.scrollback
                .line_hit(index)
                .is_some_and(|hit| hit.target == selection)
        };
        let rows: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter(|&(_, slot)| slot.line().is_some_and(same))
            .map(|(row, _)| row)
            .collect();
        let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
            return Vec::new();
        };

        let continues_above = first == 0
            && slots
                .first()
                .and_then(|slot| slot.line())
                .is_some_and(|index| index > 0 && same(index - 1));
        let continues_below = last + 1 == slots.len()
            && slots
                .get(last)
                .and_then(|slot| slot.line())
                .is_some_and(|index| same(index + 1));

        let left_x = 0u16;
        let right_x = if self.painted_column_width() < self.content_cols() {
            transcript.right()
        } else {
            self.width.saturating_sub(1)
        };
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
        slots: &[ViewportSlot],
    ) -> Vec<(usize, std::ops::Range<usize>)> {
        let Some(selection) = self.transcript_selection() else {
            return Vec::new();
        };
        slots
            .iter()
            .enumerate()
            .filter_map(|(row, slot)| slot.line().map(|index| (row, index)))
            .flat_map(|(row, index)| {
                self.selection_cache()
                    .selected_cells(selection, index)
                    .map(move |cells| (row, cells))
            })
            .collect()
    }

    pub(super) fn rebuild_hits(&mut self, offset: usize, height: usize) {
        self.geometry.header_hits.clear();
        self.geometry.body_hits.clear();
        let slots = self.transcript_slots(offset, height);
        let area = self.geometry.transcript_area;
        for (row, slot) in slots.iter().copied().enumerate() {
            let Some(index) = slot.line() else {
                continue;
            };
            let Some(hit) = self.scrollback.line_hit(index) else {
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
        self.push_message_box_corner_hits(&slots);
    }

    pub(super) fn push_message_box_corner_hits(&mut self, slots: &[ViewportSlot]) {
        let mut ordered = Vec::new();
        if let Some(target) = self.selection {
            if self.is_boxed_message(target) {
                ordered.push(target);
            }
        }
        for slot in slots {
            let Some(index) = slot.line() else {
                continue;
            };
            let Some(hit) = self.scrollback.line_hit(index) else {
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
            self.push_corners_for_target(target, slots);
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
        slots: &[ViewportSlot],
    ) {
        let rows: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter_map(|(row, slot)| {
                let index = slot.line()?;
                self.scrollback
                    .line_hit(index)
                    .filter(|hit| hit.target == target)
                    .map(|_| row)
            })
            .collect();
        let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
            return;
        };
        let area = self.geometry.transcript_area;
        let same = |index: usize| {
            self.scrollback
                .line_hit(index)
                .is_some_and(|hit| hit.target == target)
        };
        let above_clear = first > 0 && !slots[first - 1].line().is_some_and(same);
        let below_clear = last + 1 < slots.len() && !slots[last + 1].line().is_some_and(same);
        let cap_above = first == 0 && area.y > 0;
        if above_clear {
            self.push_body_hit_row(area.y.saturating_add((first - 1) as u16), target);
        } else if cap_above {
            self.push_body_hit_row(area.y - 1, target);
        }
        if below_clear {
            self.push_body_hit_row(area.y.saturating_add((last + 1) as u16), target);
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
    pub(super) fn clip_rail_hit(&self, rect: Rect) -> Option<Rect> {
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
