use super::super::card::ScreenLayout;
use super::*;

pub(super) struct PresentedSelection {
    index: usize,
    prompt_id: String,
    since: Instant,
}

pub(super) struct QueuePresentation {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) row_hits: Vec<(usize, Rect)>,
}

impl TuiView {
    pub(super) fn commit_queue_selection(&mut self, row_hits: &[(usize, Rect)]) {
        let selected = self
            .overlays
            .queue
            .as_ref()
            .filter(|_| self.overlays.queue_focused() && !self.modal_card_open())
            .map(|pane| pane.selected)
            .filter(|index| row_hits.iter().any(|(idx, _)| idx == index))
            .filter(|_| self.queue_actions_visible());
        let Some(index) = selected else {
            self.geometry.queue_selection = None;
            return;
        };
        let prompt_id = &self.queued[index].prompt_id;
        // Keep the original timestamp across unrelated animation frames.
        if self
            .geometry
            .queue_selection
            .as_ref()
            .is_none_or(|old| old.index != index || old.prompt_id != *prompt_id)
        {
            self.geometry.queue_selection = Some(PresentedSelection {
                index,
                prompt_id: prompt_id.clone(),
                since: Instant::now(),
            });
        }
    }

    pub(super) fn queue_selection_presented_at(&self, captured_at: Instant) -> bool {
        let Some(painted) = &self.geometry.queue_selection else {
            return false;
        };
        captured_at >= painted.since
            && self
                .overlays
                .queue
                .as_ref()
                .is_some_and(|pane| pane.selected == painted.index)
            && self
                .queued
                .get(painted.index)
                .is_some_and(|row| row.prompt_id == painted.prompt_id)
    }

    pub(super) fn prepare_queue_list(&mut self, screen: &ScreenLayout) -> QueuePresentation {
        let mut queue_list_lines = Vec::new();
        let mut queue_row_hits = Vec::new();
        if self.overlays.queue_painted() {
            let visible = queue_overlay::visible_item_count(
                self.queued.len(),
                self.overlays.queue_focused(),
                screen.queue_list.height,
            );
            let prev = self.overlays.queue_visible;
            if screen.queue_list.height == 0 {
                self.overlays.queue_scroll = 0;
                self.overlays.queue_visible = 0;
            } else {
                let scroll = self.overlays.queue_scroll;
                let selected = self.overlays.queue.as_ref().map(|pane| pane.selected);
                let grew_from_zero = prev == 0 && visible > 0;
                // Shrink reveals only a row that was inside the previous window.
                let dropped = visible < prev
                    && selected.is_some_and(|idx| {
                        let in_prev = idx >= scroll && idx < scroll.saturating_add(prev);
                        let in_next = idx >= scroll && idx < scroll.saturating_add(visible);
                        in_prev && !in_next
                    });
                self.overlays.queue_visible = visible;
                if grew_from_zero || dropped {
                    self.overlays.reveal_queue();
                }
                self.overlays.queue_scroll = queue_overlay::clamp_queue_scroll(
                    self.queued.len(),
                    visible,
                    self.overlays.queue_scroll,
                );
            }
        }
        if self.overlays.queue_painted() && screen.queue_list.height > 0 {
            if let Some(overlay) = self.overlays.queue.as_ref() {
                let n = self.queued.len();
                let selected = if n == 0 {
                    0
                } else {
                    overlay.selected.min(n - 1)
                };
                let palette = queue_palette(self.theme);
                let scroll = self.overlays.queue_scroll;
                queue_list_lines = queue_overlay::render_list_in(
                    &self.queued,
                    screen.queue_list,
                    queue_overlay::QueueListInteraction {
                        focused: overlay.focused,
                        selected,
                        show_review_hint: self.queue_review_available(),
                    },
                    scroll,
                    self.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
                    palette,
                );
                // The list has one header row, then exactly queue_visible message rows.
                // Track positions directly so hits do not depend on decoration characters.
                for item_ordinal in 0..self.overlays.queue_visible {
                    let y = screen.queue_list.y.saturating_add(1 + item_ordinal as u16);
                    if y >= screen.queue_list.bottom() {
                        break;
                    }
                    queue_row_hits.push((
                        scroll.saturating_add(item_ordinal),
                        Rect {
                            x: screen.queue_list.x,
                            y,
                            width: screen.queue_list.width,
                            height: 1,
                        },
                    ));
                }
            }
        }
        QueuePresentation {
            lines: queue_list_lines,
            row_hits: queue_row_hits,
        }
    }
}
