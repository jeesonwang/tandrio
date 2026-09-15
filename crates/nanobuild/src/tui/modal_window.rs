use std::path::Path;
use std::time::SystemTime;

use chat::{TranscriptPreviewLine, TranscriptSpeaker};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::card::wrap_card_lines;
use super::{shorten_cwd, BRANCH, DIM, FG, SELECT_BG};
use crate::extensions_ui::{
    format_relative_time_long, format_resume_session_value, format_session_timestamp,
};
use crate::session_ui::SessionPickerEntry;

pub const MODAL_CHEVRON: &str = "\u{203A}";
pub const MODAL_CHEVRON_DOWN: &str = "\u{2304}";

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModalSizing {
    pub width_pct: f32,
    pub max_width: u16,
    pub min_width: u16,
    pub v_margin: u16,
    pub h_pad: u16,
    pub v_pad: u16,
    pub footer_lines: u16,
    pub fill: bool,
}

impl ModalSizing {
    pub fn large() -> Self {
        Self {
            width_pct: 0.9,
            max_width: 140,
            min_width: 60,
            v_margin: 7,
            h_pad: 2,
            v_pad: 2,
            footer_lines: 2,
            fill: false,
        }
    }

    #[cfg(test)]
    pub fn medium() -> Self {
        Self {
            width_pct: 0.60,
            max_width: 120,
            min_width: 44,
            v_margin: 4,
            h_pad: 2,
            v_pad: 1,
            footer_lines: 2,
            fill: false,
        }
    }

    pub fn full() -> Self {
        Self {
            width_pct: 1.0,
            max_width: u16::MAX,
            min_width: 20,
            v_margin: 1,
            h_pad: 2,
            v_pad: 1,
            footer_lines: 2,
            fill: true,
        }
    }
}

pub struct ModalWindowConfig<'a> {
    pub title: &'a str,
    pub shortcuts: &'a [&'a str],
    pub sizing: ModalSizing,
}

#[derive(Clone, Debug, Default)]
pub struct ModalWindowState {
    pub popup_area: Option<Rect>,
    pub close_button_rect: Option<Rect>,
    pub search_bar_rect: Option<Rect>,
}

impl ModalWindowState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct ModalContentArea {
    pub content: Rect,
}

pub fn compute_modal_dims(area: Rect, sizing: &ModalSizing) -> (u16, u16) {
    if sizing.fill {
        return (
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
    }
    let max_width = area.width.saturating_sub(4).min(sizing.max_width);
    let preferred_width = (area.width as f32 * sizing.width_pct) as u16;
    let modal_width = preferred_width
        .min(max_width)
        .max(sizing.min_width)
        .min(area.width);
    let modal_height = area
        .height
        .saturating_sub(sizing.v_margin.saturating_mul(2));
    (modal_width, modal_height)
}

pub fn shortcuts_rows_needed(shortcuts: &[&str], width: u16) -> u16 {
    if width == 0 || shortcuts.is_empty() {
        return 0;
    }
    let avail = width as usize;
    let sep = " · ";
    let sep_w = sep.width();
    let mut rows = 1u16;
    let mut cur = 0usize;
    for label in shortcuts {
        let label_w = label.width();
        let needed = if cur == 0 {
            label_w
        } else {
            cur + sep_w + label_w
        };
        if needed > avail && cur > 0 {
            rows = rows.saturating_add(1);
            cur = label_w;
        } else {
            cur = needed;
        }
    }
    rows
}

pub fn render_modal_window(
    buf: &mut Buffer,
    area: Rect,
    state: &mut ModalWindowState,
    config: &ModalWindowConfig<'_>,
) -> Option<ModalContentArea> {
    let (modal_width, modal_height) = compute_modal_dims(area, &config.sizing);
    if modal_width < 20 || modal_height < 6 {
        state.popup_area = None;
        state.close_button_rect = None;
        state.search_bar_rect = None;
        return None;
    }
    state.search_bar_rect = None;
    let modal_area = Rect {
        x: area.x + (area.width.saturating_sub(modal_width)) / 2,
        y: area.y + (area.height.saturating_sub(modal_height)) / 2,
        width: modal_width,
        height: modal_height,
    };
    state.popup_area = Some(modal_area);
    Clear.render(modal_area, buf);

    let border_style = Style::default().fg(rgb(DIM));
    let title_style = Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style);
    if !config.title.is_empty() {
        let title = ratatui::text::Line::from(vec![
            Span::styled("\u{2500} ", border_style),
            Span::styled(config.title, title_style),
            Span::styled(" \u{2500}", border_style),
        ]);
        block = block.title(title);
    }
    let inner = block.inner(modal_area);
    block.render(modal_area, buf);
    render_close_button(buf, modal_area, state);

    let footer_width = inner
        .width
        .saturating_sub(config.sizing.h_pad.saturating_mul(2));
    let footer_lines = config
        .sizing
        .footer_lines
        .max(shortcuts_rows_needed(config.shortcuts, footer_width));
    let content_top = inner.y + config.sizing.v_pad;
    let content_height = inner
        .height
        .saturating_sub(config.sizing.v_pad.saturating_add(footer_lines));
    let content = Rect {
        x: inner.x + config.sizing.h_pad,
        y: content_top,
        width: inner
            .width
            .saturating_sub(config.sizing.h_pad.saturating_mul(2)),
        height: content_height,
    };
    let footer_height = footer_lines.min(inner.height);
    let footer = Rect {
        x: inner.x + config.sizing.h_pad,
        y: inner.y + inner.height.saturating_sub(footer_height),
        width: footer_width,
        height: footer_height,
    };
    render_footer(buf, footer, config.shortcuts);
    Some(ModalContentArea { content })
}

