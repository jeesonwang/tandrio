use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;
use shell::{QueuedKind, QueuedPromptView};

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
        KeyCode::Char('e' | 'E') => unlocked_id(state, ctx).map(InputEvent::QueueTake),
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

fn row_detail(item: &QueuedPromptView) -> &'static str {
    if item.leased {
        "steering"
    } else if item.inject {
        "steer"
    } else if item.kind == QueuedKind::Skill {
        "skill"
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
    let items = (queued_len.min(8)) as u16;
    let hint = u16::from(!focused);
    1u16.saturating_add(items).saturating_add(hint)
}

pub(crate) fn render(queued: &[QueuedPromptView], content_w: usize) -> Vec<Line<'static>> {
    queued
        .iter()
        .map(|item| {
            let detail = row_detail(item);
            plain_selection_row_with_detail(&item.preview, detail, content_w, !detail.is_empty())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{handle_key, list_height, render, QueueState};
    use crate::tui::overlays::OverlayCtx;
    use crate::ui::InputEvent;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use shell::{QueuedKind, QueuedPromptView};
    use std::path::Path;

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
        assert_eq!(list_height(1, false), 3); // header + 1 item + hint
        assert_eq!(list_height(1, true), 2); // no hint
        assert_eq!(list_height(9, false), 10); // header + 8 items + hint
        assert_eq!(list_height(9, true), 9);
    }

    #[test]
    fn queue_row_leased_badge_is_steering() {
        let mut leased = item("a", "alpha");
        leased.leased = true;
        leased.inject = true;
        leased.kind = QueuedKind::Skill;
        let text = line_text(&render(&[leased], 40)[0]);
        assert!(
            text.contains("steering"),
            "leased rows must badge steering: {text}"
        );
        assert!(!text.contains("skill"), "leased wins over skill: {text}");
    }

    #[test]
    fn queue_row_inject_badge_is_steer_over_skill() {
        let mut inject = item("a", "alpha");
        inject.inject = true;
        inject.kind = QueuedKind::Skill;
        let text = line_text(&render(&[inject], 40)[0]);
        assert!(
            text.contains("steer"),
            "inject rows must badge steer: {text}"
        );
        assert!(!text.contains("skill"), "inject wins over skill: {text}");
        assert!(
            !text.contains("steering"),
            "unleased inject is steer, not steering: {text}"
        );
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
