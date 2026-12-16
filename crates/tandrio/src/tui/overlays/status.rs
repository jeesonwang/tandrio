use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::clipboard::CopyKind;
use crate::tui::wrap::wrap_display;

use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusState {
    pub lines: Vec<crate::ui::StatusLine>,
    pub selected: usize,
    pub expanded: bool,
    pub detail_scroll: usize,
}

fn section_title(section: crate::ui::StatusSection) -> &'static str {
    use crate::ui::StatusSection::*;
    match section {
        Session => "Session",
        Model => "Model",
        Workspace => "Workspace",
        Diagnostics => "Diagnostics",
    }
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn handle_key(
    state: &mut StatusState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    clipboard: &mut Option<(CopyKind, String)>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Right | KeyCode::Char(' ') if !state.lines.is_empty() => {
            state.expanded = !state.expanded;
            state.detail_scroll = 0;
            None
        }
        KeyCode::Left | KeyCode::Esc if state.expanded => {
            state.expanded = false;
            state.detail_scroll = 0;
            None
        }
        KeyCode::Home => {
            if state.expanded {
                state.detail_scroll = 0;
            } else {
                state.selected = 0;
            }
            None
        }
        KeyCode::End => {
            if state.expanded {
                state.detail_scroll = usize::MAX;
            } else {
                state.selected = state.lines.len().saturating_sub(1);
            }
            None
        }
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(state, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(state, 1);
            None
        }
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step);
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step);
            None
        }
        KeyCode::Enter | KeyCode::Char('c') => {
            if let Some(value) = state.lines.get(state.selected).map(|(_, v)| v.clone()) {
                *clipboard = Some((CopyKind::Selection, value));
            }
            None
        }
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut StatusState, delta: i32) {
    if state.expanded {
        state.detail_scroll = state.detail_scroll.saturating_add_signed(delta as isize);
        return;
    }
    let last = state.lines.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn detail_lines(
    theme: ThemePreference,
    state: &StatusState,
    width: usize,
) -> Vec<Line<'static>> {
    state
        .lines
        .get(state.selected)
        .map(|(_, value)| {
            wrap_display(value, width)
                .into_iter()
                .map(|text| Line::styled(text, Style::default().fg(rgb(theme.colors().fg))))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn row(
    theme: ThemePreference,
    label: &str,
    value: &str,
    inner_width: usize,
) -> Line<'static> {
    let colors = theme.colors();
    if inner_width == 0 {
        return Line::default();
    }
    let is_model = label.trim_end() == "model";
    let label = truncate_ellipsis(label, inner_width);
    let mut spans = vec![Span::styled(
        label.clone(),
        Style::default().fg(rgb(colors.dim)),
    )];
    let used = UnicodeWidthStr::width(label.as_str());
    let budget = inner_width.saturating_sub(used.saturating_add(2));
    let value = if is_model {
        model_value_that_fits(value, budget)
    } else {
        value.to_string()
    };
    if budget > 0 && !value.is_empty() {
        let value = truncate_ellipsis(&value, budget);
        if !value.is_empty() {
            spans.push(Span::styled(
                format!("  {value}"),
                Style::default().fg(rgb(colors.fg)),
            ));
        }
    }
    Line::from(spans)
}

/// `(provider) id` falls back to the bare id when the value column is too narrow.
fn model_value_that_fits(value: &str, budget: usize) -> String {
    if UnicodeWidthStr::width(value) <= budget {
        return value.to_string();
    }
    let Some(rest) = value.strip_prefix('(') else {
        return value.to_string();
    };
    let Some((_, id)) = rest.split_once(") ") else {
        return value.to_string();
    };
    if id.is_empty() || UnicodeWidthStr::width(id) >= UnicodeWidthStr::width(value) {
        return value.to_string();
    }
    id.to_string()
}

pub(crate) fn draw(
    theme: ThemePreference,
    frame: &mut ratatui::Frame<'_>,
    chrome: &mut crate::tui::modal_window::ModalWindowState,
    hits: &mut Vec<(usize, ratatui::layout::Rect, Option<String>)>,
    state: &mut StatusState,
) {
    use crate::tui::modal_window::{
        paint_details, paint_picker_rows, render_modal_window, ModalSizing, ModalWindowConfig,
    };
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let title = state
        .lines
        .get(state.selected)
        .filter(|_| state.expanded)
        .map(|(key, _)| format!("Status · {}", key.as_str()))
        .unwrap_or_else(|| "Status".to_owned());
    let shortcuts: &[&str] = if state.lines.is_empty() {
        &["Esc close"]
    } else if state.expanded {
        &["↑/↓ scroll", "Enter copy", "←/Esc back"]
    } else {
        &["↑/↓ select", "→ details", "Enter copy value", "Esc close"]
    };
    let config = ModalWindowConfig {
        title: &title,
        shortcuts,
        sizing: ModalSizing::large(),
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &config) else {
        return;
    };
    chrome.picker_viewport = Some(areas.content);
    if state.lines.is_empty() {
        crate::tui::modal_window::render_centered_status(
            theme,
            frame.buffer_mut(),
            areas.content,
            &["No session information"],
        );
    } else if state.expanded {
        let lines = detail_lines(theme, state, areas.content.width.saturating_sub(1) as usize);
        paint_details(theme, frame, areas.content, &mut state.detail_scroll, lines);
    } else {
        // Keep headers out of the logical selection and clipboard indices.
        let count = state.lines.len();
        let mut headers = Vec::new();
        let mut indices = Vec::with_capacity(count + 4);
        let mut previous = None;
        for (i, (label, _)) in state.lines.iter().enumerate() {
            let group = label.section();
            if previous != Some(group) && areas.content.height > 1 {
                indices.push(count + headers.len());
                headers.push(section_title(group));
                previous = Some(group);
            }
            indices.push(i);
        }
        let label_width = state
            .lines
            .iter()
            .map(|(label, _)| label.as_str().width())
            .max()
            .unwrap_or(0)
            .min(areas.content.width as usize / 2);
        paint_picker_rows(
            theme,
            frame,
            areas.content,
            hits,
            &indices,
            Some(state.selected),
            |i, width, selected| {
                if i >= count {
                    return Line::styled(
                        headers[i - count],
                        Style::default()
                            .fg(rgb(theme.colors().accent_primary))
                            .add_modifier(ratatui::style::Modifier::BOLD),
                    );
                }
                let (label, value) = &state.lines[i];
                let mut line = row(
                    theme,
                    &format!("{:<label_width$}", label.as_str()),
                    value,
                    width.saturating_sub(2),
                );
                line.spans
                    .insert(0, Span::raw(if selected { "› " } else { "  " }));
                if selected {
                    line = line.style(
                        Style::default()
                            .bg(rgb(theme.colors().select_bg))
                            .add_modifier(ratatui::style::Modifier::BOLD),
                    );
                }
                line
            },
        );
        hits.retain(|(i, _, _)| *i < count);
    }
}

#[cfg(test)]
mod tests {
    use super::row;
    use ratatui::text::Line;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn model_row_drops_provider_when_the_value_column_is_narrow() {
        let wide = line_text(&row(
            crate::ThemePreference::Oscura,
            "model",
            "(openai) gpt-5.1",
            40,
        ));
        assert!(wide.contains("(openai)"), "{wide}");
        let fitted = line_text(&row(
            crate::ThemePreference::Oscura,
            "model",
            "(openai) gpt-5",
            16,
        ));
        assert!(fitted.contains("gpt-5"), "{fitted}");
        assert!(
            !fitted.contains("(openai)"),
            "a narrow model row falls back to the bare id: {fitted}"
        );
        let narrow = line_text(&row(
            crate::ThemePreference::Oscura,
            "model",
            "(openai) gpt-5.1",
            12,
        ));
        assert!(
            !narrow.contains("(openai)"),
            "a narrower model row still drops the provider: {narrow}"
        );
        let other = line_text(&row(
            crate::ThemePreference::Oscura,
            "endpoint",
            "(openai) gpt-5.1",
            40,
        ));
        assert!(other.contains("(openai)"), "{other}");
    }
}