fn render_close_button(buf: &mut Buffer, modal_area: Rect, state: &mut ModalWindowState) {
    let close_cells = [" ", "[", "X", "]", " "];
    let close_width = close_cells.len() as u16;
    let close_rect = Rect {
        x: modal_area.x + modal_area.width.saturating_sub(close_width + 2),
        y: modal_area.y,
        width: close_width,
        height: 1,
    };
    for (offset, sym) in close_cells.iter().enumerate() {
        let col = close_rect.x + offset as u16;
        if let Some(cell) = buf.cell_mut((col, close_rect.y)) {
            cell.set_symbol(sym);
            cell.set_style(Style::default().fg(rgb(DIM)));
        }
    }
    state.close_button_rect = Some(close_rect);
}

fn render_footer(buf: &mut Buffer, area: Rect, shortcuts: &[&str]) {
    if area.width == 0 || area.height == 0 || shortcuts.is_empty() {
        return;
    }
    let sep = " · ";
    let sep_w = sep.width();
    let avail = area.width as usize;
    let mut lines: Vec<String> = vec![String::new()];
    for label in shortcuts {
        let cur = lines.last().map(|s| s.width()).unwrap_or(0);
        let needed = if cur == 0 {
            label.width()
        } else {
            cur + sep_w + label.width()
        };
        if needed > avail && cur > 0 {
            lines.push(label.to_string());
        } else if cur == 0 {
            *lines.last_mut().unwrap() = label.to_string();
        } else {
            let last = lines.last_mut().unwrap();
            last.push_str(sep);
            last.push_str(label);
        }
    }
    let start_y = area
        .y
        .saturating_add(area.height.saturating_sub(lines.len() as u16));
    for (i, line) in lines.iter().enumerate() {
        let y = start_y.saturating_add(i as u16);
        if y >= area.y + area.height {
            break;
        }
        let width = line.width().min(avail);
        let x0 = area.x + (area.width.saturating_sub(width as u16)) / 2;
        let mut x = x0;
        for ch in line.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
            if x + w > area.x + area.width {
                break;
            }
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(&ch.to_string());
                cell.set_style(Style::default().fg(rgb(DIM)));
            }
            x = x.saturating_add(w);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalListRowKind {
    Header { collapsed: bool },
    Leaf { collapsed: Option<bool> },
}

impl ModalListRowKind {
    fn slot(self, selected: bool) -> &'static str {
        match self {
            Self::Header { collapsed: true }
            | Self::Leaf {
                collapsed: Some(true),
            } => Self::glyph_slot(MODAL_CHEVRON),
            Self::Header { collapsed: false }
            | Self::Leaf {
                collapsed: Some(false),
            } => Self::glyph_slot(MODAL_CHEVRON_DOWN),
            Self::Leaf { collapsed: None } if selected => Self::glyph_slot(MODAL_CHEVRON),
            Self::Leaf { collapsed: None } => "  ",
        }
    }

    fn glyph_slot(glyph: &'static str) -> &'static str {
        if glyph == MODAL_CHEVRON {
            "\u{203A} "
        } else if glyph == MODAL_CHEVRON_DOWN {
            "\u{2304} "
        } else {
            "  "
        }
    }

    fn is_header(self) -> bool {
        matches!(self, Self::Header { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalListRightAlign {
    Trailing,
    FollowTitle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModalListBadge {
    pub text: &'static str,
    pub fg: (u8, u8, u8),
}

pub fn modal_list_row_line(
    label: &str,
    right: &str,
    width: usize,
    selected: bool,
    kind: ModalListRowKind,
) -> Line<'static> {
    modal_list_row_line_with(
        label,
        right,
        width,
        selected,
        kind,
        ModalListRightAlign::Trailing,
        None,
        false,
    )
}

pub fn modal_list_row_line_with(
    label: &str,
    right: &str,
    width: usize,
    selected: bool,
    kind: ModalListRowKind,
    align: ModalListRightAlign,
    badge: Option<ModalListBadge>,
    dim_label: bool,
) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let slot = kind.slot(selected);
    let prefix_width = UnicodeWidthStr::width(slot);
    let trailing_pad = 1usize;
    let badge_gap = 1usize;
    let badge_w = badge
        .map(|b| badge_gap + UnicodeWidthStr::width(b.text))
        .unwrap_or(0);
    let content_width = width.saturating_sub(prefix_width.saturating_add(trailing_pad));
    let (label_shown, right_shown) = if right.is_empty() {
        (
            truncate_ellipsis(label, content_width.saturating_sub(badge_w)),
            String::new(),
        )
    } else {
        let usable = content_width.saturating_sub(2).saturating_sub(badge_w);
        let max_right = (usable / 2).max(1);
        let right_shown = truncate_ellipsis(right, max_right);
        let max_label = usable.saturating_sub(UnicodeWidthStr::width(right_shown.as_str()));
        (truncate_ellipsis(label, max_label), right_shown)
    };

    let (glyph_style, label_style) = if dim_label && !selected {
        (Style::default().fg(rgb(DIM)), Style::default().fg(rgb(DIM)))
    } else if kind.is_header() {
        (
            Style::default().fg(rgb(DIM)),
            Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD),
        )
    } else if selected {
        let purple = Style::default()
            .fg(rgb(BRANCH))
            .add_modifier(Modifier::BOLD);
        (purple, purple)
    } else {
        (Style::default().fg(rgb(DIM)), Style::default().fg(rgb(FG)))
    };
    let right_style = Style::default().fg(rgb(DIM));

    let mut spans = Vec::new();
    spans.push(Span::styled(slot.to_string(), glyph_style));
    spans.push(Span::styled(label_shown.clone(), label_style));
    let mut used = prefix_width.saturating_add(UnicodeWidthStr::width(label_shown.as_str()));
    if let Some(badge) = badge {
        spans.push(Span::raw(" ".to_string()));
        spans.push(Span::styled(
            badge.text.to_string(),
            Style::default().fg(rgb(badge.fg)),
        ));
        used = used.saturating_add(badge_gap + UnicodeWidthStr::width(badge.text));
    }

    let right_w = UnicodeWidthStr::width(right_shown.as_str());
    if right_w > 0 {
        let gap = match align {
            ModalListRightAlign::FollowTitle => 2,
            ModalListRightAlign::Trailing => {
                let right_x = width.saturating_sub(trailing_pad).saturating_sub(right_w);
                right_x.saturating_sub(used).max(1)
            }
        };
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(right_shown, right_style));
    }

    let mut line = Line::from(spans);
    if selected {
        let used = line.width();
        if used < width {
            line.push_span(Span::raw(" ".repeat(width - used)));
        }
        line = line.patch_style(Style::default().bg(rgb(SELECT_BG)));
    }
    line
}

pub fn render_search_bar(
    buf: &mut Buffer,
    area: Rect,
    query: &str,
    active: bool,
) -> Option<Position> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let dim = Style::default().fg(rgb(DIM));
    for x in area.x..area.right() {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_symbol(" ");
            cell.set_style(dim);
        }
    }
    if !active && query.is_empty() {
        buf.set_span(
            area.x,
            area.y,
            &Span::styled(" Type to search", dim),
            area.width,
        );
        return None;
    }
    let label = " search: ";
    let label_w = UnicodeWidthStr::width(label) as u16;
    buf.set_span(area.x, area.y, &Span::styled(label, dim), area.width);
    let input_x = area.x.saturating_add(label_w);
    let input_w = area.width.saturating_sub(label_w);
    if input_w == 0 {
        return None;
    }
    let cursor_limit = input_w.saturating_sub(1) as usize;
    let shown = truncate_ellipsis(query, cursor_limit);
    buf.set_span(
        input_x,
        area.y,
        &Span::styled(shown.as_str(), Style::default().fg(rgb(FG))),
        input_w,
    );
    if !active {
        return None;
    }
    let cursor_x = input_x.saturating_add(UnicodeWidthStr::width(shown.as_str()) as u16);
    if cursor_x < area.right() {
        if let Some(cell) = buf.cell_mut((cursor_x, area.y)) {
            cell.set_symbol(" ");
            cell.set_style(
                Style::default()
                    .fg(rgb(FG))
                    .bg(rgb(DIM))
                    .add_modifier(Modifier::REVERSED),
            );
        }
        return Some(Position::new(cursor_x, area.y));
    }
    None
}

