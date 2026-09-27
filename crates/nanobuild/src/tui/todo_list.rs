use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tools::{TodoItem, TodoStatus};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::TodoPalette;

/// How many tasks the card shows before the wheel scrolls the rest into view.
pub(crate) const TODO_WINDOW: usize = 5;
/// Top border (with the embedded title) and bottom border.
const CARD_CHROME: u16 = 2;

pub(crate) fn todo_list_rows(items: &[TodoItem]) -> u16 {
    if items.is_empty() {
        0
    } else {
        content_rows(items) + CARD_CHROME
    }
}

pub(crate) fn clamp_todo_scroll(len: usize, scroll: usize) -> usize {
    clamp_todo_scroll_in(len, TODO_WINDOW, scroll)
}

pub(crate) fn clamp_todo_scroll_in(len: usize, visible: usize, scroll: usize) -> usize {
    scroll.min(len.saturating_sub(visible.max(1)))
}

pub(crate) fn visible_todo_count(height: u16) -> usize {
    if height == 0 {
        0
    } else {
        height.saturating_sub(2).max(1).min(TODO_WINDOW as u16) as usize
    }
}

fn content_rows(items: &[TodoItem]) -> u16 {
    items.len().min(TODO_WINDOW) as u16
}

#[cfg(test)]
pub(crate) fn render_todo_list(
    items: &[TodoItem],
    width: usize,
    palette: TodoPalette,
    scroll: usize,
) -> Vec<Line<'static>> {
    render_todo_list_in(items, Rect::new(0, 0, width as u16, 7), palette, scroll)
}

pub(crate) fn render_todo_list_in(
    items: &[TodoItem],
    area: Rect,
    palette: TodoPalette,
    scroll: usize,
) -> Vec<Line<'static>> {
    let width = area.width as usize;
    if items.is_empty() || width == 0 || area.height == 0 {
        return Vec::new();
    }
    let visible = visible_todo_count(area.height);
    let start = clamp_todo_scroll_in(items.len(), visible, scroll);
    let window = &items[start..(start + visible).min(items.len())];
    if area.height < 3 {
        let (done, total) = progress(items);
        let item = &window[0];
        let (icon, style) = row_style(item.status, palette);
        let prefix = clip_body(&format!("≡ Todos {done}/{total} · "), width);
        let body_width = width.saturating_sub(prefix.width());
        return vec![Line::from(vec![
            Span::styled(prefix, title_style(palette.header_title)),
            Span::styled(
                clip_body(
                    &format!("{icon} {}", flatten_content(&item.content)),
                    body_width,
                ),
                style,
            ),
        ])];
    }
    let inner = window
        .iter()
        .map(|item| render_item(item, width.saturating_sub(2), palette))
        .collect::<Vec<_>>();
    if width < 2 {
        return inner;
    }
    let (completed, total) = progress(items);
    let mut lines = vec![top_border(width, completed, total, palette)];
    lines.extend(inner.into_iter().map(|line| enclose(line, width, palette)));
    lines.push(edge('╰', '╯', width, palette));
    lines
}

fn progress(items: &[TodoItem]) -> (usize, usize) {
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    (completed, items.len())
}

fn top_border(width: usize, completed: usize, total: usize, palette: TodoPalette) -> Line<'static> {
    if width == 0 {
        return Line::from("");
    }
    if width == 1 {
        return Line::from(Span::styled("╭", border_style(palette)));
    }
    let inner = width - 2;
    let label_budget = inner.saturating_sub(1);
    let label = title_spans(label_budget, completed, total, palette);
    let label_cols = spans_cols(&label);
    let mut spans = vec![Span::styled("╭", border_style(palette))];
    let leading = inner.saturating_sub(label_cols);
    if leading > 0 {
        spans.push(Span::styled("─", border_style(palette)));
    }
    spans.extend(label);
    let trailing = inner.saturating_sub(leading.min(1).saturating_add(label_cols));
    if trailing > 0 {
        spans.push(Span::styled("─".repeat(trailing), border_style(palette)));
    }
    spans.push(Span::styled("╮", border_style(palette)));
    Line::from(spans)
}

fn title_spans(
    max_cols: usize,
    completed: usize,
    total: usize,
    palette: TodoPalette,
) -> Vec<Span<'static>> {
    if max_cols == 0 {
        return Vec::new();
    }
    let progress = format!("{completed}/{total} done");
    let mark = "≡";
    for keep in (0..=5).rev() {
        let title: String = "Todos".chars().take(keep).collect();
        let styled = paint_title(mark, &title, &progress, palette);
        if spans_cols(&styled) <= max_cols {
            return styled;
        }
    }
    vec![Span::styled(
        clip_body(&format!("{mark} {progress}"), max_cols),
        title_style(palette.header_accent),
    )]
}

