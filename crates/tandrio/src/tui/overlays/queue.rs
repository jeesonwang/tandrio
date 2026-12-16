use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::tui::card::selection_row_with_styles;
use crate::tui::QueuePalette;
use crate::ui::InputEvent;
use shell::QueuedPromptView;

pub(crate) const QUEUE_WINDOW: usize = 5;
pub(crate) const LIST_TITLE: &str = "Queued";
pub(crate) const LIST_HINT: &str = "↑ to review";
const ROW_PREFIX: &str = "  ↳ ";

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueState {
    pub selected: usize,
    pub focused: bool,
}

pub(crate) struct QueueListInteraction {
    pub focused: bool,
    pub selected: usize,
    pub show_review_hint: bool,
}

/// Only actual row commands may reveal a selection or modify the queue.
pub(crate) fn is_row_command(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('d' | 'D' | 'e' | 'E' | 'j' | 'J' | 'k' | 'K') => {
            !overlay_blocks_modified_char(key)
        }
        KeyCode::Char('x') | KeyCode::Enter => key.modifiers.is_empty(),
        _ => false,
    }
}

pub(crate) fn handle_key(
    state: &mut QueueState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    // A modified Enter must not promote the selected row.
    if is_ctrl_enter(&key) || is_ctrl_o(&key) {
        return None;
    }
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Up => {
            move_selection(state, -1, ctx.queued.len());
            None
        }
        KeyCode::Down => {
            move_selection(state, 1, ctx.queued.len());
            None
        }
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step, ctx.queued.len());
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step, ctx.queued.len());
            None
        }
        KeyCode::Char('j' | 'J') if any_leased(ctx) => None,
        KeyCode::Char('k' | 'K') if any_leased(ctx) => None,
        KeyCode::Char('j' | 'J') => reorder(state, 1, ctx),
        KeyCode::Char('k' | 'K') => reorder(state, -1, ctx),
        KeyCode::Char('d' | 'D') => unlocked_id(state, ctx).map(InputEvent::QueueRemove),
        KeyCode::Char('e' | 'E') => unlocked_id(state, ctx).map(InputEvent::QueueBeginEdit),
        KeyCode::Enter if key.modifiers.is_empty() => selected_item(state, ctx)
            .filter(|item| item.kind == shell::QueuedKind::Prompt && !item.inject && !item.leased)
            .map(|item| InputEvent::QueueSteer(item.prompt_id.clone())),
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut QueueState, delta: i32, queued_len: usize) {
    let last = queued_len.saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

fn is_ctrl_enter(key: &KeyEvent) -> bool {
    key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn is_ctrl_o(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'o'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn any_leased(ctx: OverlayCtx<'_>) -> bool {
    ctx.queued.iter().any(|item| item.leased)
}

fn selected_item<'a>(state: &QueueState, ctx: OverlayCtx<'a>) -> Option<&'a QueuedPromptView> {
    ctx.queued.get(state.selected)
}

fn unlocked_id(state: &QueueState, ctx: OverlayCtx<'_>) -> Option<String> {
    selected_item(state, ctx)
        .filter(|item| !item.leased)
        .map(|item| item.prompt_id.clone())
}

fn steering_status(item: &QueuedPromptView) -> Option<&'static str> {
    if item.leased {
        Some("steering")
    } else if item.inject {
        Some("steer")
    } else {
        None
    }
}

fn reorder(state: &mut QueueState, delta: i32, ctx: OverlayCtx<'_>) -> Option<InputEvent> {
    let selected = state.selected;
    let last = ctx.queued.len().saturating_sub(1) as i32;
    let target = selected as i32 + delta;
    if ctx.queued.is_empty() || target < 0 || target > last {
        return None;
    }
    let prompt_id = ctx.queued.get(selected)?.prompt_id.clone();
    state.selected = target as usize;
    Some(InputEvent::QueueReorder { prompt_id, delta })
}

pub(crate) fn visible_item_count(queued_len: usize, focused: bool, height: u16) -> usize {
    let rows = list_height(queued_len, focused).min(height);
    usize::from(rows.saturating_sub(2))
}

pub(crate) fn clamp_queue_scroll(len: usize, visible: usize, scroll: usize) -> usize {
    if visible == 0 {
        0
    } else {
        scroll.min(len.saturating_sub(visible))
    }
}

