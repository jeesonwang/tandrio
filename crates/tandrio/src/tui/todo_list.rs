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
        let (completed, total) = progress(items);
        return vec![compact_todo_line(
            window.first(),
            completed,
            total,
            width,
            palette,
        )];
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
    let current = items
        .iter()
        .find(|item| item.status == TodoStatus::InProgress);
    vec![compact_todo_line(current, completed, total, width, palette)]
}

fn compact_todo_line(
    item: Option<&TodoItem>,
    completed: usize,
    total: usize,
    width: usize,
    palette: TodoPalette,
) -> Line<'static> {
    let count = format!("{completed}/{total}");
    let Some(remaining) = width.checked_sub(count.width()) else {
        return Line::default();
    };
    let mut spans = Vec::new();
    if let Some(left) = remaining.checked_sub("Todos ".width()) {
        if let Some(item) = item {
            let used = compact_item_width(item, left.saturating_sub(1), palette);
            spans = todo_item_spans(item, used, palette);
        }
        spans.push(Span::raw(" ".repeat(left - spans_cols(&spans))));
        spans.push(Span::styled("Todos", title_style(palette.header_title)));
        spans.push(Span::raw(" "));
    } else {
        spans.push(Span::raw(" ".repeat(remaining)));
    }
    spans.push(Span::styled(count, title_style(palette.header_accent)));
    Line::from(spans)
}

// Measure only the visible task. The card renderer styles any spare cells as padding.
fn compact_item_width(item: &TodoItem, available: usize, palette: TodoPalette) -> usize {
    let (icon, _) = row_style(item.status, palette);
    let prefix = icon.width() + 1;
    let budget = available.saturating_sub(prefix);
    if budget == 0 {
        return 0;
    }
    let body = flatten_content(&item.content);
    let clipped = clip_body(&body, budget);
    // A truncation mark, whitespace or zero-width graphemes alone cannot identify a task.
    let original = if clipped == body {
        clipped.as_str()
    } else {
        clipped.strip_suffix('…').unwrap_or(&clipped)
    };
    if original
        .graphemes(true)
        .any(|g| g.width() > 0 && !g.trim().is_empty())
    {
        prefix + clipped.width()
    } else {
        0
    }
}