pub fn paint_search_bar(frame: &mut Frame<'_>, area: Rect, query: &str, active: bool) {
    if let Some(pos) = render_search_bar(frame.buffer_mut(), area, query, active) {
        frame.set_cursor_position(pos);
    }
}

pub fn paint_search_divider(buf: &mut Buffer, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = Style::default().fg(rgb(DIM));
    for x in area.x..area.right() {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_symbol("─");
            cell.set_style(style);
        }
    }
}

pub fn modal_search_stack(content: Rect, extra_top: u16) -> Option<(Rect, Rect, Rect)> {
    let y0 = content.y.saturating_add(extra_top);
    if y0 >= content.bottom() || content.width == 0 {
        return None;
    }
    let search = Rect {
        x: content.x,
        y: y0,
        width: content.width,
        height: 1,
    };
    let divider_y = y0.saturating_add(1);
    if divider_y >= content.bottom() {
        return None;
    }
    let divider = Rect {
        x: content.x,
        y: divider_y,
        width: content.width,
        height: 1,
    };
    let list_y = divider_y.saturating_add(1);
    if list_y >= content.bottom() {
        return None;
    }
    Some((
        search,
        divider,
        Rect {
            x: content.x,
            y: list_y,
            width: content.width,
            height: content.bottom().saturating_sub(list_y),
        },
    ))
}