pub(crate) fn reveal_queue_scroll(scroll: usize, selected: usize, visible: usize) -> usize {
    if visible == 0 {
        return scroll;
    }
    if selected < scroll {
        selected
    } else if selected >= scroll + visible {
        selected + 1 - visible
    } else {
        scroll
    }
}

pub(crate) fn list_height(queued_len: usize, focused: bool) -> u16 {
    if queued_len == 0 {
        return 0;
    }
    let window = if focused { QUEUE_WINDOW } else { 3 };
    2 + queued_len.min(window) as u16
}

#[cfg(test)]
pub(crate) fn render_list(
    queued: &[QueuedPromptView],
    width: usize,
    focused: bool,
    selected: usize,
    scroll: usize,
    editing_id: Option<&str>,
    palette: QueuePalette,
) -> Vec<Line<'static>> {
    render_list_in(
        queued,
        Rect::new(0, 0, width as u16, 7),
        QueueListInteraction {
            focused,
            selected,
            show_review_hint: !focused,
        },
        scroll,
        editing_id,
        palette,
    )
}

pub(crate) fn render_list_in(
    queued: &[QueuedPromptView],
    area: Rect,
    interaction: QueueListInteraction,
    scroll: usize,
    editing_id: Option<&str>,
    palette: QueuePalette,
) -> Vec<Line<'static>> {
    let QueueListInteraction {
        focused,
        selected,
        show_review_hint,
    } = interaction;
    if queued.is_empty() || area.height == 0 {
        return Vec::new();
    }
    let width = area.width as usize;
    let steering = queued.iter().filter_map(steering_status).count();
    let waiting = queued.len() - steering;
    let mixed = steering > 0 && waiting > 0;
    let mut lines = vec![Line::from(title_spans(width, steering, waiting, palette))];
    let visible = visible_item_count(queued.len(), focused, area.height);
    if visible == 0 {
        return lines;
    }
    let scroll = clamp_queue_scroll(queued.len(), visible, scroll);
    for (idx, item) in queued.iter().enumerate().skip(scroll).take(visible) {
        lines.push(item_line(
            item,
            width,
            focused && idx == selected,
            mixed,
            editing_id,
            palette,
        ));
    }
    let hidden = queued.len() - visible;
    let footer = if focused {
        Line::default()
    } else {
        preview_footer(width, hidden, show_review_hint, palette)
    };
    lines.push(footer);
    lines
}

fn preview_footer(
    width: usize,
    hidden: usize,
    show_hint: bool,
    palette: QueuePalette,
) -> Line<'static> {
    let mut text = String::new();
    if hidden > 0 {
        text = format!("+{hidden} more");
        if text.len() > width {
            text = format!("+{hidden}");
            if text.len() > width {
                return Line::default();
            }
        } else if text.len() + 4 <= width {
            text.insert_str(0, "    ");
        }
    }
    if show_hint {
        let hint = if hidden > 0 {
            format!("{text} · {LIST_HINT}")
        } else {
            format!("    {LIST_HINT}")
        };
        if UnicodeWidthStr::width(hint.as_str()) <= width {
            text = hint;
        }
    }
    Line::from(Span::styled(text, Style::default().fg(rgb(palette.hint))))
}

fn title_spans(
    width: usize,
    steering: usize,
    waiting: usize,
    palette: QueuePalette,
) -> Vec<Span<'static>> {
    let accent = title_style(palette.header_accent);
    let title = title_style(palette.header_title);
    let mut spans = vec![Span::styled("≡ ", accent)];
    if steering > 0 {
        spans.push(Span::styled("Steering ", title));
        spans.push(Span::styled(steering.to_string(), accent));
    }
    if waiting > 0 {
        if steering > 0 {
            spans.push(Span::styled(" · ", accent));
        }
        spans.push(Span::styled(LIST_TITLE, title));
        spans.push(Span::styled(format!(" {waiting}"), accent));
    }
    if spans_cols(&spans) <= width {
        return spans;
    }
    let compact = match (steering, waiting) {
        (0, n) => format!("Q{n}"),
        (n, 0) => format!("S{n}"),
        (s, q) => format!("S{s} Q{q}"),
    };
    let text = if compact.len() <= width {
        compact
    } else {
        clip_body(&(steering + waiting).to_string(), width)
    };
    vec![Span::styled(text, accent)]
}

fn title_style(color: (u8, u8, u8)) -> Style {
    Style::default().fg(rgb(color)).add_modifier(Modifier::BOLD)
}