fn paint_title(
    mark: &str,
    title: &str,
    progress: &str,
    palette: TodoPalette,
) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(
        format!(" {mark} "),
        title_style(palette.header_accent),
    )];
    if !title.is_empty() {
        spans.push(Span::styled(
            title.to_string(),
            title_style(palette.header_title),
        ));
        spans.push(Span::styled(" ", title_style(palette.header_title)));
    }
    spans.push(Span::styled(
        progress.to_string(),
        title_style(palette.header_accent),
    ));
    spans.push(Span::styled(" ", title_style(palette.header_accent)));
    spans
}

fn title_style(color: (u8, u8, u8)) -> Style {
    Style::default().fg(rgb(color)).add_modifier(Modifier::BOLD)
}

fn render_item(item: &TodoItem, width: usize, palette: TodoPalette) -> Line<'static> {
    let (icon, style) = row_style(item.status, palette);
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

fn edge(left: char, right: char, width: usize, palette: TodoPalette) -> Line<'static> {
    let fill = width.saturating_sub(2);
    Line::from(Span::styled(
        format!("{left}{}{right}", "─".repeat(fill)),
        border_style(palette),
    ))
}

fn enclose(inner: Line<'static>, width: usize, palette: TodoPalette) -> Line<'static> {
    let inner_width = width.saturating_sub(2);
    let pad = inner_width.saturating_sub(line_cols(&inner));
    let mut spans = vec![Span::styled("│", border_style(palette))];
    spans.extend(inner.spans);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled("│", border_style(palette)));
    Line::from(spans)
}

fn line_cols(line: &Line<'_>) -> usize {
    spans_cols(&line.spans)
}