fn truncate_ellipsis(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max {
        return text.to_string();
    }
    if max == 1 {
        return "\u{2026}".to_string();
    }
    let budget = max.saturating_sub(1);
    let mut out = String::new();
    let mut cols = 0usize;
    for grapheme in text.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme);
        if cols.saturating_add(width) > budget {
            break;
        }
        out.push_str(grapheme);
        cols = cols.saturating_add(width);
    }
    out.push('\u{2026}');
    out
}

const RESUME_TREE: &str = "  │ ";
const RESUME_TREE_LAST: &str = "  └ ";
const RESUME_TREE_BLANK: &str = "  │";
const RESUME_LABEL_WIDTH: usize = 10;
const RESUME_LABEL_GAP: usize = 2;

fn resume_dim() -> Style {
    Style::default().fg(rgb(DIM))
}

fn resume_fg() -> Style {
    Style::default().fg(rgb(FG))
}

fn resume_time_value(ts: Option<SystemTime>, now: SystemTime) -> String {
    match ts {
        Some(ts) => format!(
            "{} · {}",
            format_relative_time_long(ts, now),
            format_session_timestamp(ts)
        ),
        None => "-".into(),
    }
}

fn resume_directory_value(cwd: &Path, home: Option<&Path>) -> String {
    if cwd.as_os_str().is_empty() {
        return "-".into();
    }
    let shown = shorten_cwd(cwd, home);
    if shown.is_empty() {
        "-".into()
    } else {
        shown
    }
}

fn resume_meta_line(label: &str, value: &str, width: usize) -> Line<'static> {
    let padded = format!("{label:<RESUME_LABEL_WIDTH$}");
    let value_budget = width.saturating_sub(
        UnicodeWidthStr::width(RESUME_TREE)
            .saturating_add(RESUME_LABEL_WIDTH)
            .saturating_add(RESUME_LABEL_GAP),
    );
    Line::from(vec![
        Span::styled(RESUME_TREE.to_string(), resume_dim()),
        Span::styled(padded, resume_dim()),
        Span::raw(" ".repeat(RESUME_LABEL_GAP)),
        Span::styled(truncate_ellipsis(value, value_budget), resume_fg()),
    ])
}

fn resume_tree_text_line(text: &str, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(RESUME_TREE.to_string(), resume_dim()),
        Span::styled(text.to_string(), style),
    ])
}