fn item_line(
    item: &QueuedPromptView,
    width: usize,
    selected: bool,
    mixed: bool,
    editing_id: Option<&str>,
    palette: QueuePalette,
) -> Line<'static> {
    let mut inner = inner_spans(item, width, mixed, editing_id, palette);
    let pad = width.saturating_sub(spans_cols(&inner));
    if pad > 0 {
        inner.push(Span::raw(" ".repeat(pad)));
    }
    if selected && width > UnicodeWidthStr::width(ROW_PREFIX) {
        let bg = rgb(palette.selected_bg);
        for span in &mut inner {
            span.style = span.style.bg(bg);
        }
    }
    Line::from(inner)
}

fn row_lead(item: &QueuedPromptView, inner_w: usize, mixed: bool) -> (&'static str, String) {
    // On tiny mixed rows the group marker takes the arrow's place.
    let prefix = if mixed && inner_w < 10 {
        ""
    } else {
        ROW_PREFIX
    };
    let marker = if mixed {
        let remaining = inner_w.saturating_sub(prefix.width());
        let status = steering_status(item);
        let label = status.unwrap_or("queued");
        let short = if status.is_some() { "S" } else { "Q" };
        // Leave four columns for the preview, or two with an abbreviated marker.
        if remaining >= label.len() + 7 {
            format!("[{label}] ")
        } else if remaining >= 6 {
            format!("[{short}] ")
        } else {
            clip_columns(&format!("{short} "), remaining)
        }
    } else {
        String::new()
    };
    (prefix, marker)
}

pub(crate) fn can_review(queued: &[QueuedPromptView], selected: usize, width: usize) -> bool {
    let Some(item) = queued.get(selected) else {
        return false;
    };
    if width <= ROW_PREFIX.width() {
        return false;
    }
    let steering = steering_status(item).is_some();
    let mixed = queued
        .iter()
        .any(|row| steering_status(row).is_some() != steering);
    let (prefix, marker) = row_lead(item, width, mixed);
    let mut remaining = width.saturating_sub(prefix.width() + marker.width());
    for grapheme in item.preview.graphemes(true) {
        let cols = match grapheme {
            "\n" | "\t" => 1,
            _ => grapheme.width(),
        };
        if cols > remaining {
            break;
        }
        if cols > 0 && !grapheme.trim().is_empty() {
            return true;
        }
        remaining -= cols;
    }
    false
}

fn inner_spans(
    item: &QueuedPromptView,
    inner_w: usize,
    mixed: bool,
    editing_id: Option<&str>,
    palette: QueuePalette,
) -> Vec<Span<'static>> {
    let (prefix, marker) = row_lead(item, inner_w, mixed);
    let prefix_cols = UnicodeWidthStr::width(prefix);
    if prefix_cols > inner_w {
        let clipped = clip_columns(prefix, inner_w);
        if clipped.is_empty() {
            return Vec::new();
        }
        return vec![Span::styled(
            clipped,
            Style::default().fg(rgb(palette.prefix)),
        )];
    }
    let mut spans = vec![Span::styled(
        prefix,
        Style::default().fg(rgb(palette.prefix)),
    )];
    let remaining = inner_w - prefix_cols - marker.width();
    let status = steering_status(item);
    if mixed {
        spans.push(Span::styled(
            marker,
            Style::default().fg(rgb(palette.suffix)),
        ));
    }
    let detail = if editing_id == Some(item.prompt_id.as_str()) {
        "editing"
    } else if mixed {
        ""
    } else {
        status.unwrap_or_default()
    };
    let preview = flatten_preview(&item.preview);
    let body = selection_row_with_styles(
        &preview,
        detail,
        remaining,
        !detail.is_empty(),
        Style::default()
            .fg(rgb(palette.preview))
            .add_modifier(Modifier::ITALIC),
        Style::default().fg(rgb(palette.suffix)),
    );
    spans.extend(body.spans);
    spans
}

fn flatten_preview(preview: &str) -> String {
    preview
        .chars()
        .map(|ch| match ch {
            '\n' | '\t' => ' ',
            other => other,
        })
        .collect()
}