fn dim_style(palette: TodoPalette) -> Style {
    Style::default().fg(rgb(palette.dim))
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
    let progress = format!("{completed}/{total}");
    let below = total.saturating_sub(start + visible);
    let mut counts = match (start, below) {
        (0, 0) => String::new(),
        (0, n) => format!("↓{n}"),
        (n, 0) => format!("↑{n}"),
        (up, down) => format!("↑{up} ↓{down}"),
    };
    // Compress the separator and title before dropping any offscreen information.
    if " ≡ Todos  ".width() + progress.width() + counts.width() > inner {
        counts.retain(|c| c != ' ');
    }
    let count_budget = inner.saturating_sub(progress.width() + 1);
    if counts.width() > count_budget {
        counts.retain(|c| matches!(c, '↑' | '↓'));
        if counts.width() > count_budget {
            counts.clear();
        }
    }
    let label = title_spans(inner - counts.width(), &progress, palette);
    let remaining = inner - spans_cols(&label);
    if !counts.is_empty() && counts.width() + 2 <= remaining {
        counts = format!(" {counts} ");
    }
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

fn title_spans(max_cols: usize, progress: &str, palette: TodoPalette) -> Vec<Span<'static>> {
    let accent = title_style(palette.header_accent);
    let room = max_cols.saturating_sub(progress.width());
    let mut spans = Vec::new();
    if room >= "Todos  ".width() {
        let prefix = if room >= " ≡ Todos  ".width() {
            " ≡ "
        } else if room >= " Todos  ".width() {
            " "
        } else {
            ""
        };
        spans.push(Span::styled(prefix, accent));
        spans.push(Span::styled("Todos ", title_style(palette.header_title)));
    } else if room >= 2 {
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(clip_body(progress, max_cols), accent));
    if room > 0 {
        spans.push(Span::raw(" "));
    }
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

    fn seven_todos() -> [TodoItem; 7] {
        [
            item("确认范围", TodoStatus::Completed),
            item("准备环境", TodoStatus::Completed),
            item("补齐失败用例", TodoStatus::Completed),
            item("验证超时后的重试与取消", TodoStatus::InProgress),
            item("检查请求日志", TodoStatus::Pending),
            item("运行完整测试", TodoStatus::Pending),
            item("整理变更说明", TodoStatus::Pending),
        ]
    }

    #[test]
    fn rail7a_window_counts() {
        let items = seven_todos();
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

        for width in 14..=24 {
            let header = text_of(&render_todo_list(&items, width, palette, 10)[0]);
            assert_eq!(header.width(), width);
            assert!(
                header.contains("25/25") && header.contains("↑10") && header.contains("↓10"),
                "{header}"
            );
        }
        let header = text_of(&render_todo_list(&items, 13, palette, 10)[0]);
        assert!(
            header.contains("25/25") && header.contains("↑↓"),
            "{header}"
        );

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
            if width >= 10 {
                assert!(
                    header.contains("↑1 ↓1") || header.contains("↑1↓1"),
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
        for width in 8..=15 {
            let header = text_of(&render_todo_list(&items, width, palette, 2)[0]);
            assert!(header.contains("↑2") && !header.contains('↓'), "{header}");
        }
        let header = text_of(&render_todo_list(&items, 19, palette, 1)[0]);
        assert!(
            header.contains("≡ Todos 0/7") && header.contains("↑1↓1"),
            "{header}"
        );
        let header = text_of(&render_todo_list(&items, 18, palette, 1)[0]);
        assert!(
            header.contains("Todos 0/7") && header.contains("↑1") && header.contains("↓1"),
            "{header}"
        );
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
    fn rail7c_summary_widths() {
        let items = seven_todos();
        let palette = todo_palette(ThemePreference::Oscura);
        let summary = |width| text_of(&render_todo_summary(&items, width, palette)[0]);
        assert_eq!(summary(36), "▶ 验证超时后的重试与取消   Todos 3/7");
        assert_eq!(summary(9), "Todos 3/7");
        assert_eq!(summary(8), "     3/7");
        assert_eq!(summary(3), "3/7");
        assert!(summary(2).is_empty());
        assert!(render_todo_summary(&[], 36, palette).is_empty());
        for width in 0..=40 {
            let area = ratatui::layout::Rect::new(0, 0, width as u16, 1);
            let lines = super::render_todo_list_in(&items, area, palette, 3);
            let text = summary(width);
            if width == 0 {
                assert!(lines.is_empty());
            } else {
                assert_eq!(lines.len(), 1);
                assert_eq!(text_of(&lines[0]), text);
            }
            match width {
                0..=2 => assert!(text.is_empty()),
                3..=8 => assert_eq!(text.trim_start(), "3/7"),
                9..=14 => assert_eq!(text.trim_start(), "Todos 3/7"),
                _ => assert!(
                    text.starts_with("▶ 验") && text.ends_with(" Todos 3/7"),
                    "{text}"
                ),
            }
            if width >= 3 {
                assert_eq!(text.width(), width);
            }
        }
    }

    #[test]
    fn rail7c_scrolled_row_is_not_folded_summary() {
        let items = [
            item("第一项", TodoStatus::InProgress),
            item("完成", TodoStatus::Completed),
            item("完成二", TodoStatus::Completed),
            item("已取消", TodoStatus::Cancelled),
        ];
        let palette = todo_palette(ThemePreference::Paper);
        for height in [1, 2] {
            let area = ratatui::layout::Rect::new(0, 0, 27, height);
            let lines = super::render_todo_list_in(&items, area, palette, usize::MAX);
            let manual = text_of(&lines[0]);
            assert!(manual.starts_with("✗ 已取消"), "{manual}");
            assert!(manual.ends_with(" Todos 2/4"));
            for part in ["✗", "已取消"] {
                let style = span_with(&lines[0], part).style;
                assert!(style.add_modifier.contains(Modifier::CROSSED_OUT));
                assert_eq!(style.fg, Some(super::rgb(palette.dim)));
            }
            let completed = super::render_todo_list_in(&items, area, palette, 1);
            assert_fg_bold(span_with(&completed[0], "✔"), palette.completed, false);
            assert_fg_bold(span_with(&completed[0], "完成"), palette.dim, false);
        }
        let folded = text_of(&render_todo_summary(&items, 27, palette)[0]);
        assert!(folded.starts_with("▶ 第一项") && folded.ends_with(" Todos 2/4"));
    }

    #[test]
    fn rail7c_double_digits_and_whole_graphemes() {
        let palette = todo_palette(ThemePreference::Oscura);
        let mut items = vec![item("ok", TodoStatus::Completed); 12];
        items[0] = item("中e\u{301}👩‍💻\n任务", TodoStatus::InProgress);
        items[1].status = TodoStatus::Cancelled;
        for width in 0..=40 {
            let text = text_of(&render_todo_summary(&items, width, palette)[0]);
            let body = match width {
                0..=4 => {
                    assert!(text.is_empty());
                    continue;
                }
                5..=10 => {
                    assert_eq!(text, format!("{:>width$}", "10/12"));
                    continue;
                }
                11..=16 => "",
                17 => "▶ 中…",
                18..=19 => "▶ 中e\u{301}…",
                20 => "▶ 中e\u{301}👩‍💻…",
                21..=22 => "▶ 中e\u{301}👩‍💻 …",
                23 => "▶ 中e\u{301}👩‍💻 任…",
                _ => "▶ 中e\u{301}👩‍💻 任务",
            };
            assert_eq!(
                text,
                format!("{body}{}Todos 10/12", " ".repeat(width - body.width() - 11))
            );
        }
        for name in [
            "",
            "  \n",
            "\u{301}",
            "\u{200b}中文",
            "\u{301}中文",
            "\n中文",
        ] {
            let row = render_todo_summary(&[item(name, TodoStatus::InProgress)], 14, palette);
            assert_eq!(text_of(&row[0]), "     Todos 0/1", "{name:?}");
        }
        let row = render_todo_summary(&[item("e\u{301}", TodoStatus::InProgress)], 13, palette);
        assert_eq!(text_of(&row[0]), "▶ e\u{301} Todos 0/1");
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
        assert_eq!(text, format!("{:>40}", "Todos 2/4"));
        assert!(!text.contains("wait"));
        assert!(!text.contains("drop"));
        assert!(!text.contains("shipped"));
        assert!(!text.contains('╭') && !text.contains('│') && !text.contains('─'));
        assert!(!text.contains(['≡', '·']));
        assert_eq!(span_with(&lines[0], "Todos").content.as_ref(), "Todos");
        assert_fg_bold(span_with(&lines[0], "Todos"), palette.header_title, true);
        assert_eq!(span_with(&lines[0], "2/4").content.as_ref(), "2/4");
        assert_fg_bold(span_with(&lines[0], "2/4"), palette.header_accent, true);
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
        assert_eq!(text_of(&cancelled[0]), format!("{:>40}", "Todos 0/2"));
        let finished = render_todo_summary(
            &[
                item("a", TodoStatus::Completed),
                item("b", TodoStatus::Completed),
            ],
            40,
            palette,
        );
        assert_eq!(text_of(&finished[0]), format!("{:>40}", "Todos 2/2"));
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
        assert_eq!(text, format!("▶ first one two{:>65}", "Todos 1/4"));
        assert!(!text.contains("wait"));
        assert!(!text.contains("second"));
        assert!(!text.contains("shipped"));
        assert!(!text.contains('\n') && !text.contains('\t'));
        assert!(!text.contains('╭') && !text.contains('│'));
        assert!(!text.contains(['≡', '·']));
        for part in ["▶", "first one two"] {
            assert_fg_bold(span_with(&lines[0], part), palette.in_progress, true);
        }
        assert_fg_bold(span_with(&lines[0], "Todos"), palette.header_title, true);
        assert_eq!(span_with(&lines[0], "1/4").content.as_ref(), "1/4");
        assert_fg_bold(span_with(&lines[0], "1/4"), palette.header_accent, true);
    }

    #[test]
    fn render_todo_summary_clips_the_task_before_the_count() {
        let palette = todo_palette(ThemePreference::Oscura);
        let task = "abcdefghijklmnopqrstuvwxyz";
        let items = [item(task, TodoStatus::InProgress)];
        let wide = render_todo_summary(&items, 80, palette);
        assert_eq!(text_of(&wide[0]), format!("▶ {task}{:>52}", "Todos 0/1"));
        let width = "▶ abc… Todos 0/1".width();
        let lines = render_todo_summary(&items, width, palette);
        assert_eq!(lines.len(), 1);
        assert_eq!(text_of(&lines[0]), "▶ abc… Todos 0/1");
        assert_eq!(line_width(&lines[0]), width);
        assert_fg_bold(span_with(&lines[0], "0/1"), palette.header_accent, true);
        assert_fg_bold(span_with(&lines[0], "Todos"), palette.header_title, true);
        assert_fg_bold(span_with(&lines[0], "▶"), palette.in_progress, true);
        let exact = render_todo_summary(&items, 13, palette);
        assert_eq!(text_of(&exact[0]), "    Todos 0/1");
        let tight = render_todo_summary(&items, 9, palette);
        assert_eq!(text_of(&tight[0]), "Todos 0/1");
    }

    #[test]
    fn render_todo_summary_omits_the_label_then_the_whole_count() {
        let mut palette = todo_palette(ThemePreference::Oscura);
        palette.header_accent = (7, 8, 9);
        for status in [TodoStatus::Pending, TodoStatus::InProgress] {
            let items = [item("zzzzzz", status)];
            let lines = render_todo_summary(&items, 7, palette);
            assert_eq!(lines.len(), 1);
            assert_eq!(line_width(&lines[0]), 7);
            assert_eq!(text_of(&lines[0]), "    0/1");
            assert_fg_bold(span_with(&lines[0], "0/1"), palette.header_accent, true);
            assert!(text_of(&render_todo_summary(&items, 2, palette)[0]).is_empty());
        }
    }
}