fn mark_last_resume_tree_line(lines: &mut [Line<'static>]) {
    let Some(last) = lines.last_mut() else {
        return;
    };
    let Some(first) = last.spans.first_mut() else {
        return;
    };
    if first.content.as_ref() == RESUME_TREE || first.content.as_ref() == RESUME_TREE_BLANK {
        first.content = RESUME_TREE_LAST.into();
    }
}

pub fn resume_expanded_detail_lines(
    entry: &SessionPickerEntry,
    preview: Result<&[TranscriptPreviewLine], &str>,
    width: usize,
    cwd: &Path,
    home: Option<&Path>,
    now: SystemTime,
) -> Vec<Line<'static>> {
    let session = format_resume_session_value(&entry.title, entry.id.as_deref());
    let created = resume_time_value(entry.created_at, now);
    let updated = resume_time_value(Some(entry.modified).or(entry.created_at), now);
    let directory = resume_directory_value(cwd, home);
    let branch = entry
        .git_branch
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("no branch");
    let mut lines = vec![
        resume_meta_line("Session:", &session, width),
        resume_meta_line("Created:", &created, width),
        resume_meta_line("Updated:", &updated, width),
        resume_meta_line("Directory:", &directory, width),
        resume_meta_line("Branch:", branch, width),
        Line::from(Span::styled(RESUME_TREE_BLANK.to_string(), resume_dim())),
        resume_tree_text_line("Conversation:", resume_dim()),
    ];
    let wrap_w = width.saturating_sub(UnicodeWidthStr::width(RESUME_TREE));
    match preview {
        Ok(messages) if !messages.is_empty() => {
            let mut painted = 0usize;
            for message in messages {
                let style = match message.speaker {
                    TranscriptSpeaker::User => resume_fg().add_modifier(Modifier::ITALIC),
                    TranscriptSpeaker::Assistant => resume_dim(),
                };
                for wrapped in wrap_card_lines(&message.text, wrap_w) {
                    lines.push(resume_tree_text_line(&wrapped, style));
                    painted = painted.saturating_add(1);
                }
            }
            if painted == 0 {
                lines.push(resume_tree_text_line(
                    "No transcript preview available",
                    resume_dim().add_modifier(Modifier::ITALIC),
                ));
            }
        }
        Ok(_) => {
            lines.push(resume_tree_text_line(
                "No transcript preview available",
                resume_dim().add_modifier(Modifier::ITALIC),
            ));
        }
        Err(_) => {
            lines.push(resume_tree_text_line(
                "Could not load transcript preview",
                resume_dim(),
            ));
        }
    }
    mark_last_resume_tree_line(&mut lines);
    lines
}

#[cfg(test)]
mod tests {
    use super::super::ACCENT_ERROR;
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use unicode_width::UnicodeWidthStr;

    fn buf_has(buf: &Buffer, needle: &str) -> bool {
        (0..buf.area().height).any(|y| {
            let mut row = String::new();
            let mut x = 0u16;
            while x < buf.area().width {
                let sym = buf[(x, y)].symbol();
                row.push_str(sym);
                x = x.saturating_add(sym.width().max(1) as u16);
            }
            row.contains(needle)
        })
    }

