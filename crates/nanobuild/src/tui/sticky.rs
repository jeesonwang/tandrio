//! Pinned user prompt above a long reply.
//!
//! A header of `H` rows paints above content that starts at `scroll + H`, so the
//! bottom line stays `scroll + page - 1`.

/// One user message in virtual line space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PromptDescriptor {
    /// Index into the prompt list passed to [`compute_sticky_layout`].
    pub entry_idx: usize,
    /// First virtual line of the prompt.
    pub y_virtual: usize,
    /// Wrapped line count, without the gap that follows the message.
    pub full_height: u16,
    /// Collapsed pin height in rows.
    pub min_height: u16,
    pub sticky: bool,
}

/// A prompt drawn in the pin, possibly clipped while the next prompt pushes it off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RenderedPrompt {
    pub entry_idx: usize,
    pub render_height: u16,
    pub clip_top: u16,
}

impl RenderedPrompt {
    pub(crate) fn visible_height(self) -> u16 {
        self.render_height.saturating_sub(self.clip_top)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StickyHeaderLayout {
    pub pushed: Option<RenderedPrompt>,
    pub pinned: Option<RenderedPrompt>,
}

/// Blank row under a resting pin so the question does not sit on the reply.
const HEADER_CONTENT_GAP: u16 = 1;

impl StickyHeaderLayout {
    fn header_content_height(self) -> u16 {
        let pushed = self.pushed.map_or(0, RenderedPrompt::visible_height);
        let pinned = self.pinned.map_or(0, RenderedPrompt::visible_height);
        let between = u16::from(pushed > 0 && pinned > 0);
        pushed + between + pinned
    }

    /// Rows occupied at the top of the viewport, including the gap under a resting pin.
    /// A push-only header has no trailing gap, so content scroll stays continuous.
    pub(crate) fn header_screen_rows(self) -> u16 {
        if self.pushed.is_none() && self.pinned.is_none() {
            return 0;
        }
        if self.pushed.is_some() && self.pinned.is_none() {
            return self.header_content_height();
        }
        self.header_content_height() + HEADER_CONTENT_GAP
    }

    pub(crate) fn scroll_for_content(self, scroll_offset: usize) -> usize {
        scroll_offset + usize::from(self.header_screen_rows())
    }

    fn gap_between(self) -> bool {
        self.pushed.is_some() && self.pinned.is_some()
    }
}

/// `prompts` is sorted by `y_virtual`. The pin is the last sticky prompt with
/// `y_virtual < scroll`. Height shrinks one row per scrolled row until `min_height`.
pub(crate) fn compute_sticky_layout(
    scroll_offset: usize,
    viewport_height: u16,
    prompts: &[PromptDescriptor],
) -> StickyHeaderLayout {
    if prompts.is_empty() || scroll_offset == 0 || viewport_height == 0 {
        return StickyHeaderLayout::default();
    }

    let Some(pinned_idx) = prompts
        .iter()
        .rposition(|prompt| prompt.sticky && prompt.y_virtual < scroll_offset)
    else {
        return StickyHeaderLayout::default();
    };
    let Some(pinned_prompt) = prompts.get(pinned_idx) else {
        return StickyHeaderLayout::default();
    };

    let render_height = render_height(pinned_prompt, scroll_offset, viewport_height);
    let next_prompt = prompts.get(pinned_idx + 1).and_then(|next| {
        let naive_row = next.y_virtual.saturating_sub(scroll_offset);
        let header_with_gap = usize::from(render_height + HEADER_CONTENT_GAP);
        (naive_row <= header_with_gap).then_some((next, naive_row))
    });

    match next_prompt {
        Some((_next, 0)) => StickyHeaderLayout::default(),
        Some((_next, naive_row)) => {
            let pushed_visible = u16::try_from(naive_row)
                .unwrap_or(u16::MAX)
                .saturating_sub(1);
            if pushed_visible == 0 {
                return StickyHeaderLayout::default();
            }
            let pushed_render_height = pinned_prompt.full_height.min(render_height);
            StickyHeaderLayout {
                pushed: Some(RenderedPrompt {
                    entry_idx: pinned_prompt.entry_idx,
                    render_height: pushed_render_height,
                    clip_top: pushed_render_height.saturating_sub(pushed_visible),
                }),
                pinned: None,
            }
        }
        None => StickyHeaderLayout {
            pushed: None,
            pinned: Some(RenderedPrompt {
                entry_idx: pinned_prompt.entry_idx,
                render_height,
                clip_top: 0,
            }),
        },
    }
}

fn render_height(prompt: &PromptDescriptor, scroll_offset: usize, viewport_height: u16) -> u16 {
    let scroll_past = scroll_offset
        .saturating_sub(prompt.y_virtual)
        .min(usize::from(u16::MAX)) as u16;
    let height = prompt.full_height.saturating_sub(scroll_past);
    let min_height = prompt.min_height.max(1).min(prompt.full_height.max(1));
    height.max(min_height).min(viewport_height)
}

/// What one viewport row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewportSlot {
    /// A line of the pinned or pushed question. `usize` is the scrollback line.
    Header(usize),
    Gap,
    /// A normal transcript line.
    Content(usize),
}

impl ViewportSlot {
    pub(crate) fn line(self) -> Option<usize> {
        match self {
            Self::Header(index) | Self::Content(index) => Some(index),
            Self::Gap => None,
        }
    }
}

pub(crate) fn prompts_from_user_spans(spans: &[(usize, usize)]) -> Vec<PromptDescriptor> {
    spans
        .iter()
        .enumerate()
        .filter_map(|(entry_idx, &(y_virtual, height))| {
            let full_height = u16::try_from(height).unwrap_or(u16::MAX);
            if full_height == 0 {
                return None;
            }
            Some(PromptDescriptor {
                entry_idx,
                y_virtual,
                full_height,
                min_height: 1,
                sticky: true,
            })
        })
        .collect()
}

/// Header rows for `scroll`, or 0 when the pin would cover the whole page.
pub(crate) fn header_rows(scroll: usize, page: usize, prompts: &[PromptDescriptor]) -> usize {
    if page < 3 {
        return 0;
    }
    let viewport = u16::try_from(page).unwrap_or(u16::MAX);
    let header = usize::from(compute_sticky_layout(scroll, viewport, prompts).header_screen_rows());
    if header == 0 || header >= page {
        0
    } else {
        header
    }
}

/// One slot per viewport row. The last slot is content line `scroll + page - 1`.
pub(crate) fn viewport_slots(
    scroll: usize,
    page: usize,
    prompts: &[PromptDescriptor],
) -> Vec<ViewportSlot> {
    if page == 0 {
        return Vec::new();
    }
    let contiguous = |origin| {
        (0..page)
            .map(|row| ViewportSlot::Content(origin + row))
            .collect()
    };
    if page < 3 {
        return contiguous(scroll);
    }
    let viewport = u16::try_from(page).unwrap_or(u16::MAX);
    let layout = compute_sticky_layout(scroll, viewport, prompts);
    let header = usize::from(layout.header_screen_rows());
    if header == 0 || header >= page {
        return contiguous(scroll);
    }

    let mut rows = Vec::with_capacity(page);
    if let Some(pushed) = layout.pushed {
        push_header_lines(&mut rows, prompts, pushed);
    }
    if layout.gap_between() {
        rows.push(ViewportSlot::Gap);
    }
    if let Some(pinned) = layout.pinned {
        push_header_lines(&mut rows, prompts, pinned);
        rows.push(ViewportSlot::Gap);
    }
    if rows.len() != header || rows.len() >= page {
        return contiguous(scroll);
    }
    let content_scroll = layout.scroll_for_content(scroll);
    for row in 0..(page - rows.len()) {
        rows.push(ViewportSlot::Content(content_scroll + row));
    }
    rows
}

fn push_header_lines(
    rows: &mut Vec<ViewportSlot>,
    prompts: &[PromptDescriptor],
    rendered: RenderedPrompt,
) {
    let Some(prompt) = prompts.get(rendered.entry_idx) else {
        return;
    };
    let start = prompt.y_virtual + usize::from(rendered.clip_top);
    for row in 0..usize::from(rendered.visible_height()) {
        rows.push(ViewportSlot::Header(start + row));
    }
}

/// Scroll so `start` is the first content row, under a pin when one is active.
pub(crate) fn scroll_to_uncover(start: usize, page: usize, prompts: &[PromptDescriptor]) -> usize {
    let mut scroll = start;
    for _ in 0..4 {
        let header = header_rows(scroll, page, prompts);
        if scroll.saturating_add(header) <= start {
            return scroll;
        }
        scroll = start.saturating_sub(header);
    }
    scroll
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompts(spans: &[(usize, usize)]) -> Vec<PromptDescriptor> {
        prompts_from_user_spans(spans)
    }

    #[test]
    fn scroll_zero_does_not_pin() {
        let layout = compute_sticky_layout(0, 24, &prompts(&[(0, 2)]));
        assert_eq!(layout.header_screen_rows(), 0);
    }

    #[test]
    fn a_scrolled_question_collapses_to_one_row_plus_a_gap() {
        let layout = compute_sticky_layout(8, 24, &prompts(&[(0, 4)]));
        let pinned = layout.pinned.expect("pin");
        assert_eq!(pinned.render_height, 1);
        assert_eq!(pinned.clip_top, 0);
        assert_eq!(layout.header_screen_rows(), 2);
        assert_eq!(layout.scroll_for_content(8), 10);
    }

    #[test]
    fn the_bottom_line_stays_on_scroll_plus_page() {
        let prompts = prompts(&[(0, 6), (20, 3)]);
        for scroll in 0..30 {
            let slots = viewport_slots(scroll, 12, &prompts);
            assert_eq!(slots.len(), 12);
            assert_eq!(slots.last().and_then(|slot| slot.line()), Some(scroll + 11));
            let mut seen = Vec::new();
            for slot in &slots {
                if let Some(index) = slot.line() {
                    assert!(
                        !seen.contains(&index),
                        "line {index} repeated at scroll {scroll}: {slots:?}"
                    );
                    seen.push(index);
                }
            }
        }
    }

    #[test]
    fn a_question_aligned_to_the_top_is_not_covered() {
        let slots = viewport_slots(10, 12, &prompts(&[(0, 2), (10, 3)]));
        assert_eq!(slots.first(), Some(&ViewportSlot::Content(10)));
        assert!(slots
            .iter()
            .all(|slot| matches!(slot, ViewportSlot::Content(_))));
    }

    #[test]
    fn the_next_question_pushes_the_pin_off_then_takes_it() {
        let prompts = prompts(&[(0, 4), (12, 4)]);
        let pushing = compute_sticky_layout(10, 24, &prompts);
        assert!(pushing.pushed.is_some());
        assert!(pushing.pinned.is_none());
        assert_eq!(pushing.header_screen_rows(), 1);

        let taken = compute_sticky_layout(13, 24, &prompts);
        assert_eq!(taken.pinned.expect("next pin").entry_idx, 1);
    }

    #[test]
    fn uncover_lands_the_target_on_the_first_content_row() {
        let prompts = prompts(&[(0, 1)]);
        let scroll = scroll_to_uncover(8, 10, &prompts);
        let header = header_rows(scroll, 10, &prompts);
        assert_eq!(scroll + header, 8);
    }

    #[test]
    fn a_short_page_keeps_the_whole_viewport_for_content() {
        let slots = viewport_slots(4, 2, &prompts(&[(0, 1)]));
        assert_eq!(
            slots,
            vec![ViewportSlot::Content(4), ViewportSlot::Content(5)]
        );
    }
}
