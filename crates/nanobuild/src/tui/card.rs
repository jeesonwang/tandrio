use std::ops::Range;

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{wrap_display, BRANCH, DIM, FG, INPUT_FOCUS, SLASH_SEL};

pub(crate) const MAX_BODY_ROWS: usize = 8;

pub(crate) struct PermissionCardState {
    pub(crate) tool_name: String,
    pub(crate) summary: String,
    pub(crate) body_scroll: usize,
}

impl PermissionCardState {
    pub(crate) fn new(tool_name: &str, summary: &str) -> Self {
        Self {
            tool_name: tool_name.to_string(),
            summary: summary.to_string(),
            body_scroll: 0,
        }
    }

    pub(crate) fn scroll_by(&mut self, delta: i32, visible: usize, body_len: usize) {
        let max = body_len.saturating_sub(visible);
        if delta < 0 {
            self.body_scroll = self
                .body_scroll
                .saturating_sub((delta.unsigned_abs()) as usize);
        } else {
            self.body_scroll = self.body_scroll.saturating_add(delta as usize).min(max);
        }
        self.body_scroll = self.body_scroll.min(max);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CardLayout {
    pub outer: Rect,
    pub header: Rect,
    pub body: Rect,
    pub footer: Rect,
    pub visible_body: Range<usize>,
    pub row_hits: Vec<(usize, Rect)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayoutMode {
    Normal,
    PermissionTiny,
    SlashTiny,
}

#[derive(Clone, Debug)]
pub(crate) struct LayoutRequest {
    pub width: u16,
    pub height: u16,
    pub permission: bool,
    pub permission_body_lines: usize,
    pub permission_footer_lines: u16,
    pub slash_rows: usize,
    pub confirmation: bool,
    pub cue: bool,
    pub toast: bool,
    pub status: bool,
    pub input_content_rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenLayout {
    pub mode: LayoutMode,
    pub header: Rect,
    pub transcript: Rect,
    pub card: Rect,
    pub confirmation: Rect,
    pub cue: Rect,
    pub toast: Rect,
    pub status: Rect,
    pub input: Rect,
    pub footer: Rect,
}

impl ScreenLayout {
    pub(crate) fn heights_sum(&self) -> u16 {
        let stacked = self
            .header
            .height
            .saturating_add(self.transcript.height)
            .saturating_add(self.confirmation.height)
            .saturating_add(self.cue.height)
            .saturating_add(self.toast.height)
            .saturating_add(self.status.height)
            .saturating_add(self.input.height)
            .saturating_add(self.footer.height);
        if self.mode == LayoutMode::Normal {
            stacked
        } else {
            stacked.saturating_add(self.card.height)
        }
    }
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn truncate_width(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut cols = 0usize;
    for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text, true) {
        let w = UnicodeWidthStr::width(grapheme);
        if cols.saturating_add(w) > max {
            break;
        }
        out.push_str(grapheme);
        cols = cols.saturating_add(w);
    }
    out
}

pub(crate) fn permission_title(width: u16) -> &'static str {
    const FULL: &str = "Permission required";
    const SHORT: &str = "Permission";
    let budget = (width as usize).saturating_sub(4);
    if UnicodeWidthStr::width(FULL) <= budget {
        FULL
    } else {
        SHORT
    }
}

pub(crate) fn permission_footer(inner_width: usize) -> Vec<String> {
    let full = "[y] Allow once  [a] This session [n] Deny";
    if UnicodeWidthStr::width(full) <= inner_width {
        return vec![full.to_string()];
    }
    let compact = ["y once · n deny", "a session"];
    if compact
        .iter()
        .all(|line| UnicodeWidthStr::width(*line) <= inner_width)
    {
        return compact.iter().map(|line| (*line).to_string()).collect();
    }
    vec![truncate_width("y / a / n", inner_width)]
}

pub(crate) fn wrap_card_lines(text: &str, inner_width: usize) -> Vec<String> {
    if inner_width == 0 {
        return Vec::new();
    }
    wrap_display(text, inner_width)
}

pub(crate) fn slash_row(
    command: &str,
    help: &str,
    selected: bool,
    inner_width: usize,
    show_help: bool,
) -> Line<'static> {
    if inner_width == 0 {
        return Line::default();
    }
    let marker = if selected { "› " } else { "  " };
    let command_text = truncate_width(&format!("{marker}{command}"), inner_width);
    let mut spans = vec![Span::styled(
        command_text.clone(),
        Style::default().fg(rgb(BRANCH)),
    )];
    if show_help && !help.is_empty() {
        let used = UnicodeWidthStr::width(command_text.as_str());
        let budget = inner_width.saturating_sub(used.saturating_add(1));
        if budget > 0 {
            let help = truncate_width(help, budget);
            if !help.is_empty() {
                spans.push(Span::styled(
                    format!(" {help}"),
                    Style::default().fg(rgb(DIM)),
                ));
            }
        }
    }
    Line::from(spans)
}

pub(crate) fn layout_card(
    area: Rect,
    header_lines: u16,
    body_lines: usize,
    footer_lines: u16,
    body_scroll: usize,
) -> CardLayout {
    if area.width == 0 || area.height == 0 {
        let empty = Rect::new(area.x, area.y, area.width, 0);
        return CardLayout {
            outer: area,
            header: empty,
            body: empty,
            footer: empty,
            visible_body: 0..0,
            row_hits: Vec::new(),
        };
    }

    let mut top = 1u16;
    let mut bottom = 1u16;
    let mut footer_h = footer_lines;
    let mut header_h = header_lines;
    let mut body_h = (body_lines.min(MAX_BODY_ROWS) as u16).min(area.height);

    let fits = |top: u16, bottom: u16, header_h: u16, body_h: u16, footer_h: u16| {
        top.saturating_add(bottom)
            .saturating_add(header_h)
            .saturating_add(body_h)
            .saturating_add(footer_h)
            <= area.height
    };

    while !fits(top, bottom, header_h, body_h, footer_h) && body_h > 0 {
        body_h -= 1;
    }
    while !fits(top, bottom, header_h, body_h, footer_h) && header_h > 0 {
        header_h -= 1;
    }
    if !fits(top, bottom, header_h, body_h, footer_h) && bottom > 0 {
        bottom = 0;
    }
    while !fits(top, bottom, header_h, body_h, footer_h) && footer_h > 1 {
        footer_h -= 1;
    }
    if !fits(top, bottom, header_h, body_h, footer_h) {
        if footer_h > 0 && area.height >= 2 {
            top = 1;
            bottom = 0;
            header_h = 0;
            body_h = 0;
            footer_h = area.height.saturating_sub(1);
        } else if footer_h > 0 {
            top = 0;
            bottom = 0;
            header_h = 0;
            body_h = 0;
            footer_h = area.height;
        } else {
            top = area.height.min(1);
            bottom = 0;
            header_h = 0;
            body_h = area.height.saturating_sub(top);
        }
    }

    let used = top
        .saturating_add(bottom)
        .saturating_add(header_h)
        .saturating_add(body_h)
        .saturating_add(footer_h);
    let mut extra = area.height.saturating_sub(used);
    let max_body = (body_lines.min(MAX_BODY_ROWS) as u16).min(area.height);
    let grow_body = max_body.saturating_sub(body_h).min(extra);
    body_h = body_h.saturating_add(grow_body);
    extra = extra.saturating_sub(grow_body);
    let grow_header = header_lines.saturating_sub(header_h).min(extra);
    header_h = header_h.saturating_add(grow_header);

    let inner_x = if area.width >= 2 {
        area.x.saturating_add(1)
    } else {
        area.x
    };
    let inner_w = area
        .width
        .saturating_sub(if area.width >= 2 { 2 } else { 0 });
    let mut y = area.y.saturating_add(top);
    let header = Rect::new(inner_x, y, inner_w, header_h);
    y = y.saturating_add(header_h);
    let body = Rect::new(inner_x, y, inner_w, body_h);
    let footer_y = area
        .y
        .saturating_add(area.height.saturating_sub(bottom).saturating_sub(footer_h));
    let footer = Rect::new(inner_x, footer_y, inner_w, footer_h);

    let vis = body_h as usize;
    let max_scroll = body_lines.saturating_sub(vis);
    let scroll = body_scroll.min(max_scroll);
    let end = scroll.saturating_add(vis).min(body_lines);
    let visible_body = scroll..end;
    let row_hits = visible_body
        .clone()
        .enumerate()
        .map(|(row, idx)| {
            (
                idx,
                Rect::new(body.x, body.y.saturating_add(row as u16), body.width, 1),
            )
        })
        .collect();

    CardLayout {
        outer: area,
        header,
        body,
        footer,
        visible_body,
        row_hits,
    }
}

fn preferred_card_height(req: &LayoutRequest) -> u16 {
    if req.permission {
        let foot = req.permission_footer_lines.clamp(1, 2);
        2u16.saturating_add(1)
            .saturating_add(req.permission_body_lines.min(MAX_BODY_ROWS) as u16)
            .saturating_add(foot)
    } else if req.slash_rows > 0 {
        2u16.saturating_add(req.slash_rows.min(MAX_BODY_ROWS) as u16)
    } else {
        0
    }
}

fn useful_card_height(req: &LayoutRequest) -> u16 {
    if req.permission {
        let foot = req.permission_footer_lines.clamp(1, 2);
        let body = u16::from(req.permission_body_lines > 0);
        2u16.saturating_add(1)
            .saturating_add(body)
            .saturating_add(foot)
    } else if req.slash_rows > 0 {
        3
    } else {
        0
    }
}

fn stack_screen(mode: LayoutMode, width: u16, height: u16, mut parts: [u16; 9]) -> ScreenLayout {
    let mut total = parts
        .iter()
        .fold(0u16, |acc, part| acc.saturating_add(*part));
    if total > height {
        let mut extra = total.saturating_sub(height);
        for part in parts.iter_mut().rev() {
            let cut = (*part).min(extra);
            *part = part.saturating_sub(cut);
            extra = extra.saturating_sub(cut);
            if extra == 0 {
                break;
            }
        }
    }
    total = parts
        .iter()
        .fold(0u16, |acc, part| acc.saturating_add(*part));
    if total > height {
        parts = [0; 9];
    }
    let mut y = 0u16;
    let rects = parts.map(|part| {
        let h = part.min(height.saturating_sub(y));
        let rect = Rect::new(0, y, width, h);
        y = y.saturating_add(h);
        rect
    });
    ScreenLayout {
        mode,
        header: rects[0],
        transcript: rects[1],
        card: rects[2],
        confirmation: rects[3],
        cue: rects[4],
        toast: rects[5],
        status: rects[6],
        input: rects[7],
        footer: rects[8],
    }
}

fn allocate_stacked_screen(req: LayoutRequest) -> ScreenLayout {
    let h = req.height;
    let w = req.width;
    if h == 0 {
        return stack_screen(LayoutMode::Normal, w, h, [0; 9]);
    }

    let has_perm = req.permission;
    let has_slash = !has_perm && req.slash_rows > 0;
    let preferred_card = preferred_card_height(&req);
    let useful_card = useful_card_height(&req);

    let mut header = 1u16;
    let mut footer = 1u16;
    let mut status = u16::from(req.status);
    let mut toast = u16::from(req.toast);
    let mut cue = u16::from(req.cue && !has_perm && !has_slash);
    let mut confirmation = if req.confirmation { 2u16 } else { 0 }.min(h);
    let desired_input = req.input_content_rows.clamp(1, 6).saturating_add(2);
    let mut input = desired_input;
    let mut card = preferred_card;

    let chrome = |header: u16,
                  card: u16,
                  confirmation: u16,
                  cue: u16,
                  toast: u16,
                  status: u16,
                  input: u16,
                  footer: u16| {
        header
            .saturating_add(card)
            .saturating_add(confirmation)
            .saturating_add(cue)
            .saturating_add(toast)
            .saturating_add(status)
            .saturating_add(input)
            .saturating_add(footer)
    };
    let refresh = |header: u16,
                   card: u16,
                   confirmation: u16,
                   cue: u16,
                   toast: u16,
                   status: u16,
                   input: u16,
                   footer: u16| {
        chrome(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        )
        .saturating_add(1)
            <= h
    };
    let mut fits_with_trans = refresh(
        header,
        card,
        confirmation,
        cue,
        toast,
        status,
        input,
        footer,
    );

    if !fits_with_trans {
        toast = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        cue = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }
    while !fits_with_trans && card > useful_card {
        card -= 1;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }
    while !fits_with_trans && input > 3 {
        input -= 1;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        status = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        header = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        footer = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        );
    }

    if !fits_with_trans && has_perm {
        let card_h = h.saturating_sub(confirmation);
        return stack_screen(
            LayoutMode::PermissionTiny,
            w,
            h,
            [0, 0, card_h, confirmation, 0, 0, 0, 0, 0],
        );
    }

    if !fits_with_trans && has_slash {
        input = 3.min(h);
        let remain = h.saturating_sub(input);
        if remain < 3 {
            confirmation = 0;
        }
        let mut card_h = h.saturating_sub(input).saturating_sub(confirmation);
        if card_h == 0 && h >= 1 {
            card_h = 1.min(h);
            input = h.saturating_sub(card_h).saturating_sub(confirmation);
        }
        return stack_screen(
            LayoutMode::SlashTiny,
            w,
            h,
            [0, 0, card_h, confirmation, 0, 0, 0, input, 0],
        );
    }

    if !fits_with_trans
        && chrome(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        ) > h
    {
        confirmation = confirmation.min(h.saturating_sub(input.min(h)));
        input = input.min(h);
        card = card.min(h.saturating_sub(input).saturating_sub(confirmation));
        header = 0;
        footer = 0;
        status = 0;
        toast = 0;
        cue = 0;
    }

    let mut extra = h.saturating_sub(chrome(
        header,
        card,
        confirmation,
        cue,
        toast,
        status,
        input,
        footer,
    ));
    let mut trans = 0u16;
    if extra > 0 {
        trans = 1;
        extra -= 1;
    }
    if extra > 0 && card > 0 {
        let grow = extra.min(preferred_card.saturating_sub(card));
        card = card.saturating_add(grow);
        extra = extra.saturating_sub(grow);
    }
    if extra > 0 && input < desired_input {
        let grow = extra.min(desired_input.saturating_sub(input));
        input = input.saturating_add(grow);
        extra = extra.saturating_sub(grow);
    }
    trans = trans.saturating_add(extra);

    stack_screen(
        LayoutMode::Normal,
        w,
        h,
        [
            header,
            trans,
            card,
            confirmation,
            cue,
            toast,
            status,
            input,
            footer,
        ],
    )
}

pub(crate) fn allocate_screen(req: LayoutRequest) -> ScreenLayout {
    let has_card = req.permission || req.slash_rows > 0;
    if !has_card {
        return allocate_stacked_screen(req);
    }

    let mut fallback = allocate_stacked_screen(req.clone());
    let mut base_req = req.clone();
    base_req.permission = false;
    base_req.permission_body_lines = 0;
    base_req.slash_rows = 0;
    let mut base = allocate_stacked_screen(base_req);
    let useful = useful_card_height(&req);
    if base.transcript.height < useful {
        if fallback.mode == LayoutMode::Normal {
            fallback.mode = if req.permission {
                LayoutMode::PermissionTiny
            } else {
                LayoutMode::SlashTiny
            };
        }
        return fallback;
    }

    let height = preferred_card_height(&req).min(base.transcript.height);
    base.card = Rect::new(
        base.transcript.x,
        base.transcript.bottom().saturating_sub(height),
        base.transcript.width,
        height,
    );
    base
}

pub(crate) fn render_card(
    frame: &mut Frame<'_>,
    layout: &CardLayout,
    title: &str,
    header_lines: &[String],
    body_lines: &[Line<'static>],
    footer_lines: &[String],
    selected: Option<usize>,
) {
    if layout.outer.width == 0 || layout.outer.height == 0 {
        return;
    }

    frame.render_widget(Clear, layout.outer);

    let first_inner_y = if layout.header.height > 0 {
        layout.header.y
    } else if layout.body.height > 0 {
        layout.body.y
    } else {
        layout.footer.y
    };
    let has_top = first_inner_y > layout.outer.y;
    let last_end = layout
        .footer
        .y
        .saturating_add(layout.footer.height)
        .max(layout.body.y.saturating_add(layout.body.height))
        .max(layout.header.y.saturating_add(layout.header.height));
    let has_bottom = last_end < layout.outer.y.saturating_add(layout.outer.height);

    let mut borders = Borders::NONE;
    if has_top || has_bottom {
        borders |= Borders::LEFT | Borders::RIGHT;
    }
    if has_top {
        borders |= Borders::TOP;
    }
    if has_bottom {
        borders |= Borders::BOTTOM;
    }

    let mut block = Block::default()
        .borders(borders)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(INPUT_FOCUS)));
    if has_top && !title.is_empty() {
        block = block.title(Span::styled(
            format!(" {title} "),
            Style::default().fg(rgb(FG)),
        ));
    }
    frame.render_widget(block, layout.outer);