    #[test]
    fn large_is_wider_than_medium_and_centered() {
        let area = Rect::new(0, 0, 100, 40);
        let (lw, lh) = compute_modal_dims(area, &ModalSizing::large());
        let (mw, mh) = compute_modal_dims(area, &ModalSizing::medium());
        assert_eq!(lw, 90);
        assert_eq!(mw, 60);
        assert_eq!(lh, 26);
        assert_eq!(mh, 32);
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Skills",
                shortcuts: &["↑/↓ nav", "Esc close"],
                sizing: ModalSizing::large(),
            };
            let content =
                render_modal_window(f.buffer_mut(), area, &mut state, &cfg).expect("draw");
            assert!(content.content.width > 0);
            assert!(buf_has(f.buffer_mut(), "Skills"));
            assert!(buf_has(f.buffer_mut(), "[X]"));
            assert!(buf_has(f.buffer_mut(), "↑/↓ nav"));
            assert!(buf_has(f.buffer_mut(), "Esc close"));
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup.x, (100 - 90) / 2);
    }

    #[test]
    fn full_fills_terminal_minus_one_cell_gutter() {
        let area = Rect::new(0, 0, 100, 40);
        let (w, h) = compute_modal_dims(area, &ModalSizing::full());
        assert_eq!((w, h), (98, 38));
        let (lw, lh) = compute_modal_dims(area, &ModalSizing::large());
        assert_eq!((lw, lh), (90, 26));
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Resume session",
                shortcuts: &["↑/↓ nav", "Esc close"],
                sizing: ModalSizing::full(),
            };
            assert!(render_modal_window(f.buffer_mut(), area, &mut state, &cfg).is_some());
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup, Rect::new(1, 1, 98, 38));
    }

    #[test]
    fn full_does_not_lift_width_with_medium_min_on_narrow_terminal() {
        let area = Rect::new(0, 0, 40, 24);
        let (w, h) = compute_modal_dims(area, &ModalSizing::full());
        assert_eq!((w, h), (38, 22));
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Resume session",
                shortcuts: &["Esc close"],
                sizing: ModalSizing::full(),
            };
            assert!(render_modal_window(f.buffer_mut(), area, &mut state, &cfg).is_some());
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup.x, 1);
        assert_eq!(popup.y, 1);
        assert_eq!(popup.width, 38);
        assert_ne!(popup.width, 40);
    }

    #[test]
    fn footer_wraps_on_narrow_width_instead_of_clipping() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
        let shortcuts = [
            "↑/↓ nav",
            "Enter run",
            "space toggle",
            "r reload",
            "←/→ fold",
            "Esc close",
        ];
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Skills",
                shortcuts: &shortcuts,
                sizing: ModalSizing::medium(),
            };
            assert!(render_modal_window(f.buffer_mut(), area, &mut state, &cfg).is_some());
            assert!(
                buf_has(f.buffer_mut(), "Esc close"),
                "wrapped footer must keep the last shortcut"
            );
        })
        .unwrap();
    }

    #[test]
    fn too_small_does_not_draw() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(19, 10)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Help",
                shortcuts: &[],
                sizing: ModalSizing::large(),
            };
            assert!(render_modal_window(f.buffer_mut(), area, &mut state, &cfg).is_none());
            assert!(!buf_has(f.buffer_mut(), "Help"));
        })
        .unwrap();
        assert!(state.popup_area.is_none());
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn prefix_cols(line: &Line<'_>, title: &str) -> usize {
        let text = line_text(line);
        let i = text.find(title).expect("title");
        UnicodeWidthStr::width(&text[..i])
    }

    #[test]
    fn header_uses_chevron_down_when_expanded_and_chevron_when_collapsed() {
        let expanded = modal_list_row_line(
            "Today (1)",
            "",
            40,
            false,
            ModalListRowKind::Header { collapsed: false },
        );
        let collapsed = modal_list_row_line(
            "Older (26)",
            "",
            40,
            false,
            ModalListRowKind::Header { collapsed: true },
        );
        assert!(
            line_text(&expanded).starts_with("⌄ "),
            "{}",
            line_text(&expanded)
        );
        assert!(
            line_text(&collapsed).starts_with("› "),
            "{}",
            line_text(&collapsed)
        );
        assert!(
            !line_text(&expanded).contains('◆'),
            "fold headers must not use the leaf diamond"
        );
        let title = expanded
            .spans
            .iter()
            .find(|span| span.content.contains("Today"))
            .expect("header title");
        let glyph = expanded
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON_DOWN))
            .expect("header glyph");
        assert_eq!(title.style.fg, Some(rgb(FG)), "{title:?}");
        assert!(
            title.style.add_modifier.contains(Modifier::BOLD),
            "{title:?}"
        );
        assert_eq!(glyph.style.fg, Some(rgb(DIM)), "{glyph:?}");

        let collapsed_title = collapsed
            .spans
            .iter()
            .find(|span| span.content.contains("Older"))
            .expect("collapsed title");
        assert_eq!(collapsed_title.style.fg, Some(rgb(FG)));
        assert!(collapsed_title.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn unselected_plain_leaf_reserves_caret_column_without_diamond() {
        let line = modal_list_row_line(
            "当前代码更新了什么",
            "36m ago",
            48,
            false,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let text = line_text(&line);
        assert_eq!(prefix_cols(&line, "当前代码更新了什么"), 2, "{text:?}");
        assert!(!text.contains('◆'), "{text:?}");
        assert!(!text.contains(MODAL_CHEVRON), "{text:?}");
        assert!(text.trim_end().ends_with("36m ago"), "{text:?}");
        let title_span = line
            .spans
            .iter()
            .find(|span| span.content.contains("当前代码"))
            .expect("title span");
        assert_eq!(title_span.style.fg, Some(rgb(FG)), "{title_span:?}");
        assert!(
            !title_span.style.add_modifier.contains(Modifier::BOLD),
            "{title_span:?}"
        );
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("36m ago"))
            .expect("meta");
        assert_eq!(meta.style.fg, Some(rgb(DIM)), "{meta:?}");
    }

    #[test]
    fn long_label_truncates_with_ellipsis() {
        let line = modal_list_row_line(
            &"x".repeat(80),
            "ago",
            24,
            false,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let text = line_text(&line);
        assert!(text.contains('\u{2026}'), "{text:?}");
        assert!(text.contains("ago"), "{text:?}");
    }

    #[test]
    fn selected_plain_leaf_uses_chevron_and_branch_purple() {
        let line = modal_list_row_line(
            "Alpha one",
            "just now",
            32,
            true,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let text = line_text(&line);
        assert_eq!(prefix_cols(&line, "Alpha one"), 2, "{text:?}");
        assert!(text.contains(MODAL_CHEVRON), "{text:?}");
        assert_eq!(line.width(), 32);
        assert_eq!(line.style.bg, Some(rgb(SELECT_BG)), "{line:?}");
        let caret = line
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON))
            .expect("caret");
        let title = line
            .spans
            .iter()
            .find(|span| span.content.contains("Alpha"))
            .expect("title");
        assert_eq!(caret.style.fg, Some(rgb(BRANCH)), "{caret:?}");
        assert_eq!(title.style.fg, Some(rgb(BRANCH)), "{title:?}");
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("just now"))
            .expect("meta");
        assert_eq!(meta.style.fg, Some(rgb(DIM)), "{meta:?}");
    }

    #[test]
    fn header_and_leaf_titles_share_column() {
        let header = modal_list_row_line(
            "Today (1)",
            "",
            40,
            false,
            ModalListRowKind::Header { collapsed: false },
        );
        let unselected = modal_list_row_line(
            "Today A",
            "just now",
            40,
            false,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let selected = modal_list_row_line(
            "Today A",
            "just now",
            40,
            true,
            ModalListRowKind::Leaf { collapsed: None },
        );
        assert_eq!(prefix_cols(&header, "Today (1)"), 2);
        assert_eq!(prefix_cols(&unselected, "Today A"), 2);
        assert_eq!(prefix_cols(&selected, "Today A"), 2);
    }

    #[test]
    fn selected_header_keeps_fold_glyph() {
        let line = modal_list_row_line(
            "Today (1)",
            "",
            40,
            true,
            ModalListRowKind::Header { collapsed: false },
        );
        assert!(line_text(&line).starts_with("⌄ "), "{}", line_text(&line));
    }

    #[test]
    fn selected_expandable_leaf_keeps_fold_glyph_in_branch_purple() {
        let line = modal_list_row_line(
            "docs",
            "ready · 2 tools",
            40,
            true,
            ModalListRowKind::Leaf {
                collapsed: Some(true),
            },
        );
        assert_eq!(prefix_cols(&line, "docs"), 2);
        assert!(
            line_text(&line).contains(MODAL_CHEVRON),
            "{}",
            line_text(&line)
        );
        let caret = line
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON))
            .expect("caret");
        let title = line
            .spans
            .iter()
            .find(|span| span.content.contains("docs"))
            .expect("title");
        assert_eq!(caret.style.fg, Some(rgb(BRANCH)));
        assert_eq!(title.style.fg, Some(rgb(BRANCH)));
    }

    #[test]
    fn expandable_leaf_uses_chevron_when_collapsed() {
        let line = modal_list_row_line(
            "docs",
            "ready · 2 tools",
            40,
            false,
            ModalListRowKind::Leaf {
                collapsed: Some(true),
            },
        );
        assert!(line_text(&line).starts_with("› "), "{}", line_text(&line));
        assert_eq!(prefix_cols(&line, "docs"), 2);
        let caret = line
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON))
            .expect("caret");
        let title = line
            .spans
            .iter()
            .find(|span| span.content.contains("docs"))
            .expect("title");
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("ready"))
            .expect("meta");
        assert_eq!(title.style.fg, Some(rgb(FG)), "{title:?}");
        assert!(
            !title.style.add_modifier.contains(Modifier::BOLD),
            "{title:?}"
        );
        assert_eq!(caret.style.fg, Some(rgb(DIM)), "{caret:?}");
        assert_eq!(meta.style.fg, Some(rgb(DIM)), "{meta:?}");
        let open = modal_list_row_line(
            "docs",
            "ready · 2 tools",
            40,
            false,
            ModalListRowKind::Leaf {
                collapsed: Some(false),
            },
        );
        assert!(line_text(&open).starts_with("⌄ "), "{}", line_text(&open));
    }

    #[test]
    fn search_bar_paints_reversed_cursor_when_active_and_empty() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        let pos = render_search_bar(&mut buf, Rect::new(0, 0, 40, 1), "", true);
        let mut row = String::new();
        for x in 0..40 {
            row.push_str(buf[(x, 0)].symbol());
        }
        assert!(row.contains("search:"), "{row:?}");
        assert!(!row.contains("/ to search"), "{row:?}");
        let cursor_x = " search: ".width() as u16;
        assert_eq!(pos, Some(Position::new(cursor_x, 0)));
        assert!(
            buf[(cursor_x, 0)].modifier.contains(Modifier::REVERSED),
            "cursor cell {:?}",
            buf[(cursor_x, 0)]
        );
    }

    #[test]
    fn search_bar_paints_reversed_cursor_after_query() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        render_search_bar(&mut buf, Rect::new(0, 0, 40, 1), "code", true);
        let mut row = String::new();
        for x in 0..40 {
            row.push_str(buf[(x, 0)].symbol());
        }
        assert!(row.contains("search: code"), "{row:?}");
        let cursor_x = " search: code".width() as u16;
        assert!(
            buf[(cursor_x, 0)].modifier.contains(Modifier::REVERSED),
            "cursor cell {:?}",
            buf[(cursor_x, 0)]
        );
    }

    #[test]
    fn search_bar_placeholder_is_type_to_search() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        let pos = render_search_bar(&mut buf, Rect::new(0, 0, 40, 1), "", false);
        assert!(pos.is_none());
        let mut row = String::new();
        for x in 0..40 {
            row.push_str(buf[(x, 0)].symbol());
        }
        assert!(row.contains("Type to search"), "{row:?}");
        assert!(!row.contains("/ to search"), "{row:?}");
        assert_eq!(buf[(1, 0)].fg, rgb(DIM));
    }

    #[test]
    fn search_divider_fills_row_with_dim_box_drawing() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint_search_divider(&mut buf, Rect::new(0, 0, 8, 1));
        for x in 0..8 {
            assert_eq!(buf[(x, 0)].symbol(), "─", "x={x}");
            assert_eq!(buf[(x, 0)].fg, rgb(DIM), "x={x}");
        }
    }

    #[test]
    fn modal_search_stack_puts_divider_between_search_and_list() {
        let content = Rect::new(2, 4, 20, 10);
        let (search, divider, list) = modal_search_stack(content, 0).expect("stack");
        assert_eq!(search, Rect::new(2, 4, 20, 1));
        assert_eq!(divider, Rect::new(2, 5, 20, 1));
        assert_eq!(list, Rect::new(2, 6, 20, 8));
        let (search, divider, list) = modal_search_stack(content, 1).expect("help");
        assert_eq!(search.y, 5);
        assert_eq!(divider.y, 6);
        assert_eq!(list.y, 7);
        assert_eq!(list.height, 7);
    }

    #[test]
    fn follow_title_puts_right_column_after_label_not_at_edge() {
        let line = modal_list_row_line_with(
            "codebase-memory",
            "~/.agents/skills  Use the graph",
            80,
            false,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRightAlign::FollowTitle,
            None,
            false,
        );
        let path_col = prefix_cols(&line, "~/.agents/skills");
        let name_col = prefix_cols(&line, "codebase-memory");
        assert_eq!(
            path_col,
            name_col + UnicodeWidthStr::width("codebase-memory  "),
            "{}",
            line_text(&line)
        );
        assert!(
            path_col + 20 < 79,
            "must not right-align: {}",
            line_text(&line)
        );
    }

    #[test]
    fn disabled_unselected_skill_dims_name_and_paints_error_badge() {
        let line = modal_list_row_line_with(
            "catchup",
            "~/.agents/skills",
            60,
            false,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRightAlign::FollowTitle,
            Some(ModalListBadge {
                text: "[disabled]",
                fg: ACCENT_ERROR,
            }),
            true,
        );
        let name = line
            .spans
            .iter()
            .find(|span| span.content.contains("catchup"))
            .expect("name");
        assert_eq!(name.style.fg, Some(rgb(DIM)), "{name:?}");
        let badge = line
            .spans
            .iter()
            .find(|span| span.content.contains("[disabled]"))
            .expect("badge");
        assert_eq!(badge.style.fg, Some(rgb(ACCENT_ERROR)), "{badge:?}");
        assert!(
            !line_text(&line).contains("enabled"),
            "{}",
            line_text(&line)
        );
    }

    #[test]
    fn disabled_selected_skill_keeps_error_badge_and_purple_title() {
        let line = modal_list_row_line_with(
            "catchup",
            "~/.agents/skills",
            60,
            true,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRightAlign::FollowTitle,
            Some(ModalListBadge {
                text: "[disabled]",
                fg: ACCENT_ERROR,
            }),
            false,
        );
        assert!(line_text(&line).starts_with("› "), "{}", line_text(&line));
        let name = line
            .spans
            .iter()
            .find(|span| span.content.contains("catchup"))
            .expect("name");
        assert_eq!(name.style.fg, Some(rgb(BRANCH)), "{name:?}");
        let badge = line
            .spans
            .iter()
            .find(|span| span.content.contains("[disabled]"))
            .expect("badge");
        assert_eq!(badge.style.fg, Some(rgb(ACCENT_ERROR)), "{badge:?}");
        assert_eq!(line.style.bg, Some(rgb(SELECT_BG)), "{line:?}");
    }
}
