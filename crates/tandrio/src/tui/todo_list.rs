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
    let mut lines = vec![top_border(
        width,
        completed,
        total,
        start,
        window.len(),
        palette,
    )];
    lines.extend(inner.into_iter().map(|line| enclose(line, palette)));
    lines.push(edge('╰', '╯', width, palette));
    lines
}

pub(crate) fn render_todo_summary(
    items: &[TodoItem],
    width: usize,
    palette: TodoPalette,
) -> Vec<Line<'static>> {
    if items.is_empty() {
        return Vec::new();
    }
    let (completed, total) = progress(items);
    let title = summary_title_spans(completed, total, palette);
    let title_cols = spans_cols(&title);
    let Some(current) = items
        .iter()
        .find(|item| item.status == TodoStatus::InProgress)
    else {
        return vec![clip_summary_line(title, width)];
    };
    let body = flatten_content(&current.content);
    let (icon, task_style) = row_style(TodoStatus::InProgress, palette);
    let sep = " · ";
    let icon_prefix = format!("{icon} ");
    let chrome_cols = title_cols
        .saturating_add(UnicodeWidthStr::width(sep))
        .saturating_add(UnicodeWidthStr::width(icon_prefix.as_str()));
    if title_cols > width {
        let mut spans = title;
        spans.push(Span::styled(sep, dim_style(palette)));
        spans.push(Span::styled(format!("{icon_prefix}{body}"), task_style));
        return vec![clip_summary_line(spans, width)];
    }
    if chrome_cols > width {
        return vec![clip_summary_line(title, width)];
    }
    let task = clip_body(&body, width.saturating_sub(chrome_cols));
    let mut spans = title;
    spans.push(Span::styled(sep, dim_style(palette)));
    spans.push(Span::styled(format!("{icon_prefix}{task}"), task_style));
    vec![Line::from(spans)]
}

fn summary_title_spans(completed: usize, total: usize, palette: TodoPalette) -> Vec<Span<'static>> {
    vec![
        Span::styled("≡", title_style(palette.header_accent)),
        Span::styled(" ", title_style(palette.header_accent)),
        Span::styled("Todos", title_style(palette.header_title)),
        Span::styled(" ", title_style(palette.header_title)),
        Span::styled(
            format!("{completed}/{total} done"),
            title_style(palette.header_accent),
        ),
    ]
}

fn dim_style(palette: TodoPalette) -> Style {
    Style::default().fg(rgb(palette.dim))
}

fn clip_summary_line(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    if spans_cols(&spans) <= width {
        return Line::from(spans);
    }
    clip_spans_from_end(spans, width)
}

fn clip_spans_from_end(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    if width == 0 {
        return Line::from("");
    }
    let mut out = Vec::new();
    let mut cols = 0usize;
    for span in spans {
        let text = span.content.as_ref();
        let span_cols = UnicodeWidthStr::width(text);
        if cols.saturating_add(span_cols) <= width {
            cols = cols.saturating_add(span_cols);
            out.push(span);
            continue;
        }
        let keep = width.saturating_sub(cols);
        let clipped = clip_columns(text, keep);
        if !clipped.is_empty() {
            out.push(Span::styled(clipped, span.style));
        }
        break;
    }
    Line::from(out)
}

fn progress(items: &[TodoItem]) -> (usize, usize) {
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    (completed, items.len())
}

fn top_border(
    width: usize,
    completed: usize,
    total: usize,
    start: usize,
    visible: usize,
    palette: TodoPalette,
) -> Line<'static> {
    let inner = width.saturating_sub(2);
    let (label, full_title) = title_spans(inner, completed, total, palette);
    let remaining = inner.saturating_sub(spans_cols(&label));
    let below = total.saturating_sub(start + visible);
    let counts = match (start, below) {
        (0, 0) => String::new(),
        (0, n) => format!("↓{n}"),
        (n, 0) => format!("↑{n}"),
        (up, down) => format!("↑{up} ↓{down}"),
    };
    // Keep both directions together, giving up border strokes before the counts.
    let counts = if !full_title || counts.is_empty() || counts.width() > remaining {
        String::new()
    } else if counts.width() + 2 <= remaining {
        format!(" {counts} ")
    } else {
        counts
    };
    let strokes = remaining - counts.width();
    let left = strokes.min(1);
    let right = usize::from(!counts.is_empty() && strokes > left);
    let border = border_style(palette);
    let mut spans = vec![Span::styled(format!("╭{}", "─".repeat(left)), border)];
    spans.extend(label);
    spans.push(Span::styled("─".repeat(strokes - left - right), border));
    if !counts.is_empty() {
        spans.push(Span::styled(counts, dim_style(palette)));
    }
    spans.push(Span::styled(format!("{}╮", "─".repeat(right)), border));
    Line::from(spans)
}

