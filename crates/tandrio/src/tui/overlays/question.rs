use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tools::interaction::{QuestionAnswer, QuestionItem};
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use super::rename::RenameState;
use crate::config::ThemePreference;
use crate::tui::card::{truncate_width, wrap_card_lines};
use crate::tui::input_box::edit_window;
use crate::ui::{InputEvent, QuestionAction};

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

#[derive(Clone, Debug)]
struct QuestionDraft {
    cursor: usize,
    single_choice: Option<usize>,
    multi_checked: Vec<bool>,
    other_editor: RenameState,
    editing_other: bool,
}

impl QuestionDraft {
    fn new(item: &QuestionItem) -> Self {
        Self {
            cursor: 0,
            single_choice: None,
            multi_checked: vec![false; item.options.len()],
            other_editor: RenameState::default(),
            editing_other: false,
        }
    }

    fn is_answered(&self, item: &QuestionItem) -> bool {
        if item.multi_select {
            self.multi_checked.iter().any(|&c| c) || !self.other_editor.buffer.trim().is_empty()
        } else {
            self.single_choice.is_some_and(|idx| {
                idx < item.options.len() || !self.other_editor.buffer.trim().is_empty()
            })
        }
    }

    fn to_answer(&self, item: &QuestionItem) -> QuestionAnswer {
        let other = {
            let trimmed = self.other_editor.buffer.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        if item.multi_select {
            let selected = item
                .options
                .iter()
                .zip(self.multi_checked.iter())
                .filter(|&(_, &checked)| checked)
                .map(|(opt, _)| opt.label.clone())
                .collect();
            QuestionAnswer { selected, other }
        } else {
            let other_idx = item.options.len();
            match self.single_choice {
                Some(idx) if idx < other_idx => QuestionAnswer {
                    selected: vec![item.options[idx].label.clone()],
                    other: None,
                },
                Some(_) => QuestionAnswer {
                    selected: Vec::new(),
                    other,
                },
                None => QuestionAnswer {
                    selected: Vec::new(),
                    other: None,
                },
            }
        }
    }
}

pub(crate) struct QuestionCardState {
    pub(crate) prompt_id: uuid::Uuid,
    pub(crate) questions: Vec<QuestionItem>,
    pub(crate) active_question: usize,
    // One state per prompt. Changing questions invalidates the previous paint.
    presented_at: Option<Instant>,
    unrenderable_since: Option<Instant>,
    drafts: Vec<QuestionDraft>,
    pub(crate) validation_hint: Option<&'static str>,
}

impl QuestionCardState {
    pub(crate) fn new(prompt_id: uuid::Uuid, questions: Vec<QuestionItem>) -> Self {
        let drafts = questions.iter().map(QuestionDraft::new).collect();
        Self {
            prompt_id,
            questions,
            active_question: 0,
            presented_at: None,
            unrenderable_since: None,
            drafts,
            validation_hint: None,
        }
    }

    pub(crate) fn invalidate_presentation(&mut self) {
        self.presented_at = None;
        self.unrenderable_since = None;
    }

