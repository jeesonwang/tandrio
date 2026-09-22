use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::tui::card::{plain_selection_row_with_detail, MAX_BODY_ROWS};
use crate::tui::{DIM, FG, SLASH_SEL, WRITING};
use crate::ui::InputEvent;
use shell::QueuedPromptView;

pub(crate) const LIST_TITLE: &str = "Queued follow-up inputs";
pub(crate) const LIST_HINT: &str = "↑ to review";

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueState {
    pub selected: usize,
    pub focused: bool,
}

pub(crate) fn handle_key(
    state: &mut QueueState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if is_ctrl_enter(&key) || is_ctrl_o(&key) {
        return steer_selected(state, ctx);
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
        KeyCode::Enter => unlocked_id(state, ctx).map(InputEvent::QueueSendNow),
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

fn steer_selected(state: &QueueState, ctx: OverlayCtx<'_>) -> Option<InputEvent> {
    let item = selected_item(state, ctx)?;
    if item.leased || item.inject {
        return None;
    }
    Some(InputEvent::QueueSteer(item.prompt_id.clone()))
}

fn row_detail(item: &QueuedPromptView, editing: bool) -> &'static str {
    if editing {
        "editing"
    } else if item.leased {
        "steering"
    } else if item.inject {
        "steer"
    } else {
        ""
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

pub(crate) fn list_height(queued_len: usize, focused: bool) -> u16 {
    if queued_len == 0 {
        return 0;
    }
    let items = (queued_len.min(MAX_BODY_ROWS)) as u16;
    let hint = u16::from(!focused);
    1u16.saturating_add(items).saturating_add(hint)
}

pub(crate) fn render_list(
    queued: &[QueuedPromptView],
    content_w: usize,
    focused: bool,
    selected: usize,
    scroll: usize,
    item_rows: usize,
    editing_id: Option<&str>,
) -> Vec<Line<'static>> {
    if queued.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![Line::from(vec![
        Span::styled("• ", Style::default().fg(rgb(DIM))),
        Span::styled(LIST_TITLE, Style::default().fg(rgb(FG))),
    ])];
    let prefix = "  ↳ ";
    let inner_w = content_w.saturating_sub(UnicodeWidthStr::width(prefix));
    for (idx, item) in queued.iter().enumerate().skip(scroll).take(item_rows) {
        let detail = row_detail(item, editing_id == Some(item.prompt_id.as_str()));
        let body =
            plain_selection_row_with_detail(&item.preview, detail, inner_w, !detail.is_empty());
        let mut spans = vec![Span::styled(prefix, Style::default().fg(rgb(DIM)))];
        for (i, span) in body.spans.into_iter().enumerate() {
            let style = if i == 0 {
                Style::default().fg(rgb(FG)).add_modifier(Modifier::ITALIC)
            } else {
                Style::default().fg(rgb(WRITING))
            };
            spans.push(Span::styled(span.content, style));
        }
        let mut line = Line::from(spans);
        if focused && idx == selected {
            let used = line.width();
            if used < content_w {
                line.push_span(Span::raw(" ".repeat(content_w - used)));
            }
            for span in &mut line.spans {
                span.style = span.style.bg(rgb(SLASH_SEL));
            }
        }
        lines.push(line);
    }
    if !focused {
        lines.push(Line::from(Span::styled(
            format!("    {LIST_HINT}"),
            Style::default().fg(rgb(DIM)),
        )));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{handle_key, list_height, render_list, QueueState};
    use crate::tui::overlays::OverlayCtx;
    use crate::tui::{DIM, FG, SLASH_SEL, WRITING};
    use crate::ui::InputEvent;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Modifier;
    use shell::{QueuedKind, QueuedPromptView};
    use std::path::Path;

    fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
        super::rgb(c)
    }

    fn item(id: &str, preview: &str) -> QueuedPromptView {
        QueuedPromptView {
            prompt_id: id.into(),
            preview: preview.into(),
            text: preview.into(),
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

    #[test]
    fn list_height_counts_header_items_and_unfocused_hint() {
        assert_eq!(list_height(0, false), 0);
        assert_eq!(list_height(1, false), 3);
        assert_eq!(list_height(1, true), 2);
        assert_eq!(list_height(9, false), 10);
        assert_eq!(list_height(9, true), 9);
    }

    #[test]
    fn render_list_unfocused_has_header_arrow_hint_no_selection_bg() {
        let queued = vec![item("a", "alpha"), item("b", "beta")];
        let lines = render_list(&queued, 40, false, 1, 0, 8, None);
        assert_eq!(line_text(&lines[0]), "• Queued follow-up inputs");
        assert!(line_text(&lines[1]).contains("↳"));
        assert!(line_text(&lines[1]).contains("alpha"));
        assert!(line_text(&lines[2]).contains("beta"));
        assert_eq!(line_text(lines.last().unwrap()).trim(), "↑ to review");
        assert!(lines[2]
            .spans
            .iter()
            .all(|s| s.style.bg.is_none() || s.style.bg == Some(ratatui::style::Color::Reset)));
    }

    #[test]
    fn render_list_focused_drops_hint_and_paints_selected_bg() {
        let queued = vec![item("a", "alpha")];
        let lines = render_list(&queued, 40, true, 0, 0, 8, None);
        assert!(lines.iter().all(|l| !line_text(l).contains("↑ to review")));
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.style.bg == Some(rgb(crate::tui::SLASH_SEL))),
            "focused selected row must use SLASH_SEL"
        );
    }

    #[test]
    fn render_list_steer_suffix_is_not_italic() {
        let mut steer = item("s", "please continue");
        steer.inject = true;
        let lines = render_list(&[steer], 40, false, 0, 0, 8, None);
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
        let line = &render_list(&[leased], 40, false, 0, 0, 8, None)[1];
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
        let line = &render_list(&[inject], 40, false, 0, 0, 8, None)[1];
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
        let lines = render_list(&[skill], 40, false, 0, 0, 8, Some("s"));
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
        let lines = render_list(&[item("a", "继续")], 40, false, 0, 0, 8, None);
        let row = &lines[1];
        let prefix = row
            .spans
            .iter()
            .find(|span| span.content.contains('↳'))
            .expect("prefix");
        assert_eq!(prefix.style.fg, Some(rgb(DIM)));
        assert!(!prefix.style.add_modifier.contains(Modifier::ITALIC));
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(FG)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        let hint = lines.last().expect("hint");
        assert_eq!(line_text(hint).trim(), "↑ to review");
        assert_eq!(hint.spans[0].style.fg, Some(rgb(DIM)));
        assert!(!hint.spans[0].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn render_list_steer_suffix_uses_writing() {
        let mut steer = item("s", "继续");
        steer.inject = true;
        let row = &render_list(&[steer], 40, false, 0, 0, 8, None)[1];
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
        assert_eq!(preview.style.fg, Some(rgb(FG)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        let badge = row
            .spans
            .iter()
            .find(|span| span.content.trim() == "steer")
            .expect("steer");
        assert_eq!(badge.style.fg, Some(rgb(WRITING)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn render_list_steering_and_editing_use_writing() {
        let mut leased = item("l", "夏季");
        leased.leased = true;
        leased.inject = true;
        let leased_row = &render_list(&[leased], 40, false, 0, 0, 8, None)[1];
        let steering = leased_row
            .spans
            .iter()
            .find(|span| span.content.trim() == "steering")
            .expect("steering");
        assert_eq!(steering.style.fg, Some(rgb(WRITING)));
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
        let editing_row = &render_list(&[editing], 40, false, 0, 0, 8, Some("e"))[1];
        let badge = editing_row
            .spans
            .iter()
            .find(|span| span.content.trim() == "editing")
            .expect("editing");
        assert_eq!(badge.style.fg, Some(rgb(WRITING)));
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
        let row = &render_list(&[skill], 40, false, 0, 0, 8, None)[1];
        let text = line_text(row);
        assert!(text.contains("/skill review"), "{text}");
        assert!(
            !row.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
        let body: Vec<_> = row
            .spans
            .iter()
            .filter(|span| !span.content.contains('↳'))
            .collect();
        assert_eq!(body.len(), 1, "only the preview body span: {text}");
        assert!(body[0].content.contains("/skill review"));
    }

    #[test]
    fn render_list_focused_selected_keeps_fg_on_slash_sel() {
        let row = &render_list(&[item("a", "继续")], 40, true, 0, 0, 8, None)[1];
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(FG)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(preview.style.bg, Some(rgb(SLASH_SEL)));

        // §4: the SLASH_SEL pass must not rebuild styles. Prefix stays DIM, suffix stays WRITING.
        let mut steer = item("s", "继续");
        steer.inject = true;
        let selected = &render_list(&[steer], 40, true, 0, 0, 8, None)[1];
        let prefix = selected
            .spans
            .iter()
            .find(|span| span.content.contains('↳'))
            .expect("prefix");
        assert_eq!(prefix.style.fg, Some(rgb(DIM)));
        assert!(!prefix.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(prefix.style.bg, Some(rgb(SLASH_SEL)));
        let body = selected
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(body.style.fg, Some(rgb(FG)));
        assert!(body.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(body.style.bg, Some(rgb(SLASH_SEL)));
        let badge = selected
            .spans
            .iter()
            .find(|span| span.content.trim() == "steer")
            .expect("steer");
        assert_eq!(badge.style.fg, Some(rgb(WRITING)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(badge.style.bg, Some(rgb(SLASH_SEL)));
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
        assert!(
            matches!(
                handle_key(&mut state, key(KeyCode::Enter), ctx(&queued)),
                Some(InputEvent::QueueSendNow(ref id)) if id == "a"
            ),
            "unleased inject can still Send now"
        );
    }
}
