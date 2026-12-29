use std::path::Path;
use std::time::SystemTime;

use chat::{TranscriptPreviewLine, TranscriptSpeaker};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::card::{clear_overlay_area, wrap_card_lines};
use super::input_box::edit_window;
use super::search_highlight::substring_spans;
use super::shorten_cwd;
use super::wrap::wrap_display;
use crate::config::ThemePreference;
use crate::extensions_ui::{
    format_relative_time_long, format_resume_session_value, format_session_timestamp,
};
#[cfg(test)]
use crate::tui::{ACCENT_PRIMARY, DIM, FG, SELECT_BG};
use crate::ui::SessionPickerEntry;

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
    pub max_height: u16,
    pub v_margin: u16,
    pub h_pad: u16,
    pub v_pad: u16,
    pub footer_lines: u16,
    pub fill: bool,
}

impl ModalSizing {
    /// Keep the viewport stable when contextual shortcuts are hidden.
    pub(crate) fn reserve_shortcuts(mut self, area: Rect, shortcuts: &[&str]) -> Self {
        let (_, content, _) = modal_regions(area, &self, shortcuts);
        self.footer_lines = self
            .footer_lines
            .max(shortcuts_rows_needed(shortcuts, content.width));
        self
    }

    pub fn large() -> Self {
        Self {
            width_pct: 0.9,
            max_width: 140,
            min_width: 60,
            max_height: u16::MAX,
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
            max_height: u16::MAX,
            v_margin: 4,
            h_pad: 2,
            v_pad: 1,
            footer_lines: 2,
            fill: false,
        }
    }

    pub(crate) fn compact() -> Self {
        Self {
            width_pct: 1.0,
            max_width: 56,
            min_width: 20,
            max_height: 9,
            v_margin: 0,
            h_pad: 1,
            v_pad: 0,
            footer_lines: 1,
            fill: false,
        }
    }

    pub fn full() -> Self {
        Self {
            width_pct: 1.0,
            max_width: u16::MAX,
            min_width: 20,
            max_height: u16::MAX,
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
    pub available_area: Option<Rect>,
    pub composer_area: Rect,
    pub popup_area: Option<Rect>,
    pub close_button_rect: Option<Rect>,
    pub search_bar_rect: Option<Rect>,
    pub picker_viewport: Option<Rect>,
    pub resume_tab_rects: Option<[Rect; 2]>,
    pub resume_delete_target: Option<std::path::PathBuf>,
    pub resume_delete_presented_at: Option<std::time::Instant>,
    pub error_scroll: Option<ErrorScroll>,
    pub(crate) setup_review_visible: bool,
    /// Checked against the current frame's geometry, including after a resize.
    pub pointer_position: Option<Position>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ErrorScroll {
    offset: usize,
    max: usize,
    page: usize,
}

impl ErrorScroll {
    pub(crate) fn scroll(&mut self, delta: i32) {
        let step = self.page.max(1) as i32;
        self.offset = self
            .offset
            .saturating_add_signed(delta.clamp(-step, step) as isize)
            .min(self.max);
    }

    pub(crate) fn handle_key(&mut self, key: crossterm::event::KeyCode) -> bool {
        use crossterm::event::KeyCode;
        match key {
            KeyCode::Up => self.scroll(-1),
            KeyCode::Down => self.scroll(1),
            KeyCode::PageUp => self.scroll(-(self.page as i32)),
            KeyCode::PageDown => self.scroll(self.page as i32),
            KeyCode::Home => self.offset = 0,
            KeyCode::End => self.offset = self.max,
            _ => return false,
        }
        true
    }
}

impl ModalWindowState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct ModalContentArea {
    pub content: Rect,
}

/// Hover is visual only. Keep the keyboard selection and its marker intact.
pub(crate) fn highlight_hover(theme: ThemePreference, buf: &mut Buffer, rect: Rect) {
    let colors = theme.colors();
    let rect = rect.intersection(buf.area);
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            let cell = &mut buf[(x, y)];
            if cell.bg == rgb(colors.select_bg) || cell.bg == rgb(colors.slash_sel) {
                cell.modifier.insert(Modifier::UNDERLINED);
            } else {
                // The normal dim foreground loses contrast on the hover fill.
                // Preserve search matches, badges and other semantic colors.
                if cell.fg == rgb(colors.dim) && cell.bg == rgb(colors.background) {
                    cell.set_fg(rgb(colors.fg_secondary));
                }
                cell.set_bg(rgb(colors.permission_hover));
            }
        }
    }
}

/// The same viewport drives painting, scrolling and mouse targets.
pub(crate) fn paint_picker_rows(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    body: Rect,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    indices: &[usize],
    selected: Option<usize>,
    mut line: impl FnMut(usize, usize, bool) -> Line<'static>,
) {
    let visible = body.height as usize;
    let focus = selected
        .and_then(|i| indices.iter().position(|&j| i == j))
        .unwrap_or(0);
    let offset = focus
        .saturating_sub(visible / 2)
        .min(indices.len().saturating_sub(visible));
    let thumb = super::card::scrollbar_thumb(offset, indices.len(), visible);
    let width = body.width.saturating_sub(u16::from(thumb.is_some()));
    for (y, &index) in indices.iter().skip(offset).take(visible).enumerate() {
        let rect = Rect::new(body.x, body.y + y as u16, width, 1);
        frame.render_widget(line(index, width as usize, selected == Some(index)), rect);
        hits.push((index, rect, None));
    }
    if let Some(thumb) = thumb {
        super::card::paint_overlay_scrollbar(theme, frame, body, thumb);
    }
}

pub(crate) fn paint_details(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    body: Rect,
    scroll: &mut usize,
    lines: Vec<Line<'static>>,
) {
    let visible = body.height as usize;
    *scroll = (*scroll).min(lines.len().saturating_sub(visible));
    let thumb = super::card::scrollbar_thumb(*scroll, lines.len(), visible);
    for (y, line) in lines.into_iter().skip(*scroll).take(visible).enumerate() {
        frame.render_widget(line, Rect::new(body.x, body.y + y as u16, body.width, 1));
    }
    if let Some(thumb) = thumb {
        super::card::paint_overlay_scrollbar(theme, frame, body, thumb);
    }
}

/// Keep the failure visible even when the diagnostic spans several screens.
pub(crate) fn render_read_error(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    area: Rect,
    heading: &str,
    message: &str,
) {
    if area.is_empty() {
        return;
    }
    let message = tools::sanitize_display_text(message);
    let width = area.width as usize;
    let header = wrap_display(heading, width);
    let lines = wrap_display(&message, width.saturating_sub(1).max(1));
    if header.len() + lines.len() + usize::from(area.height >= 8) <= area.height as usize {
        chrome.error_scroll = None;
        render_centered_status(theme, frame.buffer_mut(), area, &[heading, &message]);
        return;
    }
    let height = (header.len() as u16).min(area.height.saturating_sub(1).max(1));
    frame.render_widget(
        Paragraph::new(header.join("\n"))
            .centered()
            .style(Modifier::BOLD),
        Rect::new(area.x, area.y, area.width, height),
    );
    let body = Rect::new(area.x, area.y + height, area.width, area.height - height);
    let scroll = chrome.error_scroll.get_or_insert_with(ErrorScroll::default);
    scroll.page = body.height as usize;
    scroll.max = lines.len().saturating_sub(scroll.page);
    paint_details(
        theme,
        frame,
        body,
        &mut scroll.offset,
        lines.into_iter().map(Line::from).collect(),
    );
}

/// Keep the list viewport in place when there are no rows to navigate.
pub(crate) fn render_empty_modal(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    state: &mut ModalWindowState,
    title: &str,
    messages: &[&str],
    shortcuts: &[&str],
) {
    let area = state.available_area.unwrap_or_else(|| frame.area());
    let cfg = ModalWindowConfig {
        title,
        shortcuts,
        sizing: ModalSizing::large(),
    };
    if let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, state, &cfg) {
        render_centered_status(theme, frame.buffer_mut(), areas.content, messages);
    }
}

