use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tools::{TodoItem, TodoStatus};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::DIM;

/// Codex plan-row accent `#63A8F8`. Only `in_progress` uses it.
const IN_PROGRESS: (u8, u8, u8) = (0x63, 0xA8, 0xF8);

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
    let (icon, style) = row_style(item.status);
    let prefix = format!("  {icon} ");
    let prefix_cols = UnicodeWidthStr::width(prefix.as_str());
    if prefix_cols > width {
        return Line::from(Span::styled(clip_columns(&prefix, width), style));
    }
    let body = flatten_content(&item.content);
    let budget = width - prefix_cols;
    Line::from(vec![
        Span::styled(prefix, style),
        Span::styled(clip_body(&body, budget), style),
    ])
}

fn row_style(status: TodoStatus) -> (&'static str, Style) {
    match status {
        TodoStatus::Pending => ("□", Style::default().fg(rgb(DIM))),
        TodoStatus::InProgress => (
            "▶",
            Style::default()
                .fg(rgb(IN_PROGRESS))
                .add_modifier(Modifier::BOLD),
        ),
        TodoStatus::Completed => (
            "✔",
            Style::default()
                .fg(rgb(DIM))
                .add_modifier(Modifier::CROSSED_OUT),
        ),
        TodoStatus::Cancelled => (
            "✗",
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
    use super::{render_todo_list, todo_list_rows, IN_PROGRESS};
    use crate::tui::DIM;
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
        assert_eq!(text_of(&lines[1]), "  ▶ now");
        assert_eq!(text_of(&lines[2]), "  ✔ done");
        assert_eq!(text_of(&lines[3]), "  ✗ drop");
        assert_dim(&lines[0]);
        assert_eq!(
            lines[1].spans[0].style.fg,
            Some(Color::Rgb(IN_PROGRESS.0, IN_PROGRESS.1, IN_PROGRESS.2))
        );
        assert_eq!(lines[1].spans[0].style.fg, lines[1].spans[1].style.fg);
        assert!(lines[1].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(lines[1].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert_dim_struck(&lines[2]);
        assert_dim_struck(&lines[3]);
    }

    fn assert_dim(line: &ratatui::text::Line<'_>) {
        for span in &line.spans {
            assert_eq!(span.style.fg, Some(Color::Rgb(DIM.0, DIM.1, DIM.2)));
            assert!(!span.style.add_modifier.contains(Modifier::BOLD));
            assert!(!span.style.add_modifier.contains(Modifier::CROSSED_OUT));
        }
    }

    fn assert_dim_struck(line: &ratatui::text::Line<'_>) {
        for span in &line.spans {
            assert_eq!(span.style.fg, Some(Color::Rgb(DIM.0, DIM.1, DIM.2)));
            assert!(span.style.add_modifier.contains(Modifier::CROSSED_OUT));
        }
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