    pub(crate) fn note_frame(&mut self, visible: bool) {
        if visible {
            self.presented_at.get_or_insert_with(Instant::now);
            self.unrenderable_since = None;
        } else {
            self.presented_at = None;
            self.unrenderable_since.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn accepts_input(&self, captured_at: Instant) -> bool {
        self.presented_at.is_some_and(|at| captured_at >= at)
    }

    pub(crate) fn accepts_cancel(&self, captured_at: Instant) -> bool {
        self.accepts_input(captured_at)
            || self.unrenderable_since.is_some_and(|at| captured_at >= at)
    }

    pub(crate) fn is_editing_other(&self) -> bool {
        self.drafts
            .get(self.active_question)
            .is_some_and(|d| d.editing_other)
    }

    pub(crate) fn is_multi_select(&self) -> bool {
        self.questions
            .get(self.active_question)
            .is_some_and(|q| q.multi_select)
    }

    pub(crate) fn paste_other(&mut self, text: &str) {
        if let Some(draft) = self.drafts.get_mut(self.active_question) {
            if draft.editing_other {
                draft.other_editor.insert_str(text);
                self.validation_hint = None;
            }
        }
    }

    fn current_other_index(&self) -> usize {
        self.questions
            .get(self.active_question)
            .map_or(0, |q| q.options.len())
    }

    fn switch_question(&mut self, delta: i32) {
        if self.questions.len() <= 1 {
            return;
        }
        let len = self.questions.len() as i32;
        self.active_question = (self.active_question as i32 + delta).rem_euclid(len) as usize;
        self.invalidate_presentation();
        self.validation_hint = None;
    }

    fn move_cursor(&mut self, delta: i32) {
        let other_idx = self.current_other_index();
        let Some(draft) = self.drafts.get_mut(self.active_question) else {
            return;
        };
        let count = (other_idx + 1) as i32;
        draft.cursor = (draft.cursor as i32 + delta).clamp(0, count.saturating_sub(1)) as usize;
    }

    fn try_advance_or_submit(&mut self) -> Option<InputEvent> {
        let n = self.questions.len();
        if n == 0 {
            return None;
        }
        for offset in 1..n {
            let idx = (self.active_question + offset) % n;
            if !self.drafts[idx].is_answered(&self.questions[idx]) {
                self.active_question = idx;
                self.invalidate_presentation();
                self.validation_hint = None;
                return None;
            }
        }
        if !self.drafts[self.active_question].is_answered(&self.questions[self.active_question]) {
            self.validation_hint = Some("Answer all questions before submitting");
            return None;
        }
        let answers: Vec<_> = self
            .questions
            .iter()
            .zip(self.drafts.iter())
            .map(|(q, d)| d.to_answer(q))
            .collect();
        if let Err(message) =
            tools::implementations::ask_user::encode_question_answers(&self.questions, &answers)
        {
            if let Some(index) = answers
                .iter()
                .enumerate()
                .filter_map(|(i, a)| a.other.as_ref().map(|s| (i, s.len())))
                .max_by_key(|(_, len)| *len)
                .map(|(i, _)| i)
            {
                if index != self.active_question {
                    self.active_question = index;
                    self.invalidate_presentation();
                }
                self.drafts[index].cursor = self.questions[index].options.len();
                self.drafts[index].editing_other = true;
            }
            self.validation_hint = Some(message);
            return None;
        }
        Some(InputEvent::QuestionAction {
            prompt_id: self.prompt_id,
            action: QuestionAction::Submit(answers),
        })
    }

    fn handle_editing_other_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        let other_idx = self.current_other_index();
        let is_multi = self.is_multi_select();
        match key.code {
            KeyCode::Esc => {
                if let Some(draft) = self.drafts.get_mut(self.active_question) {
                    draft.editing_other = false;
                }
                None
            }
            KeyCode::Up => {
                if let Some(draft) = self.drafts.get_mut(self.active_question) {
                    draft.editing_other = false;
                }
                self.move_cursor(-1);
                None
            }
            KeyCode::Down => {
                if let Some(draft) = self.drafts.get_mut(self.active_question) {
                    draft.editing_other = false;
                }
                None
            }
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let draft = self.drafts.get_mut(self.active_question)?;
                let trimmed_empty = draft.other_editor.buffer.trim().is_empty();
                if is_multi {
                    draft.editing_other = false;
                    if trimmed_empty && !draft.multi_checked.iter().any(|&c| c) {
                        self.validation_hint = Some("Select at least one option or type Other");
                        return None;
                    }
                    self.try_advance_or_submit()
                } else {
                    if trimmed_empty {
                        self.validation_hint =
                            Some("Type an answer or press Esc to pick an option");
                        return None;
                    }
                    draft.single_choice = Some(other_idx);
                    draft.editing_other = false;
                    self.try_advance_or_submit()
                }
            }
            _ => {
                if overlay_blocks_modified_char(&key) {
                    return None;
                }
                let draft = self.drafts.get_mut(self.active_question)?;
                match key.code {
                    KeyCode::Backspace => draft.other_editor.backspace(),
                    KeyCode::Delete => draft.other_editor.delete(),
                    KeyCode::Left => draft.other_editor.move_left(),
                    KeyCode::Right => draft.other_editor.move_right(),
                    KeyCode::Home => draft.other_editor.move_home(),
                    KeyCode::End => draft.other_editor.move_end(),
                    KeyCode::Char(c) if !c.is_control() => draft.other_editor.insert_char(c),
                    _ => {}
                }
                None
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        self.validation_hint = None;
        if self.is_editing_other() {
            return self.handle_editing_other_key(key);
        }
        let other_idx = self.current_other_index();
        let is_multi = self.is_multi_select();
        let has_plain_char_mods = !key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        );

        match key.code {
            KeyCode::Esc => Some(InputEvent::QuestionAction {
                prompt_id: self.prompt_id,
                action: QuestionAction::Cancel,
            }),
            KeyCode::Up | KeyCode::Char('k' | 'K') if has_plain_char_mods => {
                self.move_cursor(-1);
                None
            }
            KeyCode::Down | KeyCode::Char('j' | 'J') if has_plain_char_mods => {
                self.move_cursor(1);
                None
            }
            KeyCode::Left | KeyCode::BackTab => {
                self.switch_question(-1);
                None
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.switch_question(-1);
                None
            }
            KeyCode::Right | KeyCode::Tab => {
                self.switch_question(1);
                None
            }
            KeyCode::Char(d @ '1'..='5') if has_plain_char_mods => {
                let idx = (d as usize) - ('1' as usize);
                if idx > other_idx {
                    return None;
                }
                let draft = self.drafts.get_mut(self.active_question)?;
                draft.cursor = idx;
                if idx == other_idx {
                    draft.editing_other = true;
                    return None;
                }
                if is_multi {
                    draft.multi_checked[idx] = !draft.multi_checked[idx];
                    None
                } else {
                    draft.single_choice = Some(idx);
                    self.try_advance_or_submit()
                }
            }
            KeyCode::Char(' ') if is_multi && has_plain_char_mods => {
                let draft = self.drafts.get_mut(self.active_question)?;
                if draft.cursor == other_idx {
                    draft.editing_other = true;
                } else if let Some(slot) = draft.multi_checked.get_mut(draft.cursor) {
                    *slot = !*slot;
                }
                None
            }
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let draft = self.drafts.get_mut(self.active_question)?;
                let cursor = draft.cursor;
                if cursor == other_idx {
                    let other_empty = draft.other_editor.buffer.trim().is_empty();
                    let any_checked = is_multi && draft.multi_checked.iter().any(|&c| c);
                    if other_empty && !any_checked {
                        draft.editing_other = true;
                        return None;
                    }
                    if !is_multi {
                        if other_empty {
                            draft.editing_other = true;
                            return None;
                        }
                        draft.single_choice = Some(other_idx);
                    }
                    return self.try_advance_or_submit();
                }
                if is_multi {
                    if draft.multi_checked.iter().any(|&c| c)
                        || !draft.other_editor.buffer.trim().is_empty()
                    {
                        self.try_advance_or_submit()
                    } else {
                        self.validation_hint = Some("Space to toggle options, or choose Other");
                        None
                    }
                } else {
                    draft.single_choice = Some(cursor);
                    self.try_advance_or_submit()
                }
            }
            _ => None,
        }
    }