/// Center the heading and wrapped guidance within the available body, below
/// any tabs or search bar. Leave space between them on taller terminals.
pub(crate) fn render_centered_status(
    theme: ThemePreference,
    buf: &mut Buffer,
    area: Rect,
    messages: &[&str],
) {
    if area.is_empty() {
        return;
    }
    let colors = theme.colors();
    let heading = Style::default()
        .fg(rgb(colors.fg))
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(rgb(colors.dim));
    let mut lines = Vec::new();
    for (index, text) in messages.iter().enumerate() {
        let style = if index == 0 { heading } else { dim };
        if index == 1 && area.height >= 8 {
            lines.push(Line::default());
        }
        lines.extend(
            wrap_display(text, area.width as usize)
                .into_iter()
                .map(|s| Line::styled(s, style)),
        );
    }
    if lines.len() > area.height as usize {
        lines = wrap_display("Resize to read all details.", area.width as usize)
            .into_iter()
            .map(|s| Line::styled(s, dim))
            .collect();
    }
    let height = lines.len().min(area.height as usize) as u16;
    let body = Rect::new(
        area.x,
        area.y + (area.height - height) / 2,
        area.width,
        height,
    );
    Paragraph::new(lines).centered().render(body, buf);
}

fn dim_with_gutter(available: u16, max_gutter: u16, min_keep: u16) -> u16 {
    available.saturating_sub(available.saturating_sub(min_keep).min(max_gutter))
}

