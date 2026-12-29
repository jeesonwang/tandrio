//! Slash completions measure display rows but keep selection in command indices.
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::card::{layout_card, rgb, CardLayout, MAX_BODY_ROWS};
use super::modal_window::truncate_ellipsis;
use super::search_highlight::{highlighted_spans, subsequence_indices};
use super::slash::{slash_help, SlashEntryView};
use super::wrap_display;
use crate::config::ThemePreference;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SlashViewport {
    pub top: usize,
    pub desc_scroll: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SlashRow {
    pub owner: usize,
    pub part: usize,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SlashLayout {
    pub outer: Rect,
    pub width: usize,
    pub desc_col: usize,
    pub page: usize,
    pub heights: Vec<usize>,
    pub total: usize,
    pub selected: usize,
    pub viewport: SlashViewport,
    pub rows: Vec<SlashRow>,
}

pub(super) enum PageDirection {
    Up,
    Down,
}

impl SlashLayout {
    pub(super) fn page_target(&self, direction: PageDirection) -> (usize, SlashViewport) {
        let mut viewport = self.viewport;
        let selected = self.selected;
        if self.page == 0 {
            return (selected, viewport);
        }

        let last = self.heights.len() - 1;
        let height = self.heights[selected];
        let target = if height > self.page {
            let end = height - self.page;
            match direction {
                PageDirection::Down if viewport.desc_scroll < end => {
                    viewport.desc_scroll = (viewport.desc_scroll + self.page).min(end);
                    return (selected, viewport);
                }
                PageDirection::Up if viewport.desc_scroll > 0 => {
                    viewport.desc_scroll = viewport.desc_scroll.saturating_sub(self.page);
                    return (selected, viewport);
                }
                PageDirection::Down => (selected + 1).min(last),
                PageDirection::Up => selected.saturating_sub(1),
            }
        } else {
            let mut remaining = self.page;
            let mut top = viewport.top;
            match direction {
                PageDirection::Down => {
                    // A partial command at the bottom starts the next page.
                    while top < last && self.heights[top] <= remaining {
                        remaining -= self.heights[top];
                        top += 1;
                    }
                }
                PageDirection::Up => {
                    while top > 0 && self.heights[top - 1] <= remaining {
                        remaining -= self.heights[top - 1];
                        top -= 1;
                    }
                    // A taller predecessor gets a page of its own.
                    if top == viewport.top {
                        top = top.saturating_sub(1);
                    }
                }
            }
            top
        };

        if target == selected && height > self.page {
            return (selected, viewport);
        }
        let start = SlashViewport {
            top: target,
            desc_scroll: 0,
        };
        (
            target,
            visible_window(&self.heights, self.page, target, start),
        )
    }

    pub(super) fn viewport_for(&self, selected: usize) -> SlashViewport {
        visible_window(&self.heights, self.page, selected, self.viewport)
    }
}

fn wrap_help(help: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for paragraph in help.split('\n') {
        let lines = wrap_display(paragraph, width);
        if lines.is_empty() {
            rows.push(String::new());
        }
        for line in lines {
            // wrap_display preserves even a single grapheme wider than the column.
            rows.push(if line.width() > width {
                "…".into()
            } else {
                line
            });
        }
    }
    rows
}

fn visible_window(
    heights: &[usize],
    page: usize,
    selected: usize,
    previous: SlashViewport,
) -> SlashViewport {
    if heights[selected] > page {
        return SlashViewport {
            top: selected,
            desc_scroll: if previous.top == selected {
                previous.desc_scroll.min(heights[selected] - page)
            } else {
                0
            },
        };
    }
    let mut top = previous.top.min(selected);
    let mut used: usize = heights[top..=selected].iter().sum();
    while used > page {
        used -= heights[top];
        top += 1;
    }
    // Pull in whole preceding commands only if the entire tail still fits.
    for height in &heights[selected + 1..] {
        used += height;
        if used > page {
            break;
        }
    }
    while top > 0 && used + heights[top - 1] <= page {
        top -= 1;
        used += heights[top];
    }
    SlashViewport {
        top,
        desc_scroll: 0,
    }
}

pub(super) fn layout(
    entries: &[SlashEntryView],
    area: Rect,
    tiny: bool,
    selected: usize,
    previous: SlashViewport,
) -> Option<SlashLayout> {
    let border = if area.height >= 3 { 2 } else { 0 };
    let body_width = area.width.saturating_sub(border) as usize;
    let page = MAX_BODY_ROWS.min(area.height.saturating_sub(border) as usize);
    if page == 0 || body_width == 0 || entries.is_empty() {
        return None;
    }
    let selected = selected.min(entries.len() - 1);
    let longest = entries.iter().map(|e| e.command().width()).max()?;
    let measure = |width: usize| {
        let col = (longest + 4).min(width * 7 / 10);
        let hide = tiny
            || (border == 0 && page <= 1 && width < 24)
            || col.saturating_sub(4) < 2
            || width - col < 2;
        let lines: Vec<_> = entries
            .iter()
            .map(|entry| {
                if hide {
                    vec![String::new()]
                } else {
                    wrap_help(&slash_help(entry.help()), width - col)
                }
            })
            .collect();
        let total: usize = lines.iter().map(Vec::len).sum();
        (if hide { width } else { col }, lines, total)
    };
    let mut width = body_width;
    let (mut desc_col, mut lines, mut total) = measure(width);
    if total > page && width > 1 {
        width -= 1;
        (desc_col, lines, total) = measure(width);
        // Reserving the gutter can hide help and make every command fit.
        // Keep help collapsed when returning the unused column to the names.
        if total <= page && desc_col == width {
            width = body_width;
            desc_col = body_width;
        }
    }
    let heights: Vec<_> = lines.iter().map(Vec::len).collect();
    let viewport = visible_window(&heights, page, selected, previous);
    let body_height = page.min(total);
    let height = body_height as u16 + border;
    let outer = Rect::new(
        area.x,
        area.bottom().saturating_sub(height),
        area.width,
        height,
    );
    let rows = lines
        .into_iter()
        .enumerate()
        .skip(viewport.top)
        .flat_map(|(owner, parts)| {
            parts
                .into_iter()
                .enumerate()
                .map(move |(part, text)| SlashRow { owner, part, text })
        })
        .skip(viewport.desc_scroll)
        .take(body_height)
        .collect();
    Some(SlashLayout {
        outer,
        width,
        desc_col,
        page,
        heights,
        total,
        selected,
        viewport,
        rows,
    })
}

fn command_spans(
    theme: ThemePreference,
    command: &str,
    query: &str,
    selected: bool,
    width: usize,
) -> Vec<Span<'static>> {
    let base = Style::default().fg(rgb(theme.colors().fg));
    let marker = if width <= 2 {
        ""
    } else if selected {
        "› "
    } else {
        "  "
    };
    let budget = width - marker.width();
    let shown = if budget == 1 && command.starts_with('/') {
        "/".into()
    } else {
        truncate_ellipsis(command, budget)
    };
    let needle = query.strip_prefix('/').unwrap_or(query);
    let indices: Vec<_> = subsequence_indices(command.strip_prefix('/').unwrap_or(command), needle)
        .unwrap_or_default()
        .into_iter()
        .map(|i| i + usize::from(command.starts_with('/')))
        .collect();
    let mut spans = vec![Span::styled(marker, base)];
    spans.extend(highlighted_spans(theme, command, &shown, &indices, base));
    spans
}

pub(super) fn render(
    layout: &SlashLayout,
    entries: &[SlashEntryView],
    query: &str,
    theme: ThemePreference,
) -> (CardLayout, Vec<Line<'static>>) {
    let colors = theme.colors();
    let mut card = layout_card(layout.outer, 0, layout.page.min(layout.total), 0, 0);
    card.row_hits.clear();
    let mut lines = Vec::with_capacity(layout.rows.len());
    let show_help = layout.desc_col < layout.width;
    let name_width = if show_help {
        layout.desc_col - 2
    } else {
        layout.width
    };
    for (i, row) in layout.rows.iter().enumerate() {
        let selected = row.owner == layout.selected;
        let mut line = if i == 0 || row.part == 0 {
            card.row_hits.push((
                row.owner,
                Rect::new(card.body.x, card.body.y + i as u16, layout.width as u16, 1),
            ));
            Line::from(command_spans(
                theme,
                entries[row.owner].command(),
                query,
                selected,
                name_width,
            ))
        } else {
            if let Some((_, rect)) = card.row_hits.last_mut() {
                rect.height += 1;
            }
            Line::default()
        };
        if show_help {
            line.push_span(Span::raw(
                " ".repeat(layout.desc_col.saturating_sub(line.width())),
            ));
            let fg = if selected {
                colors.fg_secondary
            } else {
                colors.dim
            };
            line.push_span(Span::styled(row.text.clone(), Style::default().fg(rgb(fg))));
        }
        if selected {
            line.push_span(Span::raw(
                " ".repeat(layout.width.saturating_sub(line.width())),
            ));
            line = line.patch_style(Style::default().bg(rgb(colors.slash_sel)));
        }
        lines.push(line);
    }
    (card, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;

    fn entry(command: &str, help: &str) -> SlashEntryView {
        SlashEntryView {
            command: command.into(),
            help: help.into(),
            tab: format!("{command} "),
            ghost: String::new(),
        }
    }

    #[test]
    fn slash_layout_boundary() {
        let entries = [
            entry("/tier-one", "Use faster inference"),
            entry("/tier-two", "Keep default speed"),
        ];
        let totals = [34, 35, 36].map(|w| {
            let l = layout(
                &entries,
                Rect::new(1, 2, w, 10),
                false,
                0,
                SlashViewport::default(),
            )
            .unwrap();
            assert_eq!(l.rows.last().unwrap().owner, 1);
            assert_eq!(l.outer.bottom(), 12);
            assert_eq!(l.width, usize::from(w - 2));
            l.total
        });
        assert_eq!(totals, [3, 2, 2]);
        let l = layout(
            &entries,
            Rect::new(0, 0, 34, 4),
            false,
            1,
            SlashViewport::default(),
        )
        .unwrap();
        assert_eq!((l.width, l.viewport.top), (31, 1));
        let fits = layout(
            &entries,
            Rect::new(0, 0, 35, 4),
            false,
            0,
            SlashViewport::default(),
        )
        .unwrap();
        assert_eq!(fits.width, 33);
        for area in [
            Rect::default(),
            Rect::new(0, 0, 0, 2),
            Rect::new(0, 0, 2, 4),
            Rect::new(0, 0, 10, 0),
        ] {
            assert!(layout(&entries, area, false, 0, SlashViewport::default()).is_none());
        }
    }

    fn check_collapsed_width(area: Rect, width: u16) {
        let entries = [entry("/x", "one\ntwo")];
        let l = layout(&entries, area, false, 0, SlashViewport::default()).unwrap();
        let (card, lines) = render(&l, &entries, "/", ThemePreference::Oscura);
        assert_eq!(l.total, 1);
        assert!(l.rows[0].text.is_empty());
        assert_eq!(card.body.width, width);
        assert_eq!(card.row_hits, [(0, card.body)]);
        assert_eq!(lines[0].width(), usize::from(width));
        assert_eq!(lines[0].to_string().trim_end(), "› /x");
    }

    #[test]
    fn slash_layout_reclaims_bordered_gutter_when_help_collapses() {
        check_collapsed_width(Rect::new(0, 0, 11, 3), 9);
    }

    #[test]
    fn slash_layout_reclaims_borderless_gutter_when_help_collapses() {
        check_collapsed_width(Rect::new(0, 0, 24, 1), 24);
    }

    #[test]
    fn slash_layout_unicode() {
        for text in [
            "",
            "中e\u{301}文",
            "👨‍👩‍👧‍👦👨‍👩‍👧‍👦",
            "abcdefghijklmnopqrstuvwxyz",
            "a\n\nb\n",
        ] {
            let entries = [entry("/x", text)];
            let layout = layout(
                &entries,
                Rect::new(0, 0, 12, 10),
                false,
                0,
                SlashViewport::default(),
            )
            .unwrap();
            let (_, lines) = render(&layout, &entries, "/", ThemePreference::Oscura);
            assert!(lines.iter().all(|l| l.width() <= layout.width));
            let pieces: Vec<_> = layout.rows.iter().map(|r| r.text.as_str()).collect();
            if text.contains('\n') {
                assert_eq!(pieces, ["a", "", "b", ""]);
            } else {
                assert_eq!(pieces.concat(), text);
                if text.is_empty() {
                    assert_eq!(pieces, [""]);
                }
                for piece in pieces {
                    assert!(piece
                        .graphemes(true)
                        .all(|g| text.graphemes(true).any(|original| original == g)));
                }
            }
        }
        let entries = [
            entry("/zz👨‍👩‍👧‍👦中e\u{301}longlonglong", "\x1b[31mA\tB\r\nC\x07\rD"),
            entry("/x", ""),
        ];
        for width in 1..40 {
            let Some(layout) = layout(
                &entries,
                Rect::new(0, 0, width, 6),
                false,
                0,
                SlashViewport::default(),
            ) else {
                continue;
            };
            let (_, lines) = render(&layout, &entries, "/zz", ThemePreference::Oscura);
            assert!(
                lines
                    .iter()
                    .all(|l| l.width() <= layout.width
                        && !l.to_string().chars().any(char::is_control))
            );
        }
        assert_eq!(wrap_help("中", 1), ["…"]);
    }

    #[test]
    fn slash_layout_tiny_and_oversized() {
        let entries = [entry("/x", "1\n2\n3\n4\n5\n6"), entry("/y", "visible")];
        let previous = SlashViewport {
            top: 0,
            desc_scroll: 99,
        };
        let l = layout(&entries, Rect::new(0, 0, 36, 6), false, 0, previous).unwrap();
        assert_eq!(
            (
                l.viewport.desc_scroll,
                l.rows[0].part,
                l.rows.last().unwrap().text.as_str()
            ),
            (2, 2, "6")
        );
        let (card, lines) = render(&l, &entries, "/", ThemePreference::Oscura);
        assert_eq!(card.row_hits[0].1.height, 4);
        assert!(lines[0].to_string().starts_with("› /x  3"));
        for (width, height, tiny) in [(22, 1, false), (36, 6, true), (1, 1, false)] {
            let l = layout(&entries, Rect::new(0, 0, width, height), tiny, 1, previous).unwrap();
            assert_eq!(l.heights, [1, 1]);
            let (_, lines) = render(&l, &entries, "/", ThemePreference::Oscura);
            assert!(lines.iter().all(|line| line.width() <= l.width));
            assert!(lines.last().unwrap().to_string().contains('/'));
        }
    }
}