fn title_spans(
    max_cols: usize,
    completed: usize,
    total: usize,
    palette: TodoPalette,
) -> (Vec<Span<'static>>, bool) {
    if max_cols == 0 {
        return (Vec::new(), false);
    }
    let progress = format!("{completed}/{total}");
    let mark = "≡";
    let title = "Todos";
    for keep in (0..=title.len()).rev() {
        let styled = paint_title(mark, &title[..keep], &progress, palette);
        if spans_cols(&styled) <= max_cols {
            return (styled, keep == title.len());
        }
    }
    let count = Span::styled(
        clip_body(&progress, max_cols),
        title_style(palette.header_accent),
    );
    (vec![count], false)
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
    if width == 0 {
        return Line::default();
    }
    let mut spans = vec![Span::styled(" ", row_background(item.status, palette))];
    spans.extend(todo_item_spans(item, width - 1, palette));
    Line::from(spans)
}

fn row_background(status: TodoStatus, palette: TodoPalette) -> Style {
    if status == TodoStatus::InProgress {
        Style::default().bg(rgb(palette.in_progress_bg))
    } else {
        Style::default()
    }
}

fn todo_item_spans(item: &TodoItem, width: usize, palette: TodoPalette) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let (icon, style) = row_style(item.status, palette);
    let background = row_background(item.status, palette);
    let text_style = style.patch(background);
    let icon_style = if item.status == TodoStatus::Completed {
        text_style.fg(rgb(palette.completed))
    } else {
        text_style
    };
    let prefix = clip_columns(&format!("{icon} "), width);
    let budget = width.saturating_sub(prefix.width());
    let body = clip_body(&flatten_content(&item.content), budget);
    let pad = budget.saturating_sub(body.width());
    vec![
        Span::styled(prefix, icon_style),
        Span::styled(body, text_style),
        Span::styled(" ".repeat(pad), background),
    ]
}

fn edge(left: char, right: char, width: usize, palette: TodoPalette) -> Line<'static> {
    let fill = width.saturating_sub(2);
    Line::from(Span::styled(
        format!("{left}{}{right}", "─".repeat(fill)),
        border_style(palette),
    ))
}