pub fn compute_modal_dims(area: Rect, sizing: &ModalSizing) -> (u16, u16) {
    if sizing.fill {
        return (
            dim_with_gutter(area.width, 2, 23),
            dim_with_gutter(area.height, 2, 11).min(sizing.max_height),
        );
    }
    let max_width = area.width.saturating_sub(4).min(sizing.max_width);
    let preferred_width = (area.width as f32 * sizing.width_pct) as u16;
    let modal_width = preferred_width
        .min(max_width)
        .max(sizing.min_width)
        .min(area.width);
    let modal_height =
        dim_with_gutter(area.height, sizing.v_margin.saturating_mul(2), 22).min(sizing.max_height);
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

/// Shared geometry for painting and keyboard paging.
pub fn modal_regions(area: Rect, sizing: &ModalSizing, shortcuts: &[&str]) -> (Rect, Rect, Rect) {
    let (width, height) = compute_modal_dims(area, sizing);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let inner = popup.inner(ratatui::layout::Margin::new(1, 1));
    let hpad = if height < 16 { 1 } else { sizing.h_pad }.min(inner.width / 2);
    let vpad = if height < 16 { 0 } else { sizing.v_pad };
    let width = inner.width.saturating_sub(hpad * 2);
    let footer_height = if height < 16 {
        1
    } else {
        sizing
            .footer_lines
            .max(shortcuts_rows_needed(shortcuts, width))
    }
    .min(inner.height.saturating_sub(3));
    let content = Rect::new(
        inner.x + hpad,
        inner.y + vpad,
        width,
        inner.height.saturating_sub(vpad + footer_height),
    );
    let footer = Rect::new(
        inner.x + hpad,
        inner.bottom().saturating_sub(footer_height),
        width,
        footer_height,
    );
    (popup, content, footer)
}

pub fn render_modal_window(
    theme: ThemePreference,
    buf: &mut Buffer,
    area: Rect,
    state: &mut ModalWindowState,
    config: &ModalWindowConfig<'_>,
) -> Option<ModalContentArea> {
    let colors = theme.colors();
    state.picker_viewport = None;
    state.resume_delete_target = None;
    let (modal_area, content, footer) = modal_regions(area, &config.sizing, config.shortcuts);
    if modal_area.width < 20 || modal_area.height < 6 {
        state.popup_area = Some(area);
        state.close_button_rect = None;
        state.search_bar_rect = None;
        state.resume_tab_rects = None;
        clear_overlay_area(buf, area.union(state.composer_area));
        Block::default()
            .style(
                Style::default()
                    .fg(rgb(colors.fg))
                    .bg(rgb(colors.background)),
            )
            .render(area, buf);
        if area.width > 0 && area.height > 0 {
            buf.set_stringn(
                area.x,
                area.y,
                "Esc close / Resize",
                area.width as usize,
                Style::default().fg(rgb(colors.fg)),
            );
        }
        return None;
    }
    state.search_bar_rect = None;
    state.resume_tab_rects = None;
    state.popup_area = Some(modal_area);
    // Keep complete context rows above/below the dialog. Clear both gutters
    // alongside it so fragments of the composer or a wide glyph cannot leak.
    let mut band = Rect::new(area.x, modal_area.y, area.width, modal_area.height);
    // A partially covered draft looks like a second, broken input box. Keep
    // the layout intact for scroll anchoring, but clear the entire draft.
    if band.intersects(state.composer_area) {
        band = band.union(state.composer_area);
    }
    clear_overlay_area(buf, band);
    Block::default()
        .style(Style::default().bg(rgb(colors.background)))
        .render(band, buf);
    for rect in [
        Rect::new(area.x, area.y, area.width, modal_area.y - area.y),
        Rect::new(
            area.x,
            modal_area.bottom(),
            area.width,
            area.bottom() - modal_area.bottom(),
        ),
    ] {
        buf.set_style(rect, Style::default().add_modifier(Modifier::DIM));
    }
    Block::default()
        .style(
            Style::default()
                .fg(rgb(colors.fg))
                .bg(rgb(colors.background)),
        )
        .render(modal_area, buf);

    let border_style = Style::default().fg(rgb(colors.border_focus));
    let title_style = Style::default()
        .fg(rgb(colors.fg))
        .add_modifier(Modifier::BOLD);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style);
    if !config.title.is_empty() {
        let shown = modal_title_text(config.title, modal_area.width);
        let title = ratatui::text::Line::from(vec![
            Span::styled("\u{2500} ", border_style),
            Span::styled(shown, title_style),
            Span::styled(" \u{2500}", border_style),
        ]);
        block = block.title(title);
    }
    block.render(modal_area, buf);
    render_close_button(theme, buf, modal_area, state);

    if modal_area.height < 16 {
        let line = compact_footer_line(config.title, config.shortcuts, footer.width as usize);
        render_footer(theme, buf, footer, &[&line]);
    } else {
        render_footer(theme, buf, footer, config.shortcuts);
    }
    Some(ModalContentArea { content })
}

fn modal_title_text(title: &str, modal_width: u16) -> String {
    let close_reserve = 7usize;
    let prefix_w = UnicodeWidthStr::width("\u{2500} ");
    let suffix_w = UnicodeWidthStr::width(" \u{2500}");
    let avail = (modal_width as usize)
        .saturating_sub(close_reserve)
        .saturating_sub(1);
    let budget = avail.saturating_sub(prefix_w.saturating_add(suffix_w));
    truncate_ellipsis(title, budget)
}