    pub(crate) fn title(&self) -> String {
        let Some(item) = self.questions.get(self.active_question) else {
            return "Question".into();
        };
        if self.questions.len() > 1 {
            format!(
                "Question {}/{} · {}",
                self.active_question + 1,
                self.questions.len(),
                item.header
            )
        } else {
            format!("Question · {}", item.header)
        }
    }

    pub(crate) fn header_lines(&self, width: usize) -> Vec<String> {
        self.header_lines_capped(width, usize::MAX).0
    }

    pub(crate) fn header_lines_capped(
        &self,
        width: usize,
        max_header_rows: usize,
    ) -> (Vec<String>, bool) {
        let Some(item) = self.questions.get(self.active_question) else {
            return (Vec::new(), false);
        };
        let mut tab_line = None;
        if self.questions.len() > 1 {
            let tabs = self
                .questions
                .iter()
                .enumerate()
                .map(|(i, q)| {
                    let check = if self.drafts[i].is_answered(q) {
                        "✓"
                    } else {
                        "·"
                    };
                    if i == self.active_question {
                        format!("[{}{}]", check, q.header)
                    } else {
                        format!(" {}{} ", check, q.header)
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            tab_line = Some(truncate_width(&tabs, width.max(1)));
        }
        let wrapped_q = wrap_card_lines(&item.question, width.max(1));
        let total = usize::from(tab_line.is_some()) + wrapped_q.len();
        if total <= max_header_rows {
            let mut lines = Vec::with_capacity(total);
            if let Some(tab) = tab_line {
                lines.push(tab);
            }
            lines.extend(wrapped_q);
            (lines, false)
        } else {
            let mut lines = Vec::new();
            if let Some(tab) = tab_line.filter(|_| max_header_rows >= 1) {
                lines.push(tab);
            }
            (lines, true)
        }
    }

    pub(crate) fn render_body(
        &self,
        theme: ThemePreference,
        width: usize,
    ) -> (Vec<Line<'static>>, usize, Option<(usize, u16)>) {
        self.render_body_with_question(theme, width, false)
    }

    pub(crate) fn render_body_with_question(
        &self,
        theme: ThemePreference,
        width: usize,
        include_question: bool,
    ) -> (Vec<Line<'static>>, usize, Option<(usize, u16)>) {
        let Some(item) = self.questions.get(self.active_question) else {
            return (Vec::new(), 0, None);
        };
        let Some(draft) = self.drafts.get(self.active_question) else {
            return (Vec::new(), 0, None);
        };
        let colors = theme.colors();
        let width = width.max(1);
        let mut lines = Vec::new();
        if include_question {
            let q_style = Style::default()
                .fg(rgb(colors.fg))
                .add_modifier(Modifier::BOLD);
            for q_line in wrap_card_lines(&item.question, width) {
                lines.push(Line::from(Span::styled(q_line, q_style)));
            }
        }
        let mut focused_row = 0usize;
        let mut cursor_pos = None;
        let other_idx = item.options.len();

        for (idx, opt) in item.options.iter().enumerate() {
            let is_cursor = draft.cursor == idx && !draft.editing_other;
            if draft.cursor == idx {
                focused_row = lines.len();
            }
            let checked = if item.multi_select {
                draft.multi_checked.get(idx).copied().unwrap_or(false)
            } else {
                draft.single_choice == Some(idx)
            };
            let marker = if item.multi_select {
                if checked {
                    "[✓] "
                } else {
                    "[ ] "
                }
            } else if checked {
                "(●) "
            } else {
                "(○) "
            };
            let num = format!("{}. ", idx + 1);
            let row_bg = if is_cursor {
                rgb(colors.slash_sel)
            } else {
                Color::Reset
            };
            let prefix_w = UnicodeWidthStr::width(marker) + UnicodeWidthStr::width(num.as_str());
            let label = truncate_width(&opt.label, width.saturating_sub(prefix_w).max(1));
            let used = prefix_w + UnicodeWidthStr::width(label.as_str());
            let pad = " ".repeat(width.saturating_sub(used));
            let mut label_style = Style::default().fg(rgb(colors.fg)).bg(row_bg);
            if is_cursor || checked {
                label_style = label_style.add_modifier(Modifier::BOLD);
            }
            lines.push(Line::from(vec![
                Span::styled(
                    marker,
                    Style::default()
                        .fg(rgb(if checked {
                            colors.accent_success
                        } else {
                            colors.dim
                        }))
                        .bg(row_bg),
                ),
                Span::styled(
                    num,
                    Style::default().fg(rgb(colors.accent_primary)).bg(row_bg),
                ),
                Span::styled(format!("{label}{pad}"), label_style),
            ]));
            let desc_indent = " ".repeat(prefix_w.min(width.saturating_sub(2)));
            let desc_w = width.saturating_sub(desc_indent.len()).max(1);
            for desc_line in wrap_card_lines(&opt.description, desc_w) {
                lines.push(Line::from(Span::styled(
                    format!("{desc_indent}{desc_line}"),
                    Style::default().fg(rgb(colors.dim)),
                )));
            }
        }

        // Automatic "Other" option
        let is_other_cursor = draft.cursor == other_idx && !draft.editing_other;
        if draft.cursor == other_idx {
            focused_row = lines.len();
        }
        let other_selected = if item.multi_select {
            !draft.other_editor.buffer.trim().is_empty()
        } else {
            draft.single_choice == Some(other_idx)
        };
        let marker = if item.multi_select {
            if other_selected {
                "[✓] "
            } else {
                "[ ] "
            }
        } else if other_selected {
            "(●) "
        } else {
            "(○) "
        };
        let num = format!("{}. ", other_idx + 1);
        let row_bg = if is_other_cursor {
            rgb(colors.slash_sel)
        } else {
            Color::Reset
        };
        let prefix_w = UnicodeWidthStr::width(marker) + UnicodeWidthStr::width(num.as_str());
        let other_label = truncate_width(
            "Other (type custom answer)",
            width.saturating_sub(prefix_w).max(1),
        );
        let used = prefix_w + UnicodeWidthStr::width(other_label.as_str());
        let pad = " ".repeat(width.saturating_sub(used));
        let mut other_style = Style::default().fg(rgb(colors.fg)).bg(row_bg);
        if is_other_cursor || other_selected {
            other_style = other_style.add_modifier(Modifier::BOLD);
        }
        lines.push(Line::from(vec![
            Span::styled(
                marker,
                Style::default()
                    .fg(rgb(if other_selected {
                        colors.accent_success
                    } else {
                        colors.dim
                    }))
                    .bg(row_bg),
            ),
            Span::styled(
                num,
                Style::default().fg(rgb(colors.accent_primary)).bg(row_bg),
            ),
            Span::styled(format!("{other_label}{pad}"), other_style),
        ]));

        if draft.editing_other || !draft.other_editor.buffer.is_empty() || is_other_cursor {
            let input_prefix = "    > ";
            let input_prefix_w = input_prefix.len();
            let budget = width.saturating_sub(input_prefix_w).max(1);
            let (shown, col) = edit_window(
                &draft.other_editor.buffer,
                draft.other_editor.cursor,
                budget,
            );
            let shown_w = UnicodeWidthStr::width(shown.as_str());
            let pad = " ".repeat(budget.saturating_sub(shown_w));
            let row_idx = lines.len();
            if draft.editing_other {
                focused_row = row_idx;
                cursor_pos = Some((row_idx, input_prefix_w.saturating_add(col) as u16));
                lines.push(Line::from(vec![
                    Span::styled(
                        input_prefix,
                        Style::default()
                            .fg(rgb(colors.accent_primary))
                            .bg(rgb(colors.user_bg))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{shown}{pad}"),
                        Style::default().fg(rgb(colors.fg)).bg(rgb(colors.user_bg)),
                    ),
                ]));
            } else {
                let text = if draft.other_editor.buffer.is_empty() {
                    "Enter to type custom answer"
                } else {
                    shown.as_str()
                };
                lines.push(Line::from(vec![
                    Span::styled(input_prefix, Style::default().fg(rgb(colors.dim))),
                    Span::styled(
                        truncate_width(text, budget),
                        Style::default().fg(rgb(if draft.other_editor.buffer.is_empty() {
                            colors.dim
                        } else {
                            colors.fg
                        })),
                    ),
                ]));
            }
        }

        (lines, focused_row, cursor_pos)
    }

    pub(crate) fn footer_line(&self, theme: ThemePreference, width: usize) -> Line<'static> {
        let colors = theme.colors();
        let width = width.max(1);
        if let Some(hint) = self.validation_hint {
            return Line::from(Span::styled(
                truncate_width(hint, width),
                Style::default().fg(rgb(colors.accent_error)),
            ));
        }
        let hint = if self.is_editing_other() {
            "Type answer · Enter confirm · Esc back"
        } else if self.is_multi_select() {
            if self.questions.len() > 1 {
                "↑/↓ move · Space toggle · ←/→ tab · Enter next/submit · Esc cancel"
            } else {
                "↑/↓ move · Space toggle · Enter submit · Esc cancel"
            }
        } else if self.questions.len() > 1 {
            "↑/↓ select · 1-5 pick · ←/→ tab · Enter choose · Esc cancel"
        } else {
            "↑/↓ select · 1-5 pick · Enter choose · Esc cancel"
        };
        Line::from(Span::styled(
            truncate_width(hint, width),
            Style::default().fg(rgb(colors.dim)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use tools::interaction::QuestionOption;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn option(label: &str, desc: &str) -> QuestionOption {
        QuestionOption {
            label: label.into(),
            description: desc.into(),
        }
    }

    fn item(header: &str, question: &str, multi: bool) -> QuestionItem {
        QuestionItem {
            question: question.into(),
            header: header.into(),
            options: vec![
                option("Alpha", "First option"),
                option("Beta", "Second option"),
            ],
            multi_select: multi,
        }
    }

    #[test]
    fn single_select_picks_option_via_digit_or_enter() {
        let pid = uuid::Uuid::now_v7();
        let mut state = QuestionCardState::new(pid, vec![item("Env", "Target env?", false)]);
        assert_eq!(state.handle_key(key(KeyCode::Down)), None);
        let ev = state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            ev,
            Some(InputEvent::QuestionAction {
                prompt_id: pid,
                action: QuestionAction::Submit(vec![QuestionAnswer {
                    selected: vec!["Beta".into()],
                    other: None,
                }]),
            })
        );

        let mut digit_state = QuestionCardState::new(pid, vec![item("Env", "Target env?", false)]);
        let ev2 = digit_state.handle_key(key(KeyCode::Char('1')));
        assert_eq!(
            ev2,
            Some(InputEvent::QuestionAction {
                prompt_id: pid,
                action: QuestionAction::Submit(vec![QuestionAnswer {
                    selected: vec!["Alpha".into()],
                    other: None,
                }]),
            })
        );
    }

    #[test]
    fn multi_select_toggles_multiple_and_validates_non_empty() {
        let pid = uuid::Uuid::now_v7();
        let mut state = QuestionCardState::new(pid, vec![item("Features", "Enable?", true)]);
        assert_eq!(state.handle_key(key(KeyCode::Enter)), None);
        assert!(state.validation_hint.is_some());

        assert_eq!(state.handle_key(key(KeyCode::Char(' '))), None);
        assert_eq!(state.handle_key(key(KeyCode::Down)), None);
        assert_eq!(state.handle_key(key(KeyCode::Char(' '))), None);
        let ev = state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            ev,
            Some(InputEvent::QuestionAction {
                prompt_id: pid,
                action: QuestionAction::Submit(vec![QuestionAnswer {
                    selected: vec!["Alpha".into(), "Beta".into()],
                    other: None,
                }]),
            })
        );
    }

    #[test]
    fn automatic_other_allows_free_text_and_esc_returns_or_cancels() {
        let pid = uuid::Uuid::now_v7();
        let mut state = QuestionCardState::new(pid, vec![item("DB", "Which database?", false)]);
        // 3rd choice is automatic "Other"
        assert_eq!(state.handle_key(key(KeyCode::Char('3'))), None);
        assert!(state.is_editing_other());
        // Blank Enter shows hint instead of submitting
        assert_eq!(state.handle_key(key(KeyCode::Enter)), None);
        assert!(state.validation_hint.is_some());
        for ch in "DuckDB".chars() {
            assert_eq!(state.handle_key(key(KeyCode::Char(ch))), None);
        }
        assert_eq!(state.handle_key(key(KeyCode::Backspace)), None);
        assert_eq!(state.handle_key(key(KeyCode::Char('B'))), None);
        // Esc exits editing_other without cancelling card
        assert_eq!(state.handle_key(key(KeyCode::Esc)), None);
        assert!(!state.is_editing_other());
        // Enter on Other submits typed text
        let ev = state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            ev,
            Some(InputEvent::QuestionAction {
                prompt_id: pid,
                action: QuestionAction::Submit(vec![QuestionAnswer {
                    selected: Vec::new(),
                    other: Some("DuckDB".into()),
                }]),
            })
        );

        let mut cancel_state =
            QuestionCardState::new(pid, vec![item("DB", "Which database?", false)]);
        assert_eq!(
            cancel_state.handle_key(key(KeyCode::Esc)),
            Some(InputEvent::QuestionAction {
                prompt_id: pid,
                action: QuestionAction::Cancel,
            })
        );
    }

    #[test]
    fn clearing_an_earlier_other_answer_returns_to_that_question() {
        let mut state = QuestionCardState::new(
            uuid::Uuid::now_v7(),
            vec![
                item("First", "First?", false),
                item("Second", "Second?", false),
            ],
        );
        for code in [
            KeyCode::Char('3'),
            KeyCode::Char('x'),
            KeyCode::Enter,
            KeyCode::Left,
            KeyCode::Char('3'),
            KeyCode::Backspace,
            KeyCode::Esc,
            KeyCode::Right,
            KeyCode::Char('2'),
        ] {
            assert!(state.handle_key(key(code)).is_none());
        }
        assert_eq!(state.active_question, 0);
        assert!(matches!(
            state.handle_key(key(KeyCode::Char('1'))),
            Some(InputEvent::QuestionAction {
                action: QuestionAction::Submit(_),
                ..
            })
        ));
    }

    #[test]
    fn oversized_answer_keeps_the_draft_for_correction() {
        let mut state =
            QuestionCardState::new(uuid::Uuid::now_v7(), vec![item("Notes", "Notes?", false)]);
        state.handle_key(key(KeyCode::Char('3')));
        let text = "界".repeat(7_000);
        state.paste_other(&text);
        assert!(state.handle_key(key(KeyCode::Enter)).is_none());
        assert!(state.validation_hint.is_some());
        assert_eq!(state.drafts[0].other_editor.buffer, text);
        assert!(state.is_editing_other());
        state.drafts[0].other_editor = RenameState::default();
        state.paste_other("short");
        assert!(matches!(
            state.handle_key(key(KeyCode::Enter)),
            Some(InputEvent::QuestionAction {
                action: QuestionAction::Submit(_),
                ..
            })
        ));
    }

    #[test]
    fn multi_question_navigation_jumps_to_unanswered_and_submits_all() {
        let pid = uuid::Uuid::now_v7();
        let mut state = QuestionCardState::new(
            pid,
            vec![
                item("Q1", "First question?", false),
                item("Q2", "Second question?", true),
            ],
        );
        // Answer Q1 -> auto-advances to Q2
        assert_eq!(state.handle_key(key(KeyCode::Char('1'))), None);
        assert_eq!(state.active_question, 1);
        // Tab wraps back to Q1 and back to Q2
        assert_eq!(state.handle_key(key(KeyCode::Tab)), None);
        assert_eq!(state.active_question, 0);
        assert_eq!(state.handle_key(key(KeyCode::Right)), None);
        assert_eq!(state.active_question, 1);
        // Answer Q2 with Other text + Beta
        assert_eq!(state.handle_key(key(KeyCode::Char('2'))), None);
        assert_eq!(state.handle_key(key(KeyCode::Char('3'))), None);
        state.paste_other("CustomNote");
        let ev = state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            ev,
            Some(InputEvent::QuestionAction {
                prompt_id: pid,
                action: QuestionAction::Submit(vec![
                    QuestionAnswer {
                        selected: vec!["Alpha".into()],
                        other: None,
                    },
                    QuestionAnswer {
                        selected: vec!["Beta".into()],
                        other: Some("CustomNote".into()),
                    },
                ]),
            })
        );
    }

    #[test]
    fn render_body_shows_options_descriptions_and_other_cursor() {
        let pid = uuid::Uuid::now_v7();
        let mut state = QuestionCardState::new(pid, vec![item("DB", "Which database?", false)]);
        let _ = state.handle_key(key(KeyCode::Char('3')));
        let (lines, _focused, cursor) = state.render_body(ThemePreference::Oscura, 50);
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let joined = rendered.join("\n");
        assert!(joined.contains("Alpha"), "{joined}");
        assert!(joined.contains("First option"), "{joined}");
        assert!(joined.contains("Other"), "{joined}");
        assert!(cursor.is_some());
    }
}
