use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tools::{TodoItem, TodoStatus};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{DIM, FAILED, FG, TOOL_PATH, WRITING};

pub(crate) fn todo_list_rows(items: &[TodoItem]) -> u16 {
    if items.is_empty() {
        0
    } else {
        items.len().min(6) as u16
    }
}

pub(crate) fn render_todo_list(items: &[TodoItem], width: usize) -> Vec<Line<'static>> {
    if items.is_empty() {
        return Vec::new();
    }
    if items.len() <= 6 {
        return items.iter().map(|item| render_item(item, width)).collect();
    }
    let mut lines: Vec<Line<'static>> = items[..5]
        .iter()
        .map(|item| render_item(item, width))
        .collect();
    let more = format!("  … {} more", items.len() - 5);
    lines.push(Line::from(Span::styled(
        clip_columns(&more, width),
        Style::default().fg(rgb(DIM)),
    )));
    lines
}

fn render_item(item: &TodoItem, width: usize) -> Line<'static> {
    let (icon, icon_color, body_style) = row_style(item.status);
    let prefix = format!("  {icon} ");
    let prefix_cols = UnicodeWidthStr::width(prefix.as_str());
    if prefix_cols > width {
        return Line::from(Span::styled(
            clip_columns(&prefix, width),
            Style::default().fg(rgb(icon_color)),
        ));
    }
    let body = flatten_content(&item.content);
    let budget = width - prefix_cols;
    Line::from(vec![
        Span::styled(prefix, Style::default().fg(rgb(icon_color))),
        Span::styled(clip_body(&body, budget), body_style),
    ])
}

fn row_style(status: TodoStatus) -> (&'static str, (u8, u8, u8), Style) {
    match status {
        TodoStatus::Pending => ("□", FG, Style::default().fg(rgb(FG))),
        TodoStatus::InProgress => (
            "▶",
            WRITING,
            Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD),
        ),
        TodoStatus::Completed => ("✓", TOOL_PATH, Style::default().fg(rgb(DIM))),
        TodoStatus::Cancelled => (
            "✗",
            FAILED,
            Style::default()
                .fg(rgb(DIM))
                .add_modifier(Modifier::CROSSED_OUT),
        ),
    }
}

fn flatten_content(content: &str) -> String {
    content
        .chars()
        .map(|ch| match ch {
            '\n' | '\t' => ' ',
            other => other,
        })
        .collect()
}

fn clip_body(text: &str, budget: usize) -> String {
    if UnicodeWidthStr::width(text) <= budget {
        return text.to_string();
    }
    let ellipsis = "…";
    let mark = UnicodeWidthStr::width(ellipsis);
    let keep = budget.saturating_sub(mark);
    let mut out = clip_columns(text, keep);
    if budget >= mark {
        out.push_str(ellipsis);
    }
    out
}

fn clip_columns(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut cols = 0usize;
    for grapheme in UnicodeSegmentation::graphemes(text, true) {
        let width = UnicodeWidthStr::width(grapheme);
        if cols.saturating_add(width) > max_cols {
            break;
        }
        out.push_str(grapheme);
        cols = cols.saturating_add(width);
    }
    out
}

fn rgb(color: (u8, u8, u8)) -> Color {
    Color::Rgb(color.0, color.1, color.2)
}

#[cfg(test)]
mod tests {
    use super::{render_todo_list, todo_list_rows};
    use crate::tui::{DIM, FAILED, FG, TOOL_PATH, WRITING};
    use ratatui::style::{Color, Modifier};
    use tools::{TodoItem, TodoStatus};
    use unicode_width::UnicodeWidthStr;

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: "a".into(),
            content: content.into(),
            status,
        }
    }

    fn text_of(line: &ratatui::text::Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn todo_rows_use_status_icons_and_colors() {
        let lines = render_todo_list(
            &[
                item("wait", TodoStatus::Pending),
                item("now", TodoStatus::InProgress),
                item("done", TodoStatus::Completed),
                item("drop", TodoStatus::Cancelled),
            ],
            40,
        );
        assert_eq!(todo_list_rows(&[]), 0);
        assert_eq!(lines.len(), 4);
        assert_eq!(text_of(&lines[0]), "  □ wait");
        assert_eq!(
            lines[0].spans[0].style.fg,
            Some(Color::Rgb(FG.0, FG.1, FG.2))
        );
        assert_eq!(
            lines[1].spans[1].style.fg,
            Some(Color::Rgb(FG.0, FG.1, FG.2))
        );
        assert!(lines[1].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(
            lines[1].spans[0].style.fg,
            Some(Color::Rgb(WRITING.0, WRITING.1, WRITING.2))
        );
        assert_eq!(
            lines[2].spans[1].style.fg,
            Some(Color::Rgb(DIM.0, DIM.1, DIM.2))
        );
        assert_eq!(
            lines[2].spans[0].style.fg,
            Some(Color::Rgb(TOOL_PATH.0, TOOL_PATH.1, TOOL_PATH.2))
        );
        assert!(lines[3].spans[1]
            .style
            .add_modifier
            .contains(Modifier::CROSSED_OUT));
        assert_eq!(
            lines[3].spans[0].style.fg,
            Some(Color::Rgb(FAILED.0, FAILED.1, FAILED.2))
        );
    }

    #[test]
    fn todo_rows_collapse_newlines_and_cap_at_six() {
        let mut items = Vec::new();
        for idx in 0..7 {
            items.push(TodoItem {
                id: idx.to_string(),
                content: format!("item {idx}"),
                status: TodoStatus::Pending,
            });
        }
        items[0].content = "one\ntwo".into();
        let lines = render_todo_list(&items, 40);
        assert_eq!(todo_list_rows(&items), 6);
        assert_eq!(lines.len(), 6);
        assert_eq!(text_of(&lines[0]), "  □ one two");
        assert_eq!(text_of(&lines[5]), "  … 2 more");
        assert_eq!(
            lines[5].spans[0].style.fg,
            Some(Color::Rgb(DIM.0, DIM.1, DIM.2))
        );
    }

    #[test]
    fn todo_rows_keep_a_band_when_the_list_exceeds_u16() {
        let items = vec![item("a", TodoStatus::Pending); 65_536];
        assert_eq!(todo_list_rows(&items), 6);
    }

    #[test]
    fn todo_rows_clip_to_the_width() {
        let lines = render_todo_list(&[item("abcdefghij", TodoStatus::Pending)], 8);
        let text = text_of(&lines[0]);
        assert!(text.ends_with('…'));
        assert!(UnicodeWidthStr::width(text.as_str()) <= 8);
    }
}