fn compact_footer_line(title: &str, shortcuts: &[&str], footer_width: usize) -> String {
    if title.starts_with("Delete") {
        return "y/n · Esc".into();
    }
    let full = shortcuts.join(" · ");
    if full.width() <= footer_width {
        return full;
    }
    let action = shortcuts.iter().copied().find(|s| {
        s.starts_with("Enter")
            || *s == "↓ results"
            || *s == "r retry"
            || *s == "Ctrl+R reload"
            || *s == "Ctrl+R reconnect"
            || *s == "←/→/Tab page"
            || *s == "PgDn review"
            || *s == "Tab retry"
    });
    let esc = shortcuts
        .iter()
        .copied()
        .find(|s| s.contains("Esc"))
        .unwrap_or("Esc");
    if let Some(detail) = shortcuts.iter().find(|s| {
        matches!(
            **s,
            "←/→ expand"
                | "←/→ details"
                | "→ details"
                | "→ paths"
                | "↑/↓ scroll"
                | "PgUp/PgDn details"
        )
    }) {
        let key = match *detail {
            "←/→ expand" => "→ expand",
            "←/→ details" => "→ details",
            "PgUp/PgDn details" => "PgDn more",
            other => other,
        };
        let mut parts = vec![key];
        if let Some(action) = action {
            parts.push(action);
        }
        parts.push(esc);
        let long = parts.join(" · ");
        if long.width() <= footer_width {
            return long;
        }
        if let Some(action) = action {
            parts[1] = action.split_whitespace().next().unwrap_or(action);
            let short = parts.join(" · ");
            if short.width() <= footer_width {
                return short;
            }
        }
    }
    match action {
        None => esc.to_string(),
        Some(action) => {
            let long = format!("{action} · {esc}");
            if UnicodeWidthStr::width(long.as_str()) <= footer_width.max(1) {
                long
            } else {
                let key = action.split_whitespace().next().unwrap_or(action);
                let short = format!("{key} · {esc}");
                if short.width() <= footer_width {
                    short
                } else {
                    format!("{key} · Esc")
                }
            }
        }
    }
}

fn render_close_button(
    theme: ThemePreference,
    buf: &mut Buffer,
    modal_area: Rect,
    state: &mut ModalWindowState,
) {
    let colors = theme.colors();
    let close_cells = [" ", "[", "X", "]", " "];
    let close_width = close_cells.len() as u16;
    let close_rect = Rect {
        x: modal_area.x + modal_area.width.saturating_sub(close_width + 2),
        y: modal_area.y,
        width: close_width,
        height: 1,
    };
    let hovered = state
        .pointer_position
        .is_some_and(|point| close_rect.contains(point));
    let style = if hovered {
        Style::default()
            .fg(rgb(colors.background))
            .bg(rgb(colors.accent_primary))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(rgb(colors.dim))
    };
    for (offset, sym) in close_cells.iter().enumerate() {
        let col = close_rect.x + offset as u16;
        if let Some(cell) = buf.cell_mut((col, close_rect.y)) {
            cell.set_symbol(sym);
            cell.set_style(style);
        }
    }
    state.close_button_rect = Some(close_rect);
}

fn render_footer(theme: ThemePreference, buf: &mut Buffer, area: Rect, shortcuts: &[&str]) {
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
                cell.set_style(Style::default().fg(rgb(theme.colors().dim)));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModalListRowStyle {
    pub align: ModalListRightAlign,
    pub badge: Option<ModalListBadge>,
    pub dim_label: bool,
}

impl Default for ModalListRowStyle {
    fn default() -> Self {
        Self {
            align: ModalListRightAlign::Trailing,
            badge: None,
            dim_label: false,
        }
    }
}

#[cfg(test)]
pub fn modal_list_row_line(
    label: &str,
    right: &str,
    width: usize,
    selected: bool,
    kind: ModalListRowKind,
) -> Line<'static> {
    modal_list_row_line_with(
        crate::ThemePreference::Oscura,
        (label, right),
        width,
        selected,
        kind,
        ModalListRowStyle::default(),
        "",
    )
}

pub fn modal_list_row_line_with(
    theme: ThemePreference,
    (label, right): (&str, &str),
    width: usize,
    selected: bool,
    kind: ModalListRowKind,
    style: ModalListRowStyle,
    query: &str,
) -> Line<'static> {
    let colors = theme.colors();
    let ModalListRowStyle {
        align,
        badge,
        dim_label,
    } = style;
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
        (
            Style::default().fg(rgb(colors.dim)),
            Style::default().fg(rgb(colors.dim)),
        )
    } else if kind.is_header() {
        (
            Style::default().fg(rgb(colors.dim)),
            Style::default()
                .fg(rgb(colors.fg))
                .add_modifier(Modifier::BOLD),
        )
    } else if selected {
        let purple = Style::default()
            .fg(rgb(colors.accent_primary))
            .add_modifier(Modifier::BOLD);
        (purple, purple)
    } else {
        (
            Style::default().fg(rgb(colors.dim)),
            Style::default().fg(rgb(colors.fg)),
        )
    };
    let highlight_query = if selected { "" } else { query };
    let right_style = Style::default().fg(rgb(if selected {
        colors.fg_secondary
    } else {
        colors.dim
    }));

    let mut spans = Vec::new();
    spans.push(Span::styled(slot.to_string(), glyph_style));
    spans.extend(substring_spans(
        theme,
        label,
        &label_shown,
        highlight_query,
        label_style,
    ));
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
        spans.extend(substring_spans(
            theme,
            right,
            &right_shown,
            highlight_query,
            right_style,
        ));
    }

    let mut line = Line::from(spans);
    if selected {
        let used = line.width();
        if used < width {
            line.push_span(Span::raw(" ".repeat(width - used)));
        }
        line = line.patch_style(Style::default().bg(rgb(colors.select_bg)));
    }
    line
}

