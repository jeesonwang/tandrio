use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use unicode_width::UnicodeWidthStr;

use super::{DIM, FG};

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
        }
    }

    pub fn medium() -> Self {
        Self {
            width_pct: 0.60,
            max_width: 120,
            min_width: 44,
            v_margin: 4,
            h_pad: 2,
            v_pad: 1,
            footer_lines: 2,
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
}

impl ModalWindowState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct ModalContentArea {
    pub content: Rect,
    pub footer: Rect,
    pub inner_width: u16,
}

pub fn compute_modal_dims(area: Rect, sizing: &ModalSizing) -> (u16, u16) {
    let max_width = area.width.saturating_sub(4).min(sizing.max_width);
    let preferred_width = (area.width as f32 * sizing.width_pct) as u16;
    let modal_width = preferred_width
        .min(max_width)
        .max(sizing.min_width)
        .min(area.width);
    let modal_height = area.height.saturating_sub(sizing.v_margin.saturating_mul(2));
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
        return None;
    }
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

    let footer_width = inner.width.saturating_sub(config.sizing.h_pad.saturating_mul(2));
    let footer_lines = config
        .sizing
        .footer_lines
        .max(shortcuts_rows_needed(config.shortcuts, footer_width));
    let content_top = inner.y + config.sizing.v_pad;
    let content_height = inner.height.saturating_sub(
        config
            .sizing
            .v_pad
            .saturating_add(footer_lines),
    );
    let content = Rect {
        x: inner.x + config.sizing.h_pad,
        y: content_top,
        width: inner.width.saturating_sub(config.sizing.h_pad.saturating_mul(2)),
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
    Some(ModalContentArea {
        content,
        footer,
        inner_width: inner.width,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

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
            let content = render_modal_window(f.buffer_mut(), area, &mut state, &cfg)
                .expect("draw");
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
}