fn spans_cols(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

fn border_style(palette: TodoPalette) -> Style {
    Style::default().fg(rgb(palette.border))
}

fn row_style(status: TodoStatus, palette: TodoPalette) -> (&'static str, Style) {
    match status {
        TodoStatus::Pending => ("□", Style::default().fg(rgb(palette.pending))),
        TodoStatus::InProgress => (
            "▶",
            Style::default()
                .fg(rgb(palette.in_progress))
                .add_modifier(Modifier::BOLD),
        ),
        TodoStatus::Completed => ("✔", Style::default().fg(rgb(palette.dim))),
        TodoStatus::Cancelled => (
            "✗",
            Style::default()
                .fg(rgb(palette.dim))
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
    use crate::config::ThemePreference;
    use crate::tui::todo_palette;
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
        let palette = todo_palette(ThemePreference::Oscura);
        let lines = render_todo_list(
            &[
                item("wait", TodoStatus::Pending),
                item("now", TodoStatus::InProgress),
                item("shipped", TodoStatus::Completed),
                item("drop", TodoStatus::Cancelled),
            ],
            40,
            palette,
            0,
        );
        assert_eq!(todo_list_rows(&[]), 0);
        assert_eq!(
            todo_list_rows(&[
                item("wait", TodoStatus::Pending),
                item("now", TodoStatus::InProgress),
                item("shipped", TodoStatus::Completed),
                item("drop", TodoStatus::Cancelled),
            ]),
            6
        );
        assert_eq!(lines.len(), 6);
        assert!(text_of(&lines[0]).starts_with('╭'));
        assert!(text_of(&lines[0]).ends_with('╮'));
        assert_eq!(line_width(&lines[0]), 40);
        assert!(text_of(&lines[0]).contains("Todos"));
        assert!(text_of(&lines[0]).contains("1/4 done"));
        let title = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("Todos"))
            .expect("title");
        assert!(title.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            title.style.fg,
            Some(Color::Rgb(
                palette.header_title.0,
                palette.header_title.1,
                palette.header_title.2
            ))
        );
        assert!(text_of(&lines[5]).starts_with('╰'));
        assert!(text_of(row_with(&lines, "wait")).contains("  □ wait"));
        assert_body(row_with(&lines, "wait"), "□ wait", palette.pending, false);
        assert_body(row_with(&lines, "now"), "▶ now", palette.in_progress, true);
        assert_dim_open(row_with(&lines, "shipped"), "✔ shipped", palette.dim);
        assert_struck(row_with(&lines, "drop"), "✗ drop", palette.dim);
    }

    #[test]
    fn todo_rows_take_colors_from_the_palette() {
        let mut palette = todo_palette(ThemePreference::Oscura);
        palette.border = (1, 2, 3);
        palette.header_title = (4, 5, 6);
        palette.header_accent = (7, 8, 9);
        palette.in_progress = (10, 11, 12);
        let lines = render_todo_list(&[item("now", TodoStatus::InProgress)], 40, palette, 0);
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(1, 2, 3)));
        let title = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("Todos"))
            .expect("title");
        assert_eq!(title.style.fg, Some(Color::Rgb(4, 5, 6)));
        let mark = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains('≡'))
            .expect("mark");
        assert_eq!(mark.style.fg, Some(Color::Rgb(7, 8, 9)));
        assert_body(row_with(&lines, "now"), "▶ now", (10, 11, 12), true);
    }

    fn row_with<'a>(
        lines: &'a [ratatui::text::Line<'a>],
        needle: &str,
    ) -> &'a ratatui::text::Line<'a> {
        lines
            .iter()
            .find(|line| text_of(line).contains(needle))
            .unwrap_or_else(|| panic!("missing {needle}"))
    }

    fn body_spans<'a>(line: &'a ratatui::text::Line<'a>) -> Vec<&'a ratatui::text::Span<'a>> {
        line.spans
            .iter()
            .filter(|span| {
                span.content
                    .chars()
                    .any(|ch| !matches!(ch, ' ' | '│' | '╭' | '╮' | '╰' | '╯' | '─'))
            })
            .collect()
    }

    fn assert_body(line: &ratatui::text::Line<'_>, needle: &str, color: (u8, u8, u8), bold: bool) {
        assert!(text_of(line).contains(needle), "{}", text_of(line));
        let body = body_spans(line);
        assert!(!body.is_empty());
        for span in body {
            assert_eq!(span.style.fg, Some(Color::Rgb(color.0, color.1, color.2)));
            assert_eq!(span.style.add_modifier.contains(Modifier::BOLD), bold);
            assert!(!span.style.add_modifier.contains(Modifier::CROSSED_OUT));
        }
    }

    fn line_width(line: &ratatui::text::Line<'_>) -> usize {
        UnicodeWidthStr::width(text_of(line).as_str())
    }

    fn assert_dim_open(line: &ratatui::text::Line<'_>, needle: &str, dim: (u8, u8, u8)) {
        assert!(text_of(line).contains(needle), "{}", text_of(line));
        let body = body_spans(line);
        assert!(!body.is_empty());
        for span in body {
            assert_eq!(span.style.fg, Some(Color::Rgb(dim.0, dim.1, dim.2)));
            assert!(!span.style.add_modifier.contains(Modifier::CROSSED_OUT));
        }
    }

    fn assert_struck(line: &ratatui::text::Line<'_>, needle: &str, dim: (u8, u8, u8)) {
        assert!(text_of(line).contains(needle), "{}", text_of(line));
        let body = body_spans(line);
        assert!(!body.is_empty());
        for span in body {
            assert_eq!(span.style.fg, Some(Color::Rgb(dim.0, dim.1, dim.2)));
            assert!(span.style.add_modifier.contains(Modifier::CROSSED_OUT));
        }
    }

    #[test]
    fn todo_rows_window_is_five_and_scrolls() {
        let mut items = Vec::new();
        for idx in 0..7 {
            items.push(TodoItem {
                id: idx.to_string(),
                content: format!("item {idx}"),
                status: TodoStatus::Pending,
            });
        }
        items[0].content = "one\ntwo".into();
        let palette = todo_palette(ThemePreference::Oscura);
        let lines = render_todo_list(&items, 40, palette, 0);
        assert_eq!(todo_list_rows(&items), 7);
        assert_eq!(lines.len(), 7);
        assert!(text_of(&lines[1]).contains("□ one two"));
        assert!(!lines.iter().any(|line| text_of(line).contains("item 5")));
        let scrolled = render_todo_list(&items, 40, palette, 2);
        assert!(text_of(&scrolled[1]).contains("item 2"));
        assert!(scrolled.iter().any(|line| text_of(line).contains("item 6")));
        assert!(!scrolled
            .iter()
            .any(|line| text_of(line).contains("one two")));
    }

    #[test]
    fn todo_rows_keep_a_band_when_the_list_exceeds_u16() {
        let items = vec![item("a", TodoStatus::Pending); 65_536];
        assert_eq!(todo_list_rows(&items), 7);
    }

    #[test]
    fn todo_rows_clip_to_the_width() {
        let lines = render_todo_list(
            &[item("abcdefghij", TodoStatus::Pending)],
            8,
            todo_palette(ThemePreference::Oscura),
            0,
        );
        let text = lines
            .iter()
            .map(|line| text_of(line))
            .find(|text| text.contains('…'))
            .expect("clipped body");
        assert!(UnicodeWidthStr::width(text.as_str()) <= 8);
        assert!(lines
            .iter()
            .all(|line| UnicodeWidthStr::width(text_of(line).as_str()) <= 8));
        let top = &lines[0];
        assert!(text_of(top).starts_with('╭') && text_of(top).ends_with('╮'));
        assert_eq!(line_width(top), 8);
        assert!(!text_of(top).contains("Todos"));
    }
}