pub fn render_search_bar(
    theme: ThemePreference,
    buf: &mut Buffer,
    area: Rect,
    query: &str,
    active: bool,
) -> Option<Position> {
    let colors = theme.colors();
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let dim = Style::default().fg(rgb(colors.dim));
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
    let (shown, cursor_col) = edit_window(query, query.len(), cursor_limit + 1);
    buf.set_span(
        input_x,
        area.y,
        &Span::styled(shown.as_str(), Style::default().fg(rgb(colors.fg))),
        input_w,
    );
    if !active {
        return None;
    }
    let cursor_x = input_x.saturating_add(cursor_col as u16);
    if cursor_x < area.right() {
        if let Some(cell) = buf.cell_mut((cursor_x, area.y)) {
            cell.set_symbol(" ");
            cell.set_style(
                Style::default()
                    .fg(rgb(colors.fg))
                    .bg(rgb(colors.dim))
                    .add_modifier(Modifier::REVERSED),
            );
        }
        return Some(Position::new(cursor_x, area.y));
    }
    None
}

/// Keep the caret inside the editable part and count entries, not group headings.
pub(crate) fn paint_list_search(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    area: Rect,
    list: &super::modal_list::ModalListState,
    rows: &[super::modal_list::VisibleRow],
    groups: &[super::modal_list::ModalGroup<'_>],
) {
    let total = groups.iter().map(|g| g.items.len()).sum();
    let matches = if list.query.is_empty() {
        total
    } else {
        rows.iter().filter(|row| !row.is_header()).count()
    };
    paint_counted_search(theme, frame, area, list, matches, total);
}

pub(crate) fn paint_counted_search(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    mut area: Rect,
    list: &super::modal_list::ModalListState,
    matches: usize,
    total: usize,
) {
    if !list.query.is_empty() || list.search_active {
        let count = format!("{matches} / {total} ");
        let width = count.len() as u16;
        if area.width >= width + 16 {
            area.width -= width + 1;
            frame.buffer_mut().set_string(
                area.right() + 1,
                area.y,
                count,
                Style::default().fg(rgb(theme.colors().dim)),
            );
        }
    }
    paint_search_bar(theme, frame, area, &list.query, list.search_active);
}

pub fn paint_search_bar(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    area: Rect,
    query: &str,
    active: bool,
) {
    if let Some(pos) = render_search_bar(theme, frame.buffer_mut(), area, query, active) {
        frame.set_cursor_position(pos);
    }
}

pub fn paint_search_divider(theme: ThemePreference, buf: &mut Buffer, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = Style::default().fg(rgb(theme.colors().dim));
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

pub(super) fn truncate_ellipsis(text: &str, max: usize) -> String {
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

fn resume_dim(theme: ThemePreference) -> Style {
    Style::default().fg(rgb(theme.colors().dim))
}

fn resume_fg(theme: ThemePreference) -> Style {
    Style::default().fg(rgb(theme.colors().fg))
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

fn resume_meta_lines(
    theme: ThemePreference,
    label: &str,
    value: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let padded = format!("{label:<RESUME_LABEL_WIDTH$}");
    let value_budget = width.saturating_sub(
        UnicodeWidthStr::width(RESUME_TREE)
            .saturating_add(RESUME_LABEL_WIDTH)
            .saturating_add(RESUME_LABEL_GAP),
    );
    if value_budget < RESUME_LABEL_WIDTH {
        let wrap_w = width.saturating_sub(UnicodeWidthStr::width(RESUME_TREE));
        return wrap_card_lines(label, wrap_w)
            .into_iter()
            .map(|text| resume_tree_text_line(theme, &text, resume_dim(theme)))
            .chain(
                wrap_card_lines(value, wrap_w)
                    .into_iter()
                    .map(|text| resume_tree_text_line(theme, &text, resume_fg(theme))),
            )
            .collect();
    }
    wrap_card_lines(value, value_budget)
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            Line::from(vec![
                Span::styled(RESUME_TREE.to_string(), resume_dim(theme)),
                Span::styled(
                    if index == 0 {
                        padded.clone()
                    } else {
                        " ".repeat(RESUME_LABEL_WIDTH)
                    },
                    resume_dim(theme),
                ),
                Span::raw(" ".repeat(RESUME_LABEL_GAP)),
                Span::styled(text, resume_fg(theme)),
            ])
        })
        .collect()
}

fn resume_tree_text_line(theme: ThemePreference, text: &str, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(RESUME_TREE.to_string(), resume_dim(theme)),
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
    theme: ThemePreference,
    entry: &SessionPickerEntry,
    preview: Option<Result<&[TranscriptPreviewLine], &str>>,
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
    let mut lines = Vec::new();
    if let Some(result) = entry.last_turn_label() {
        lines.extend(resume_meta_lines(theme, "Last turn:", result, width));
    }
    for (label, value) in [
        ("Branch:", branch),
        ("Updated:", updated.as_str()),
        ("Session:", session.as_str()),
        ("Directory:", directory.as_str()),
        ("Created:", created.as_str()),
    ] {
        lines.extend(resume_meta_lines(theme, label, value, width));
    }
    lines.push(Line::from(Span::styled(
        RESUME_TREE_BLANK.to_string(),
        resume_dim(theme),
    )));
    lines.push(resume_tree_text_line(
        theme,
        "Conversation:",
        resume_dim(theme),
    ));
    let wrap_w = width.saturating_sub(UnicodeWidthStr::width(RESUME_TREE));
    match preview {
        None => {
            for text in wrap_card_lines("Loading transcript preview…", wrap_w) {
                lines.push(resume_tree_text_line(
                    theme,
                    &text,
                    resume_dim(theme).add_modifier(Modifier::ITALIC),
                ));
            }
        }
        Some(Ok(messages)) if !messages.is_empty() => {
            let mut painted = 0usize;
            for message in messages {
                let style = match message.speaker {
                    TranscriptSpeaker::User => resume_fg(theme).add_modifier(Modifier::ITALIC),
                    TranscriptSpeaker::Assistant => resume_dim(theme),
                };
                for wrapped in wrap_card_lines(&message.text, wrap_w) {
                    lines.push(resume_tree_text_line(theme, &wrapped, style));
                    painted = painted.saturating_add(1);
                }
            }
            if painted == 0 {
                for text in wrap_card_lines("No transcript preview available", wrap_w) {
                    lines.push(resume_tree_text_line(
                        theme,
                        &text,
                        resume_dim(theme).add_modifier(Modifier::ITALIC),
                    ));
                }
            }
        }
        Some(Ok(_)) => {
            for text in wrap_card_lines("No transcript preview available", wrap_w) {
                lines.push(resume_tree_text_line(
                    theme,
                    &text,
                    resume_dim(theme).add_modifier(Modifier::ITALIC),
                ));
            }
        }
        Some(Err(_)) => {
            for text in wrap_card_lines("Could not load transcript preview", wrap_w) {
                lines.push(resume_tree_text_line(theme, &text, resume_dim(theme)));
            }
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
                shortcuts: &["↑/↓ select", "Esc close"],
                sizing: ModalSizing::large(),
            };
            let content = render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg,
            )
            .expect("draw");
            assert!(content.content.width > 0);
            assert!(buf_has(f.buffer_mut(), "Skills"));
            assert!(buf_has(f.buffer_mut(), "[X]"));
            assert!(buf_has(f.buffer_mut(), "↑/↓ select"));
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
                shortcuts: &["↑/↓ select", "Esc close"],
                sizing: ModalSizing::full(),
            };
            assert!(render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg
            )
            .is_some());
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup, Rect::new(1, 1, 98, 38));
    }

    #[test]
    fn narrow_modal_title_does_not_overwrite_close_button() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(20, 12)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Delete this session?",
                shortcuts: &["y confirm", "n cancel"],
                sizing: ModalSizing::full(),
            };
            assert!(render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg
            )
            .is_some());
            let popup = state.popup_area.expect("popup");
            let close = state.close_button_rect.expect("close");
            let buf = f.buffer_mut();
            assert_eq!(buf[(close.x + 1, close.y)].symbol(), "[");
            assert_eq!(buf[(close.x + 2, close.y)].symbol(), "X");
            assert_eq!(buf[(close.x + 3, close.y)].symbol(), "]");
            let mut title = String::new();
            let mut x = popup.x;
            while x < close.x {
                let sym = buf[(x, popup.y)].symbol();
                title.push_str(sym);
                x = x.saturating_add(sym.width().max(1) as u16);
            }
            assert!(
                title.contains("Delete"),
                "title must remain readable beside [X]: {title:?}"
            );
            assert!(
                title.contains('\u{2026}'),
                "long title must ellipsize before [X]: {title:?}"
            );
        })
        .unwrap();
    }

    #[test]
    fn compact_help_footer_omits_enter() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Help",
                shortcuts: &["↑/↓ select", "←/→ fold", "Esc close"],
                sizing: ModalSizing::large(),
            };
            assert!(render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg
            )
            .is_some());
            let buf = f.buffer_mut();
            assert!(buf_has(buf, "Esc"));
            assert!(!buf_has(buf, "Enter select"));
            assert!(!buf_has(buf, "Enter · Esc"));
        })
        .unwrap();
    }

    #[test]
    fn compact_search_footer_keeps_results_action() {
        for width in [20, 36, 100] {
            for (title, sizing) in [
                ("Help", ModalSizing::large()),
                ("Settings", ModalSizing::large()),
                ("Skills", ModalSizing::large()),
                ("MCP servers", ModalSizing::large()),
                ("Resume session", ModalSizing::full()),
            ] {
                let mut state = ModalWindowState::new();
                let mut term = Terminal::new(TestBackend::new(width, 12)).unwrap();
                term.draw(|f| {
                    let area = f.area();
                    let cfg = ModalWindowConfig {
                        title,
                        shortcuts: crate::tui::overlays::SEARCH_MODAL_SHORTCUTS,
                        sizing,
                    };
                    assert!(render_modal_window(
                        ThemePreference::Oscura,
                        f.buffer_mut(),
                        area,
                        &mut state,
                        &cfg
                    )
                    .is_some());
                    assert!(state.popup_area.unwrap().height < 16);
                    let buf = f.buffer_mut();
                    if width == 20 {
                        assert!(buf_has(buf, "↓ · Esc"), "{title}, width={width}");
                    } else {
                        assert!(buf_has(buf, "↓ results"), "{title}, width={width}");
                        assert!(buf_has(buf, "Esc clear"), "{title}, width={width}");
                    }
                    assert!(!buf_has(buf, "Enter"), "{title}, width={width}");
                })
                .unwrap();
            }
        }
    }

    #[test]
    fn modal_dims_do_not_shrink_when_terminal_grows() {
        let large_11 = compute_modal_dims(Rect::new(0, 0, 80, 11), &ModalSizing::large());
        let large_12 = compute_modal_dims(Rect::new(0, 0, 80, 12), &ModalSizing::large());
        assert!(
            large_12.1 >= large_11.1,
            "large() height at 12 rows must not be shorter than at 11: {large_11:?} vs {large_12:?}"
        );
        let fill_23 = compute_modal_dims(Rect::new(0, 0, 23, 24), &ModalSizing::full());
        let fill_24 = compute_modal_dims(Rect::new(0, 0, 24, 24), &ModalSizing::full());
        assert!(
            fill_24.0 >= fill_23.0,
            "full() width at 24 cols must not be narrower than at 23: {fill_23:?} vs {fill_24:?}"
        );
        assert_eq!(
            compute_modal_dims(Rect::new(0, 0, 80, 24), &ModalSizing::large()).1,
            22,
            "80x24 large() keeps a 2-cell gutter so click-outside has a cell"
        );
        for sizing in [
            ModalSizing::large(),
            ModalSizing::medium(),
            ModalSizing::full(),
        ] {
            let mut prev_h = 0u16;
            for h in 1..=40 {
                let (_, mh) = compute_modal_dims(Rect::new(0, 0, 80, h), &sizing);
                assert!(
                    mh >= prev_h,
                    "{sizing:?} height shrank at terminal h={h}: {mh} < {prev_h}"
                );
                prev_h = mh;
            }
            let mut prev_w = 0u16;
            for w in 1..=40 {
                let (mw, _) = compute_modal_dims(Rect::new(0, 0, w, 24), &sizing);
                assert!(
                    mw >= prev_w,
                    "{sizing:?} width shrank at terminal w={w}: {mw} < {prev_w}"
                );
                prev_w = mw;
            }
        }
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
            assert!(render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg
            )
            .is_some());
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
            "↑/↓ select",
            "Enter run",
            "space toggle",
            "Ctrl+R reload",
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
            assert!(render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg
            )
            .is_some());
            assert!(
                buf_has(f.buffer_mut(), "Esc close"),
                "wrapped footer must keep the last shortcut"
            );
        })
        .unwrap();
    }

    #[test]
    fn too_small_draws_resize_and_escape_hint() {
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(19, 10)).unwrap();
        term.draw(|f| {
            let area = f.area();
            let cfg = ModalWindowConfig {
                title: "Help",
                shortcuts: &[],
                sizing: ModalSizing::large(),
            };
            assert!(render_modal_window(
                ThemePreference::Oscura,
                f.buffer_mut(),
                area,
                &mut state,
                &cfg
            )
            .is_none());
            assert!(buf_has(f.buffer_mut(), "Esc close"));
        })
        .unwrap();
        assert_eq!(state.popup_area, Some(Rect::new(0, 0, 19, 10)));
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
    fn selected_plain_leaf_uses_chevron_and_primary_accent() {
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
        assert_eq!(caret.style.fg, Some(rgb(ACCENT_PRIMARY)), "{caret:?}");
        assert_eq!(title.style.fg, Some(rgb(ACCENT_PRIMARY)), "{title:?}");
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("just now"))
            .expect("meta");
        assert_eq!(
            meta.style.fg,
            Some(rgb(ThemePreference::Oscura.colors().fg_secondary)),
            "{meta:?}"
        );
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
    fn selected_expandable_leaf_keeps_fold_glyph_in_primary_accent() {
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
        assert_eq!(caret.style.fg, Some(rgb(ACCENT_PRIMARY)));
        assert_eq!(title.style.fg, Some(rgb(ACCENT_PRIMARY)));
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
        let pos = render_search_bar(
            ThemePreference::Oscura,
            &mut buf,
            Rect::new(0, 0, 40, 1),
            "",
            true,
        );
        let mut row = String::new();
        for x in 0..40 {
            row.push_str(buf[(x, 0)].symbol());
        }
        assert!(row.contains("search:"), "{row:?}");
        assert!(!row.contains("Type to search"), "{row:?}");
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
        render_search_bar(
            ThemePreference::Oscura,
            &mut buf,
            Rect::new(0, 0, 40, 1),
            "code",
            true,
        );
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
        let pos = render_search_bar(
            ThemePreference::Oscura,
            &mut buf,
            Rect::new(0, 0, 40, 1),
            "",
            false,
        );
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
        paint_search_divider(ThemePreference::Oscura, &mut buf, Rect::new(0, 0, 8, 1));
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
            ThemePreference::Oscura,
            ("codebase-memory", "~/.agents/skills  Use the graph"),
            80,
            false,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRowStyle {
                align: ModalListRightAlign::FollowTitle,
                ..ModalListRowStyle::default()
            },
            "",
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
            ThemePreference::Oscura,
            ("catchup", "~/.agents/skills"),
            60,
            false,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRowStyle {
                align: ModalListRightAlign::FollowTitle,
                badge: Some(ModalListBadge {
                    text: "[disabled]",
                    fg: ACCENT_ERROR,
                }),
                dim_label: true,
            },
            "",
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
    fn modal_search_keeps_disabled_badge_and_selection_background() {
        for selected in [false, true] {
            let line = modal_list_row_line_with(
                ThemePreference::Oscura,
                ("catchup", "~/.agents/skills"),
                60,
                selected,
                ModalListRowKind::Leaf { collapsed: None },
                ModalListRowStyle {
                    align: ModalListRightAlign::FollowTitle,
                    badge: Some(ModalListBadge {
                        text: "[disabled]",
                        fg: ACCENT_ERROR,
                    }),
                    dim_label: true,
                },
                "UP",
            );
            let plain = line
                .spans
                .iter()
                .find(|span| span.content.starts_with("catch"))
                .unwrap();
            assert_eq!(
                plain.style.fg,
                Some(rgb(if selected { ACCENT_PRIMARY } else { DIM }))
            );
            assert_eq!(plain.style.add_modifier.contains(Modifier::BOLD), selected);
            if !selected {
                let matched = line.spans.iter().find(|span| span.content == "up").unwrap();
                assert_eq!(matched.style.fg, Some(rgb(ACCENT_PRIMARY)));
                assert!(matched.style.add_modifier.contains(Modifier::BOLD));
            }
            let badge = line
                .spans
                .iter()
                .find(|span| span.content == "[disabled]")
                .unwrap();
            assert_eq!(badge.style.fg, Some(rgb(ACCENT_ERROR)));
            assert_eq!(line.style.bg, selected.then_some(rgb(SELECT_BG)));
        }
    }

    #[test]
    fn selected_modal_rows_have_identical_styles_with_and_without_search() {
        for kind in [
            ModalListRowKind::Header { collapsed: false },
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRowKind::Leaf {
                collapsed: Some(true),
            },
        ] {
            let render = |query| {
                modal_list_row_line_with(
                    ThemePreference::Oscura,
                    ("Permission mode", "default"),
                    60,
                    true,
                    kind,
                    ModalListRowStyle {
                        align: ModalListRightAlign::Trailing,
                        badge: Some(ModalListBadge {
                            text: "[disabled]",
                            fg: ACCENT_ERROR,
                        }),
                        dim_label: true,
                    },
                    query,
                )
            };
            let direct_selection = render("");
            for query in ["per", "DEFAULT", "missing"] {
                assert_eq!(render(query), direct_selection);
            }
        }
    }

    #[test]
    fn disabled_selected_skill_keeps_error_badge_and_purple_title() {
        let line = modal_list_row_line_with(
            ThemePreference::Oscura,
            ("catchup", "~/.agents/skills"),
            60,
            true,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRowStyle {
                align: ModalListRightAlign::FollowTitle,
                badge: Some(ModalListBadge {
                    text: "[disabled]",
                    fg: ACCENT_ERROR,
                }),
                dim_label: false,
            },
            "",
        );
        assert!(line_text(&line).starts_with("› "), "{}", line_text(&line));
        let name = line
            .spans
            .iter()
            .find(|span| span.content.contains("catchup"))
            .expect("name");
        assert_eq!(name.style.fg, Some(rgb(ACCENT_PRIMARY)), "{name:?}");
        let badge = line
            .spans
            .iter()
            .find(|span| span.content.contains("[disabled]"))
            .expect("badge");
        assert_eq!(badge.style.fg, Some(rgb(ACCENT_ERROR)), "{badge:?}");
        assert_eq!(line.style.bg, Some(rgb(SELECT_BG)), "{line:?}");
    }
}
