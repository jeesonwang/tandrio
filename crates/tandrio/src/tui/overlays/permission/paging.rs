//! Page keys consume one committed viewport. Only a collapsed edit at the
//! boundary hands the event to the transcript.
use super::*;
use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommandPage {
    pub(crate) visible: Range<usize>,
    pub(crate) index: usize,
    pub(crate) total: usize,
    pub(crate) more: bool,
}

// Offsets are in the complete body, even while the viewport pins a grant
// directly below a non-final page of the command.
pub(crate) struct CommandViewport {
    pub(crate) lines: usize,
    pub(crate) height: usize,
    pub(crate) viewport: usize,
}

impl CommandViewport {
    pub(crate) fn step(&self, first: usize, len: usize, direction: i32, by_page: bool) -> usize {
        // Wheel movement follows the complete body, including intermediate
        // views with fewer command rows and more of the following scope.
        if !by_page {
            return if direction < 0 {
                first.saturating_sub(1)
            } else if first.saturating_add(self.viewport) < len {
                first + 1
            } else {
                first
            };
        }
        let last = (self.lines - 1) / self.height * self.height;
        if first >= self.lines {
            if direction < 0 {
                return if first == self.lines {
                    last
                } else {
                    first.saturating_sub(self.viewport).max(self.lines)
                };
            }
            return first
                .saturating_add(self.viewport)
                .min(len.saturating_sub(self.viewport).max(self.lines));
        }
        // A wheel-scrolled viewport may straddle pages, including a short
        // last page. Use exactly the page number shown in the heading.
        let Some(page) = command_page(self.lines, self.height, first) else {
            return first;
        };
        if direction < 0 {
            return page.index.saturating_sub(2) * self.height;
        }
        if page.more {
            return page.index * self.height;
        }
        if len - self.lines > self.viewport - (self.lines - first) {
            self.lines
        } else {
            first
        }
    }
}

pub(crate) fn command_page(lines: usize, height: usize, first: usize) -> Option<CommandPage> {
    if height == 0 || lines <= height {
        return None;
    }
    let total = lines.div_ceil(height);
    let start = first.min(lines - 1);
    let end = start.saturating_add(height).min(lines);
    let more = end < lines;
    Some(CommandPage {
        visible: start..end,
        index: if more { start / height + 1 } else { total },
        total,
        more,
    })
}

pub(crate) fn anchor_row(rows: &[ApprovalRow], anchor: ApprovalAnchor) -> Option<usize> {
    rows.iter().position(|r| {
        r.part == anchor.part
            && r.source
                .as_ref()
                .is_some_and(|range| range.contains(&anchor.byte) || range.start == anchor.byte)
    })
}

pub(crate) fn set_approval_expanded(view: &mut TuiView, expanded: bool) {
    let Some(state) = view.permission.as_mut() else {
        return;
    };
    if expanded == state.expanded {
        return;
    }
    if expanded {
        state.collapsed_anchor = state.body_anchor.take();
    } else {
        state.body_anchor = state.collapsed_anchor.take();
    }
    state.expanded = expanded;
    state.body_scroll = 0;
    view.invalidate_approval_layout();
}

pub(super) fn page_approval(view: &mut TuiView, direction: i32) {
    let Some(state) = view.permission.as_ref() else {
        return;
    };
    let Some(len) = view.painted_approval_body_len() else {
        return;
    };
    let visible = page(view);
    if state.edit_preview
        && !state.expanded
        && (if direction < 0 {
            state.body_scroll == 0
        } else {
            state.body_scroll.saturating_add(visible) >= len
        })
    {
        let step = view.transcript_page_step();
        scroll_preview_or_body(view, direction * step);
    } else if let Some(next) = view.approval_scroll_target(direction, true) {
        view.invalidate_permission_input();
        view.permission_text_selection = None;
        if let Some(state) = view.permission.as_mut() {
            state.scroll_body_to(next);
        }
    } else {
        scroll(view, direction * visible as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval8c_page_math() {
        assert!(command_page(3, 0, 0).is_none());
        assert!(command_page(0, 1, 0).is_none());
        assert!(command_page(3, 3, 1).is_none());
        assert_eq!(command_page(3, 1, 1).unwrap().index, 2);
        assert_eq!(
            command_page(4, 3, 0).unwrap(),
            CommandPage {
                visible: 0..3,
                index: 1,
                total: 2,
                more: true
            }
        );
        assert_eq!(command_page(4, 3, 1).unwrap().index, 2);
        assert_eq!(
            command_page(4, 3, usize::MAX).unwrap(),
            CommandPage {
                visible: 3..4,
                index: 2,
                total: 2,
                more: false
            }
        );
    }
}