    let paint_plain = |frame: &mut Frame<'_>,
                       lines: &[String],
                       area: Rect,
                       start: usize| {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let width = area.width as usize;
        let rows: Vec<Line> = (0..area.height as usize)
            .map(|row| {
                let idx = start.saturating_add(row);
                let text = lines
                    .get(idx)
                    .map(|line| truncate_width(line, width))
                    .unwrap_or_default();
                Line::from(Span::styled(text, Style::default().fg(rgb(FG))))
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), area);
    };

    let paint_body = |frame: &mut Frame<'_>,
                 lines: &[Line<'static>],
                 area: Rect,
                 start: usize,
                 selected: Option<usize>| {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let width = area.width as usize;
        let rows: Vec<Line> = (0..area.height as usize)
            .map(|row| {
                let idx = start.saturating_add(row);
                let mut line = lines.get(idx).cloned().unwrap_or_default();
                if selected == Some(idx) {
                    let used = line.width();
                    if used < width {
                        line.push_span(Span::raw(" ".repeat(width - used)));
                    }
                    line = line.patch_style(Style::default().bg(rgb(SLASH_SEL)));
                }
                line
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), area);
    };

    paint_plain(frame, header_lines, layout.header, 0);
    paint_body(
        frame,
        body_lines,
        layout.body,
        layout.visible_body.start,
        selected,
    );
    paint_plain(frame, footer_lines, layout.footer, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(w: u16, h: u16) -> Rect {
        Rect::new(0, 0, w, h)
    }

    fn req(width: u16, height: u16) -> LayoutRequest {
        LayoutRequest {
            width,
            height,
            permission: false,
            permission_body_lines: 0,
            permission_footer_lines: 1,
            slash_rows: 0,
            confirmation: false,
            cue: false,
            toast: false,
            status: false,
            input_content_rows: 1,
        }
    }

    #[test]
    fn body_max_eight_rows_header_and_footer_fixed() {
        let area = area(80, 24);
        let layout = layout_card(area, 1, 20, 1, 0);
        assert_eq!(layout.visible_body.len(), 8);
        assert_eq!(layout.body.height, 8);
        assert_eq!(layout.header.height, 1);
        assert_eq!(layout.footer.height, 1);
        assert!(
            layout
                .header
                .height
                .saturating_add(layout.body.height)
                .saturating_add(layout.footer.height)
                <= area.height
        );

        let scrolled = layout_card(area, 1, 20, 1, 5);
        assert_eq!(scrolled.header, layout.header);
        assert_eq!(scrolled.body, layout.body);
        assert_eq!(scrolled.footer, layout.footer);
        assert_eq!(scrolled.visible_body, 5..13);
        assert_eq!(scrolled.row_hits.len(), 8);
        assert_eq!(scrolled.row_hits[0].0, 5);
        assert_eq!(scrolled.row_hits[0].1.y, scrolled.body.y);
    }

    #[test]
    fn page_up_page_down_clamp_body_scroll() {
        let area = area(80, 24);
        let overflow = layout_card(area, 1, 20, 1, 10_000);
        assert_eq!(overflow.visible_body, 12..20);

        let mut state = PermissionCardState::new("bash", "x");
        state.body_scroll = 0;
        state.scroll_by(-8, 8, 20);
        assert_eq!(state.body_scroll, 0);
        state.scroll_by(8, 8, 20);
        assert_eq!(state.body_scroll, 8);
        state.scroll_by(8, 8, 20);
        assert_eq!(state.body_scroll, 12);
        state.scroll_by(8, 8, 20);
        assert_eq!(state.body_scroll, 12);
        state.scroll_by(-8, 8, 20);
        assert_eq!(state.body_scroll, 4);
    }

    #[test]
    fn permission_footer_has_three_width_tiers() {
        let full = permission_footer(80);
        assert_eq!(full.len(), 1);
        assert!(full[0].contains("[y] Allow once"));
        assert!(full[0].contains("[a] This session"));
        assert!(full[0].contains("[n] Deny"));

        let compact = permission_footer(18);
        assert_eq!(compact.len(), 2);
        assert!(compact.iter().any(|l| l.contains("y once")));
        assert!(compact.iter().any(|l| l.contains("a session")));
        assert!(compact
            .iter()
            .all(|l| UnicodeWidthStr::width(l.as_str()) <= 18));

        let keys = permission_footer(10);
        assert_eq!(keys, vec!["y / a / n".to_string()]);
    }

    #[test]
    fn permission_title_shortens_when_narrow() {
        assert_eq!(permission_title(80), "Permission required");
        assert_eq!(permission_title(20), "Permission");
    }

    #[test]
    fn layout_card_constraints_fit_area() {
        for (w, h) in [
            (20, 6),
            (40, 10),
            (80, 24),
            (20, 3),
            (12, 4),
            (1, 1),
            (8, 2),
        ] {
            let area = area(w, h);
            let layout = layout_card(area, 1, 12, 2, 0);
            assert_eq!(layout.outer, area);
            let inner = layout
                .header
                .height
                .saturating_add(layout.body.height)
                .saturating_add(layout.footer.height);
            assert!(
                inner <= area.height,
                "{w}x{h}: inner {inner} exceeds {}",
                area.height
            );
            if layout.body.height > 8 {
                panic!("body taller than 8 at {w}x{h}");
            }
        }
    }

    #[test]
    fn screen_constraint_sum_never_exceeds_area() {
        let sizes = [
            (20, 6),
            (40, 10),
            (80, 24),
            (20, 3),
            (10, 5),
            (1, 1),
            (80, 12),
        ];
        for (w, h) in sizes {
            for permission in [false, true] {
                for slash in [0usize, 8] {
                    for confirmation in [false, true] {
                        for cue in [false, true] {
                            for toast in [false, true] {
                                for status in [false, true] {
                                    let mut r = req(w, h);
                                    r.permission = permission;
                                    r.permission_body_lines = if permission { 20 } else { 0 };
                                    r.permission_footer_lines =
                                        permission_footer(w.saturating_sub(2) as usize).len()
                                            as u16;
                                    r.slash_rows = if permission { 0 } else { slash };
                                    r.confirmation = confirmation;
                                    r.cue = cue;
                                    r.toast = toast;
                                    r.status = status;
                                    r.input_content_rows = 6;
                                    let screen = allocate_screen(r);
                                    assert!(
                                        screen.heights_sum() <= h,
                                        "{w}x{h} perm={permission} slash={slash} conf={confirmation} cue={cue} toast={toast} status={status}: sum {} > {h} mode={:?}",
                                        screen.heights_sum(),
                                        screen.mode
                                    );
                                    if screen.mode == LayoutMode::Normal && screen.card.height > 0 {
                                        assert!(
                                            screen.card.y >= screen.transcript.y
                                                && screen.card.bottom()
                                                    <= screen.transcript.bottom(),
                                            "normal card must overlay the transcript at {w}x{h}"
                                        );
                                    }
                                    let mut parts = vec![screen.header, screen.transcript];
                                    if screen.mode != LayoutMode::Normal {
                                        parts.push(screen.card);
                                    }
                                    parts.extend([
                                        screen.confirmation,
                                        screen.cue,
                                        screen.toast,
                                        screen.status,
                                        screen.input,
                                        screen.footer,
                                    ]);
                                    let mut y = 0u16;
                                    for part in parts {
                                        if part.height == 0 {
                                            continue;
                                        }
                                        assert_eq!(
                                            part.y, y,
                                            "stack gap/overlap at y={y} vs {}",
                                            part.y
                                        );
                                        y = y.saturating_add(part.height);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tiny_modes_at_20x6() {
        let mut perm = req(20, 6);
        perm.permission = true;
        perm.permission_body_lines = 8;
        perm.permission_footer_lines = 2;
        perm.cue = true;
        perm.toast = true;
        perm.status = true;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert_eq!(screen.card.height, 6);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.transcript.height, 0);
        assert_eq!(screen.status.height, 0);
        assert_eq!(screen.input.height, 0);
        assert_eq!(screen.footer.height, 0);
        assert_eq!(screen.cue.height, 0);
        assert_eq!(screen.toast.height, 0);
        let card = layout_card(screen.card, 1, 8, 2, 0);
        assert_eq!(card.header.height, 1);
        assert_eq!(card.body.height, 1);
        assert_eq!(card.footer.height, 2);

        let mut slash = req(20, 6);
        slash.slash_rows = 8;
        slash.status = true;
        let screen = allocate_screen(slash);
        assert_eq!(screen.mode, LayoutMode::SlashTiny);
        assert_eq!(screen.input.height, 3);
        assert_eq!(screen.card.height, 3);
        assert_eq!(screen.transcript.height, 0);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.footer.height, 0);
        let card = layout_card(screen.card, 0, 8, 0, 0);
        assert_eq!(card.body.height, 1);

        let none = allocate_screen(req(20, 6));
        assert_eq!(none.mode, LayoutMode::Normal);
        assert_eq!(none.input.height, 3);
        assert_eq!(none.transcript.height, 1);
    }

    #[test]
    fn permission_tiny_before_cutting_useful_card() {
        let mut perm = req(20, 8);
        perm.permission = true;
        perm.permission_body_lines = 8;
        perm.permission_footer_lines = 2;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert_eq!(screen.card.height, 8);
        assert_eq!(screen.input.height, 0);
        assert_eq!(screen.transcript.height, 0);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.status.height, 0);
        let card = layout_card(screen.card, 1, 8, 2, 0);
        assert_eq!(card.header.height, 1);
        assert!(
            card.body.height >= 1,
            "tool + one summary stay visible at 20x8"
        );
        assert_eq!(card.footer.height, 2);
    }

    #[test]
    fn toast_cut_before_cue_at_normal_height() {
        let mut r = req(80, 24);
        r.cue = true;
        r.toast = true;
        r.status = true;
        let screen = allocate_screen(r);
        assert_eq!(screen.mode, LayoutMode::Normal);
        assert_eq!(screen.cue.height, 1);
        assert_eq!(screen.toast.height, 1);
        assert_eq!(screen.status.height, 1);

        let mut tight = req(80, 7);
        tight.cue = true;
        tight.toast = true;
        tight.status = true;
        let screen = allocate_screen(tight);
        assert_eq!(screen.toast.height, 0);
        assert_eq!(screen.cue.height, 0);
        assert_eq!(screen.status.height, 1);
        assert_eq!(screen.input.height, 3);
    }

    #[test]
    fn cue_row_is_reserved_while_card_requested() {
        let mut r = req(80, 24);
        r.permission = true;
        r.permission_body_lines = 2;
        r.permission_footer_lines = 1;
        r.cue = true;
        r.status = true;
        let screen = allocate_screen(r);
        assert_eq!(screen.cue.height, 1);
        assert_eq!(screen.status.height, 1);
        assert!(screen.card.height >= 5);
        assert!(screen.card.y >= screen.transcript.y);
        assert!(screen.card.bottom() <= screen.transcript.bottom());
        assert!(screen.input.height >= 3);
        assert!(screen.transcript.height >= 1);
    }
}