fn enclose(inner: Line<'static>, palette: TodoPalette) -> Line<'static> {
    let mut spans = vec![Span::styled("│", border_style(palette))];
    spans.extend(inner.spans);
    spans.push(Span::styled("│", border_style(palette)));
    Line::from(spans)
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
        .map(|ch| if ch.is_control() { ' ' } else { ch })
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
    use super::{render_todo_list, render_todo_summary, todo_list_rows};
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
    fn rail7a_window_counts() {
        let items = [
            item("确认范围", TodoStatus::Completed),
            item("准备环境", TodoStatus::Completed),
            item("补齐失败用例", TodoStatus::Completed),
            item("验证超时后的重试与取消", TodoStatus::InProgress),
            item("检查请求日志", TodoStatus::Pending),
            item("运行完整测试", TodoStatus::Pending),
            item("整理变更说明", TodoStatus::Pending),
        ];
        let palette = todo_palette(ThemePreference::Oscura);
        let bottom = render_todo_list(&items, 27, palette, 2);
        let middle = render_todo_list(&items, 27, palette, 1);
        let top = render_todo_list(&items, 27, palette, 0);
        assert_eq!(text_of(&bottom[0]), "╭─ ≡ Todos 3/7 ────── ↑2 ─╮");
        assert_eq!(text_of(&bottom[2]), "│ ▶ 验证超时后的重试与取消│");
        assert!(text_of(&middle[0]).contains("↑1 ↓1"));
        assert!(text_of(&top[0]).contains("↓2"));
        assert!(!text_of(&top[0]).contains('↑'));
        assert_eq!(bottom.len(), 7);
        assert!(bottom.iter().all(|line| line.width() == 27));

        let short =
            super::render_todo_list_in(&items, ratatui::layout::Rect::new(0, 0, 27, 4), palette, 1);
        assert_eq!(short.len(), 4);
        assert!(text_of(&short[0]).contains("↑1 ↓4"));
        assert!(super::render_todo_list_in(
            &items,
            ratatui::layout::Rect::new(0, 0, 27, 0),
            palette,
            1
        )
        .is_empty());
    }

    #[test]
    fn rail7a_cancelled_and_shrinking() {
        let palette = todo_palette(ThemePreference::Oscura);
        assert!(render_todo_list(&[], 27, palette, 0).is_empty());
        let items = vec![item("finished", TodoStatus::Completed); 25];
        for count in [1, 5] {
            let lines = render_todo_list(&items[..count], 27, palette, 2);
            assert_eq!(lines.len(), count + 2);
            let header = text_of(&lines[0]);
            assert!(header.contains(&format!("Todos {count}/{count}")));
            assert!(!header.contains(['↑', '↓']));
        }
        let header = text_of(&render_todo_list(&items, 27, palette, 10)[0]);
        assert!(header.contains("Todos 25/25"));
        assert!(header.contains("↑10 ↓10"));

        let short = [
            item("one", TodoStatus::Completed),
            item("two", TodoStatus::Completed),
            item("drop", TodoStatus::Cancelled),
            item("now", TodoStatus::InProgress),
        ];
        assert_eq!(super::progress(&short), (2, 4));
        let lines = render_todo_list(&short, 27, palette, 10);
        assert!(text_of(&lines[1]).contains("✔ one"));
        let header = text_of(&lines[0]);
        assert!(!header.contains(['↑', '↓']));
        assert!(header.contains("Todos 2/4"));
    }

    #[test]
    fn rail7a_narrow_card_keeps_progress_and_whole_graphemes() {
        let palette = todo_palette(ThemePreference::Oscura);
        let items = vec![item("中e\u{301}👩‍💻\t任务", TodoStatus::Pending); 7];
        for width in 1..=40 {
            let lines = render_todo_list(&items, width, palette, 1);
            assert!(lines.iter().all(|line| line.width() <= width));
            let header = text_of(&lines[0]);
            if width < 5 {
                continue;
            }
            assert!(header.contains("0/7"), "{header}");
            if header.contains(['↑', '↓']) {
                assert!(
                    header.contains("Todos 0/7") && header.contains("↑1 ↓1"),
                    "{header}"
                );
            }
            let row = text_of(&lines[1]);
            assert_eq!(line_width(&lines[1]), width);
            let body = row
                .strip_prefix("│ □ ")
                .unwrap()
                .strip_suffix('│')
                .unwrap()
                .trim_end();
            let expected = match width {
                5 => "",
                6..=7 => "…",
                8 => "中…",
                9..=10 => "中e\u{301}…",
                11 => "中e\u{301}👩‍💻…",
                12..=13 => "中e\u{301}👩‍💻 …",
                14 => "中e\u{301}👩‍💻 任…",
                _ => "中e\u{301}👩‍💻 任务",
            };
            assert_eq!(body, expected, "{row}");
        }
        for width in 5..15 {
            let header = text_of(&render_todo_list(&items, width, palette, 2)[0]);
            assert!(!header.contains('↑'), "{header}");
        }
        let header = text_of(&render_todo_list(&items, 18, palette, 1)[0]);
        assert!(header.contains("≡ Todos 0/7") && !header.contains(['↑', '↓']));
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
        assert!(text_of(&lines[0]).contains("Todos 1/4"));
        assert!(!text_of(&lines[0]).contains("done"));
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
        assert!(text_of(row_with(&lines, "wait")).contains("│ □ wait"));
        assert_body(row_with(&lines, "wait"), "□ wait", palette.pending, false);
        assert_body(row_with(&lines, "now"), "▶ now", palette.in_progress, true);
        let completed = row_with(&lines, "shipped");
        assert!(text_of(completed).contains("✔ shipped"));
        assert_fg_bold(
            span_with(completed, "✔"),
            ThemePreference::Oscura.colors().accent_success,
            false,
        );
        assert_fg_bold(span_with(completed, "shipped"), palette.dim, false);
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

    fn span_with<'a>(
        line: &'a ratatui::text::Line<'a>,
        needle: &str,
    ) -> &'a ratatui::text::Span<'a> {
        line.spans
            .iter()
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in {}", text_of(line)))
    }

    fn assert_fg_bold(span: &ratatui::text::Span<'_>, color: (u8, u8, u8), bold: bool) {
        assert_eq!(span.style.fg, Some(Color::Rgb(color.0, color.1, color.2)));
        assert_eq!(span.style.add_modifier.contains(Modifier::BOLD), bold);
        assert!(!span.style.add_modifier.contains(Modifier::CROSSED_OUT));
    }

    #[test]
    fn render_todo_summary_counts_completed_without_a_task_name() {
        let mut palette = todo_palette(ThemePreference::Oscura);
        palette.header_accent = (7, 8, 9);
        palette.header_title = (4, 5, 6);
        palette.dim = (13, 14, 15);
        assert!(render_todo_summary(&[], 40, palette).is_empty());
        let items = [
            item("wait", TodoStatus::Pending),
            item("drop", TodoStatus::Cancelled),
            item("shipped", TodoStatus::Completed),
            item("also", TodoStatus::Completed),
        ];
        let lines = render_todo_summary(&items, 40, palette);
        assert_eq!(lines.len(), 1);
        let text = text_of(&lines[0]);
        assert_eq!(text, "≡ Todos 2/4 done");
        assert!(!text.contains("wait"));
        assert!(!text.contains("drop"));
        assert!(!text.contains("shipped"));
        assert!(!text.contains('╭') && !text.contains('│') && !text.contains('─'));
        assert_eq!(span_with(&lines[0], "≡").content.as_ref(), "≡");
        assert_fg_bold(span_with(&lines[0], "≡"), palette.header_accent, true);
        assert_eq!(span_with(&lines[0], "Todos").content.as_ref(), "Todos");
        assert_fg_bold(span_with(&lines[0], "Todos"), palette.header_title, true);
        assert_eq!(span_with(&lines[0], "done").content.as_ref(), "2/4 done");
        assert_fg_bold(span_with(&lines[0], "done"), palette.header_accent, true);
        assert!(lines[0]
            .spans
            .iter()
            .all(|span| !span.content.contains('·')));
        let cancelled = render_todo_summary(
            &[
                item("a", TodoStatus::Cancelled),
                item("b", TodoStatus::Cancelled),
            ],
            40,
            palette,
        );
        assert_eq!(text_of(&cancelled[0]), "≡ Todos 0/2 done");
        let finished = render_todo_summary(
            &[
                item("a", TodoStatus::Completed),
                item("b", TodoStatus::Completed),
            ],
            40,
            palette,
        );
        assert_eq!(text_of(&finished[0]), "≡ Todos 2/2 done");
        assert_eq!(render_todo_summary(&items, 0, palette).len(), 1);
    }

    #[test]
    fn render_todo_summary_shows_the_first_in_progress_task() {
        let mut palette = todo_palette(ThemePreference::Oscura);
        palette.header_accent = (7, 8, 9);
        palette.header_title = (4, 5, 6);
        palette.in_progress = (10, 11, 12);
        palette.dim = (13, 14, 15);
        let lines = render_todo_summary(
            &[
                item("wait", TodoStatus::Pending),
                item("first\none\ttwo", TodoStatus::InProgress),
                item("second", TodoStatus::InProgress),
                item("shipped", TodoStatus::Completed),
            ],
            80,
            palette,
        );
        assert_eq!(lines.len(), 1);
        let text = text_of(&lines[0]);
        assert_eq!(text, "≡ Todos 1/4 done · ▶ first one two");
        assert!(!text.contains("wait"));
        assert!(!text.contains("second"));
        assert!(!text.contains("shipped"));
        assert!(!text.contains('\n') && !text.contains('\t'));
        assert!(!text.contains('╭') && !text.contains('│'));
        assert_eq!(span_with(&lines[0], "·").content.as_ref(), " · ");
        assert_fg_bold(span_with(&lines[0], "·"), palette.dim, false);
        let task = span_with(&lines[0], "▶");
        assert_eq!(task.content.as_ref(), "▶ first one two");
        assert_fg_bold(task, palette.in_progress, true);
        assert_fg_bold(span_with(&lines[0], "Todos"), palette.header_title, true);
        assert_eq!(span_with(&lines[0], "1/4").content.as_ref(), "1/4 done");
        assert_fg_bold(span_with(&lines[0], "1/4"), palette.header_accent, true);
    }

    #[test]
    fn render_todo_summary_clips_the_task_before_the_count() {
        let palette = todo_palette(ThemePreference::Oscura);
        let task = "abcdefghijklmnopqrstuvwxyz";
        let items = [item(task, TodoStatus::InProgress)];
        let wide = render_todo_summary(&items, 80, palette);
        assert_eq!(text_of(&wide[0]), format!("≡ Todos 0/1 done · ▶ {task}"));
        let chrome = "≡ Todos 0/1 done · ▶ ";
        let chrome_cols = UnicodeWidthStr::width(chrome);
        let width = chrome_cols + 4;
        let lines = render_todo_summary(&items, width, palette);
        assert_eq!(lines.len(), 1);
        let text = text_of(&lines[0]);
        assert!(text.starts_with(chrome), "{text}");
        assert!(text.ends_with('…'), "{text}");
        assert!(text.contains("0/1 done"));
        assert!(!text.contains(task), "{text}");
        assert_eq!(UnicodeWidthStr::width(text.as_str()), width);
        assert_eq!(
            span_with(&lines[0], "0/1 done").content.as_ref(),
            "0/1 done"
        );
        assert!(span_with(&lines[0], "Todos")
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(!span_with(&lines[0], "·")
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(span_with(&lines[0], "▶")
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        let exact = render_todo_summary(&items, chrome_cols, palette);
        assert_eq!(text_of(&exact[0]), chrome);
        let title_only = UnicodeWidthStr::width("≡ Todos 0/1 done");
        let tight = render_todo_summary(&items, title_only, palette);
        assert_eq!(text_of(&tight[0]), "≡ Todos 0/1 done");
    }

    #[test]
    fn render_todo_summary_clips_the_line_when_the_count_does_not_fit() {
        let mut palette = todo_palette(ThemePreference::Oscura);
        palette.header_title = (4, 5, 6);
        palette.header_accent = (7, 8, 9);
        let title = "≡ Todos 0/1 done";
        let title_cols = UnicodeWidthStr::width(title);
        assert!(title_cols > 4);
        let width = title_cols - 2;
        let pending = render_todo_summary(&[item("zzzzzz", TodoStatus::Pending)], width, palette);
        assert_eq!(pending.len(), 1);
        let text = text_of(&pending[0]);
        assert_eq!(UnicodeWidthStr::width(text.as_str()), width);
        assert!(title.starts_with(&text), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(!text.contains("zzzzzz"));
        assert!(!text.contains('╭'));
        assert_fg_bold(span_with(&pending[0], "Todos"), palette.header_title, true);
        assert_fg_bold(span_with(&pending[0], "≡"), palette.header_accent, true);

        let task = "n".repeat(40);
        let full = format!("≡ Todos 0/1 done · ▶ {task}");
        let clipped = render_todo_summary(&[item(&task, TodoStatus::InProgress)], width, palette);
        let clipped_text = text_of(&clipped[0]);
        assert_eq!(clipped_text, text);
        assert!(full.starts_with(&clipped_text), "{clipped_text}");
        assert!(!clipped_text.contains('▶'));
        assert!(!clipped_text.contains('…'));
    }
}
