use super::super::card::ScreenLayout;
use super::*;

pub(super) struct QueuePresentation {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) row_hits: Vec<(usize, Rect)>,
}

impl TuiView {
    pub(super) fn prepare_queue_list(&mut self, screen: &ScreenLayout) -> QueuePresentation {
        let mut queue_list_lines = Vec::new();
        let mut queue_row_hits = Vec::new();
        if self.overlays.queue_painted() {
            let planned = self.queued.len().min(queue_overlay::QUEUE_WINDOW);
            let visible = queue_overlay::visible_item_count(planned, screen.queue_list.height);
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
                queue_list_lines = queue_overlay::render_list(
                    &self.queued,
                    screen.queue_list.width as usize,
                    overlay.focused,
                    selected,
                    scroll,
                    self.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
                    palette,
                );
                let height = screen.queue_list.height as usize;
                if queue_list_lines.len() > height {
                    queue_list_lines.truncate(height);
                }
                let mut item_ordinal = 0usize;
                for (line_index, line) in queue_list_lines.iter().enumerate() {
                    if !queue_line_is_item(line) {
                        continue;
                    }
                    let y = screen.queue_list.y.saturating_add(line_index as u16);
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
                    item_ordinal += 1;
                }
            }
        }
        QueuePresentation {
            lines: queue_list_lines,
            row_hits: queue_row_hits,
        }
    }
}