fn spans_cols(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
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

#[cfg(test)]
mod tests {
    use super::{
        clamp_queue_scroll, handle_key, list_height, render_list, reveal_queue_scroll,
        visible_item_count, QueueState,
    };
    use crate::config::ThemePreference;
    use crate::tui::overlays::OverlayCtx;
    use crate::tui::{queue_palette, QueuePalette};
    use crate::ui::InputEvent;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Modifier;
    use shell::{QueuedKind, QueuedPromptView};
    use std::path::Path;
    use unicode_width::UnicodeWidthStr;

    fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
        super::rgb(c)
    }

    fn item(id: &str, preview: &str) -> QueuedPromptView {
        QueuedPromptView {
            prompt_id: id.into(),
            preview: preview.into(),
            text: preview.into(),
            image_spans: Vec::new(),
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
        }
    }

    fn ctx<'a>(queued: &'a [QueuedPromptView]) -> OverlayCtx<'a> {
        OverlayCtx {
            width: 80,
            height: 24,
            page_step: 8,
            queued,
            cwd: Path::new("/"),
            subagents: &[],
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn line_text(line: &ratatui::text::Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn lines_text(lines: &[ratatui::text::Line<'_>]) -> String {
        lines.iter().map(line_text).collect::<Vec<_>>().join("\n")
    }

    fn assert_span_fg(line: &ratatui::text::Line<'_>, needle: &str, color: (u8, u8, u8)) {
        let span = line
            .spans
            .iter()
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in {}", line_text(line)));
        assert_eq!(span.style.fg, Some(rgb(color)), "{needle}");
    }

    fn assert_span_bg(line: &ratatui::text::Line<'_>, needle: &str, color: (u8, u8, u8)) {
        let span = line
            .spans
            .iter()
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in {}", line_text(line)));
        assert_eq!(span.style.bg, Some(rgb(color)), "{needle}");
    }

    #[test]
    fn list_height_reserves_header_and_hint_for_preview_and_review() {
        assert_eq!(list_height(0, false), 0);
        assert_eq!(list_height(1, false), 3);
        assert_eq!(list_height(1, true), 3);
        assert_eq!(list_height(3, false), 5);
        assert_eq!(list_height(9, false), 5);
        assert_eq!(list_height(9, true), 7);
    }

    #[test]
    fn render_list_unfocused_has_header_arrow_hint_no_selection_bg() {
        let queued = vec![item("a", "alpha"), item("b", "beta")];
        let palette = queue_palette(ThemePreference::Oscura);
        let lines = render_list(&queued, 40, false, 1, 0, None, palette);
        let header = line_text(&lines[0]);
        let hint = line_text(lines.last().unwrap());
        assert_eq!(header.trim(), "≡ Queued 2");
        assert_eq!(hint.trim(), "↑ to review");
        assert_eq!(lines.len(), 4);
        assert!(lines
            .iter()
            .all(|line| !line_text(line).chars().any(|ch| "╭╮╰╯│─".contains(ch))));
        for line in [&header, &hint] {
            assert!(!line.contains("Queued follow-up inputs"), "{line}");
            assert!(!line.contains('•'), "{line}");
        }
        assert!(line_text(&lines[1]).contains("↳"));
        assert!(line_text(&lines[1]).contains("alpha"));
        assert!(line_text(&lines[2]).contains("beta"));
        assert!(lines[2]
            .spans
            .iter()
            .all(|s| { s.style.bg.is_none() || s.style.bg == Some(ratatui::style::Color::Reset) }));
    }

    #[test]
    fn render_list_focused_drops_hint_and_paints_selected_bg() {
        let queued = vec![item("a", "alpha")];
        let palette = queue_palette(ThemePreference::Oscura);
        let lines = render_list(&queued, 40, true, 0, 0, None, palette);
        assert!(lines.iter().all(|l| !line_text(l).contains("↑ to review")));
        let row = &lines[1];
        assert!(
            row.spans
                .iter()
                .any(|s| s.style.bg == Some(rgb(palette.selected_bg))),
            "focused selected row must paint selected_bg"
        );
        assert!(row
            .spans
            .iter()
            .all(|span| span.style.bg == Some(rgb(palette.selected_bg))));
        assert_eq!(UnicodeWidthStr::width(line_text(row).as_str()), 40);
        assert_eq!(line_text(lines.last().expect("reserved hint row")), "");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn render_list_steer_suffix_is_not_italic() {
        let mut steer = item("s", "please continue");
        steer.inject = true;
        let lines = render_list(
            &[steer],
            40,
            false,
            0,
            0,
            None,
            queue_palette(ThemePreference::Oscura),
        );
        let item_line = &lines[1];
        assert!(line_text(item_line).contains("steer"));
        assert!(
            item_line.spans.iter().any(|s| {
                s.content.contains("please continue")
                    && s.style.add_modifier.contains(Modifier::ITALIC)
            }),
            "preview spans must be italic"
        );
        assert!(
            item_line.spans.iter().any(|s| {
                s.content.contains("steer") && !s.style.add_modifier.contains(Modifier::ITALIC)
            }),
            "the steer span must not be italic"
        );
    }

    #[test]
    fn queue_row_leased_badge_is_steering() {
        let mut leased = item("a", "alpha");
        leased.leased = true;
        leased.inject = true;
        leased.kind = QueuedKind::Skill;
        let line = &render_list(
            &[leased],
            40,
            false,
            0,
            0,
            None,
            queue_palette(ThemePreference::Oscura),
        )[1];
        let text = line_text(line);
        assert!(
            text.contains("steering"),
            "leased rows must badge steering: {text}"
        );
        assert!(
            !line.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
    }

    #[test]
    fn queue_row_inject_badge_is_steer_over_skill() {
        let mut inject = item("a", "alpha");
        inject.inject = true;
        inject.kind = QueuedKind::Skill;
        let line = &render_list(
            &[inject],
            40,
            false,
            0,
            0,
            None,
            queue_palette(ThemePreference::Oscura),
        )[1];
        let text = line_text(line);
        assert!(
            text.contains("steer"),
            "inject rows must badge steer: {text}"
        );
        assert!(
            !text.contains("steering"),
            "unleased inject is steer, not steering: {text}"
        );
        assert!(
            !line.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
    }

    #[test]
    fn render_list_editing_suffix_covers_skill() {
        let mut skill = item("s", "/skill review");
        skill.kind = QueuedKind::Skill;
        let lines = render_list(
            &[skill],
            40,
            false,
            0,
            0,
            Some("s"),
            queue_palette(ThemePreference::Oscura),
        );
        let text = line_text(&lines[1]);
        assert!(text.contains("editing"), "{text}");
        assert!(
            !lines[1]
                .spans
                .iter()
                .any(|span| span.content.trim() == "skill"),
            "{text}"
        );
    }

    #[test]
    fn render_list_preview_uses_fg_italic() {
        let palette = queue_palette(ThemePreference::Oscura);
        let lines = render_list(&[item("a", "继续")], 40, false, 0, 0, None, palette);
        let row = &lines[1];
        let prefix = row
            .spans
            .iter()
            .find(|span| span.content.contains('↳'))
            .expect("prefix");
        assert_eq!(prefix.style.fg, Some(rgb(palette.prefix)));
        assert!(!prefix.style.add_modifier.contains(Modifier::ITALIC));
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(palette.preview)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        let hint = lines
            .last()
            .expect("hint")
            .spans
            .iter()
            .find(|span| span.content.contains('↑'))
            .expect("hint span");
        assert_eq!(hint.style.fg, Some(rgb(palette.hint)));
        assert!(!hint.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn render_list_steer_suffix_uses_writing() {
        let palette = queue_palette(ThemePreference::Oscura);
        let mut steer = item("s", "继续");
        steer.inject = true;
        let row = &render_list(&[steer], 40, false, 0, 0, None, palette)[1];
        let text = line_text(row);
        assert!(
            text.contains("继续 steer"),
            "suffix stays one space after the preview, not right-aligned: {text}"
        );
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(palette.preview)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        let badge = row
            .spans
            .iter()
            .find(|span| span.content.trim() == "steer")
            .expect("steer");
        assert_eq!(badge.style.fg, Some(rgb(palette.suffix)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn render_list_steering_and_editing_use_writing() {
        let palette = queue_palette(ThemePreference::Oscura);
        let mut leased = item("l", "夏季");
        leased.leased = true;
        leased.inject = true;
        let leased_row = &render_list(&[leased], 40, false, 0, 0, None, palette)[1];
        let steering = leased_row
            .spans
            .iter()
            .find(|span| span.content.trim() == "steering")
            .expect("steering");
        assert_eq!(steering.style.fg, Some(rgb(palette.suffix)));
        assert!(!steering.style.add_modifier.contains(Modifier::ITALIC));
        assert!(
            !leased_row
                .spans
                .iter()
                .any(|span| span.content.trim() == "steer"),
            "leased wins over inject"
        );

        let mut editing = item("e", "记");
        editing.leased = true;
        editing.inject = true;
        let editing_row = &render_list(&[editing], 40, false, 0, 0, Some("e"), palette)[1];
        let badge = editing_row
            .spans
            .iter()
            .find(|span| span.content.trim() == "editing")
            .expect("editing");
        assert_eq!(badge.style.fg, Some(rgb(palette.suffix)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
        assert!(
            !editing_row.spans.iter().any(|span| {
                let trimmed = span.content.trim();
                trimmed == "steering" || trimmed == "steer"
            }),
            "editing covers lease and inject"
        );
    }

    #[test]
    fn render_list_skill_kind_has_no_skill_suffix() {
        let mut skill = item("s", "/skill review");
        skill.kind = QueuedKind::Skill;
        let row = &render_list(
            &[skill],
            40,
            false,
            0,
            0,
            None,
            queue_palette(ThemePreference::Oscura),
        )[1];
        let text = line_text(row);
        assert!(text.contains("/skill review"), "{text}");
        assert!(
            !row.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
        let body: Vec<_> = row
            .spans
            .iter()
            .filter(|span| {
                let trimmed = span.content.trim();
                !trimmed.is_empty() && trimmed != "│" && !span.content.contains('↳')
            })
            .collect();
        assert_eq!(body.len(), 1, "only the preview body span: {text}");
        assert!(body[0].content.contains("/skill review"));
    }

    #[test]
    fn render_list_focused_selected_keeps_fg_on_slash_sel() {
        let palette = queue_palette(ThemePreference::Oscura);
        let row = &render_list(&[item("a", "继续")], 40, true, 0, 0, None, palette)[1];
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(palette.preview)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(preview.style.bg, Some(rgb(palette.selected_bg)));

        // Selection background must not rebuild styles.
        let mut steer = item("s", "继续");
        steer.inject = true;
        let selected = &render_list(&[steer], 40, true, 0, 0, None, palette)[1];
        let prefix = selected
            .spans
            .iter()
            .find(|span| span.content.contains('↳'))
            .expect("prefix");
        assert_eq!(prefix.style.fg, Some(rgb(palette.prefix)));
        assert!(!prefix.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(prefix.style.bg, Some(rgb(palette.selected_bg)));
        let body = selected
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(body.style.fg, Some(rgb(palette.preview)));
        assert!(body.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(body.style.bg, Some(rgb(palette.selected_bg)));
        let badge = selected
            .spans
            .iter()
            .find(|span| span.content.trim() == "steer")
            .expect("steer");
        assert_eq!(badge.style.fg, Some(rgb(palette.suffix)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(badge.style.bg, Some(rgb(palette.selected_bg)));
    }

    #[test]
    fn render_list_uses_a_custom_palette() {
        let palette = QueuePalette {
            header_accent: (2, 0, 0),
            header_title: (3, 0, 0),
            prefix: (4, 0, 0),
            preview: (5, 0, 0),
            suffix: (6, 0, 0),
            hint: (7, 0, 0),
            selected_bg: (8, 0, 0),
        };
        let mut steer = item("s", "alpha");
        steer.inject = true;
        let lines = render_list(&[steer.clone()], 40, true, 0, 0, None, palette);
        let top = &lines[0];
        assert_span_fg(top, "≡", palette.header_accent);
        assert_span_fg(top, "Steering", palette.header_title);
        assert_span_fg(top, "1", palette.header_accent);
        let row = &lines[1];
        assert_span_fg(row, "↳", palette.prefix);
        assert_span_fg(row, "alpha", palette.preview);
        assert_span_fg(row, "steer", palette.suffix);
        assert_span_bg(row, "alpha", palette.selected_bg);
        let unfocused = render_list(&[steer], 40, false, 0, 0, None, palette);
        let hint = unfocused
            .last()
            .expect("bottom hint")
            .spans
            .iter()
            .find(|span| span.content.contains('↑'))
            .expect("hint span");
        assert_eq!(hint.style.fg, Some(rgb(palette.hint)));
        assert!(!hint.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn render_list_previews_three_and_reviews_five() {
        let queued: Vec<_> = (0..7)
            .map(|i| item(&format!("{i}"), &format!("item {i}")))
            .collect();
        let palette = queue_palette(ThemePreference::Oscura);
        let head = render_list(&queued, 40, false, 0, 0, None, palette);
        let head_text = lines_text(&head);
        assert_eq!(head.len(), 5);
        assert!(head_text.contains("item 0") && head_text.contains("item 2"));
        assert!(!head_text.contains("item 3"));
        assert!(line_text(&head[4]).contains("+4 more"));
        assert!(line_text(&head[4]).contains("↑ to review"));
        let next = render_list(&queued, 40, true, 0, 1, None, palette);
        assert_eq!(next.len(), 7);
        let next_text = lines_text(&next);
        assert!(!next_text.contains("more"));
        assert!(!next_text.contains("item 0"));
        assert!(next_text.contains("item 5"));
        assert!(!next_text.contains("item 6"));
    }

    #[test]
    fn mixed_queue_counts_all_rows_and_keeps_original_order() {
        let palette = queue_palette(ThemePreference::Oscura);
        let mut queued = [
            item("a", "first"),
            item("b", "second"),
            item("c", "third"),
            item("d", "last"),
        ];
        queued[1].inject = true;
        queued[3].leased = true;
        let lines = render_list(&queued, 40, false, 1, 0, None, palette);
        assert_eq!(line_text(&lines[0]), "≡ Steering 2 · Queued 2");
        assert!(line_text(&lines[1]).contains("[queued] first"));
        assert!(line_text(&lines[2]).contains("[steer] second"));
        assert!(line_text(&lines[3]).contains("[queued] third"));
        assert!(line_text(&lines[4]).contains("+1 more"));

        let lines = render_list(&queued, 40, true, 1, 0, Some("b"), palette);
        assert_span_bg(&lines[2], "[steer]", palette.selected_bg);
        assert_span_bg(&lines[2], "second", palette.selected_bg);
        assert!(line_text(&lines[2]).contains("editing"));
        assert!(line_text(&lines[4]).contains("[steering] last"));
        let steering = render_list(&queued[1..2], 40, false, 0, 0, None, palette);
        assert_eq!(line_text(&steering[0]), "≡ Steering 1");
        assert!(!line_text(&steering[1]).contains("[steer]"));
    }

    #[test]
    fn mixed_preview_fits_narrow_and_short_areas_without_review_hint() {
        let palette = queue_palette(ThemePreference::Oscura);
        let mut queued = [
            item("a", "第一条"),
            item("b", "第二条"),
            item("c", "第三条"),
        ];
        queued[1].inject = true;
        for width in 0..=32 {
            let lines = super::render_list_in(
                &queued,
                ratatui::layout::Rect::new(0, 0, width, 3),
                super::QueueListInteraction {
                    focused: false,
                    selected: 1,
                    show_review_hint: false,
                },
                1,
                None,
                palette,
            );
            assert_eq!(lines.len(), 3);
            assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
            assert!(!lines_text(&lines).contains("↑"));
            if width >= 7 {
                assert!(line_text(&lines[2]).contains("+2 more"));
            }
            if width == 12 {
                assert!(line_text(&lines[0]).contains("S1"));
                assert!(line_text(&lines[0]).contains("Q2"));
                assert!(line_text(&lines[1]).contains("[S] 第"));
            }
        }
    }

    #[test]
    fn render_list_narrow_title_keeps_count_and_fits_without_borders() {
        let palette = queue_palette(ThemePreference::Oscura);
        let lines = render_list(&[item("a", "alpha")], 8, false, 0, 0, None, palette);
        let top = line_text(&lines[0]);
        assert!(UnicodeWidthStr::width(top.as_str()) <= 8);
        assert!(top.contains('1'));
        assert!(lines
            .iter()
            .all(|line| !line_text(line).chars().any(|ch| "╭╮╰╯│─".contains(ch))));
        assert!(!line_text(lines.last().unwrap()).contains('↑'));
    }

    #[test]
    fn render_list_short_area_keeps_review_hint_out_of_header() {
        let palette = queue_palette(ThemePreference::Oscura);
        for height in 1..=2 {
            let lines = super::render_list_in(
                &[item("a", "alpha")],
                ratatui::layout::Rect::new(0, 0, 40, height),
                super::QueueListInteraction {
                    focused: false,
                    selected: 0,
                    show_review_hint: true,
                },
                0,
                None,
                palette,
            );
            assert_eq!(line_text(&lines[0]).trim(), "≡ Queued 1");
            assert!(!lines_text(&lines).contains("↑ to review"));
            assert!(lines.len() <= height as usize);
        }
    }

    #[test]
    fn render_list_tiny_widths_have_no_selection() {
        let palette = queue_palette(ThemePreference::Oscura);
        let queued = [item("a", "alpha")];
        let empty = render_list(&queued, 0, true, 0, 0, None, palette);
        assert_eq!(line_text(&empty[1]), "");
        let one = render_list(&queued, 1, true, 0, 0, None, palette);
        assert_eq!(line_text(&one[1]), " ");
        let two = render_list(&queued, 2, true, 0, 0, None, palette);
        assert_eq!(line_text(&two[1]), "  ");
        for lines in [&one, &two] {
            assert!(lines.iter().all(|line| line
                .spans
                .iter()
                .all(|span| span.style.bg != Some(rgb(palette.selected_bg)))));
            assert!(lines
                .iter()
                .all(|line| { UnicodeWidthStr::width(line_text(line).as_str()) <= 2 }));
        }
    }

    #[test]
    fn queue_leased_row_ignores_mutating_keys() {
        let mut leased = item("a", "alpha");
        leased.leased = true;
        leased.inject = true;
        let queued = [leased, item("b", "beta")];
        let mut state = QueueState {
            selected: 0,
            focused: true,
        };
        assert!(handle_key(&mut state, key(KeyCode::Char('e')), ctx(&queued)).is_none());
        assert!(handle_key(&mut state, key(KeyCode::Char('d')), ctx(&queued)).is_none());
        assert!(handle_key(&mut state, key(KeyCode::Enter), ctx(&queued)).is_none());
        assert!(handle_key(
            &mut state,
            key_mod(KeyCode::Enter, KeyModifiers::CONTROL),
            ctx(&queued)
        )
        .is_none());
        assert!(handle_key(
            &mut state,
            key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
            ctx(&queued)
        )
        .is_none());
    }

    #[test]
    fn e_emits_begin_edit_not_take() {
        let mut state = QueueState {
            selected: 0,
            focused: true,
        };
        let queued = vec![item("a", "alpha"), item("b", "beta")];
        let event = handle_key(&mut state, key(KeyCode::Char('e')), ctx(&queued));
        assert!(matches!(event, Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"));
    }

    #[test]
    fn queue_any_lease_blocks_reorder() {
        let mut leased = item("b", "beta");
        leased.leased = true;
        let queued = [item("a", "alpha"), leased];
        let mut state = QueueState {
            selected: 0,
            focused: true,
        };
        assert!(handle_key(&mut state, key(KeyCode::Char('j')), ctx(&queued)).is_none());
        assert_eq!(state.selected, 0);
        assert!(handle_key(&mut state, key(KeyCode::Char('k')), ctx(&queued)).is_none());
    }

    #[test]
    fn queue_inject_row_ignores_duplicate_steer() {
        let mut inject = item("a", "alpha");
        inject.inject = true;
        let queued = [inject];
        let mut state = QueueState {
            selected: 0,
            focused: true,
        };
        assert!(handle_key(
            &mut state,
            key_mod(KeyCode::Enter, KeyModifiers::CONTROL),
            ctx(&queued)
        )
        .is_none());
        assert!(handle_key(&mut state, key(KeyCode::Enter), ctx(&queued)).is_none());
    }

    #[test]
    fn queue_list_visible_item_count_reserves_header_and_hint() {
        assert_eq!(visible_item_count(5, true, 0), 0);
        assert_eq!(visible_item_count(5, true, 1), 0);
        assert_eq!(visible_item_count(5, true, 2), 0);
        assert_eq!(visible_item_count(5, true, 6), 4);
        assert_eq!(visible_item_count(5, true, 7), 5);
        assert_eq!(visible_item_count(5, false, 7), 3);
        assert_eq!(visible_item_count(1, false, 3), 1);
    }

    #[test]
    fn queue_card_clamp_and_reveal_follow_the_spec() {
        assert_eq!(clamp_queue_scroll(9, 0, 4), 0);
        assert_eq!(clamp_queue_scroll(9, 5, 8), 4);
        assert_eq!(reveal_queue_scroll(4, 2, 0), 4);
        assert_eq!(reveal_queue_scroll(4, 2, 5), 2);
        assert_eq!(reveal_queue_scroll(0, 8, 5), 4);
        assert_eq!(reveal_queue_scroll(2, 3, 5), 2);
    }
}
