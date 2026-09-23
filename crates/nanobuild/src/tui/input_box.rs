use std::collections::VecDeque;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::text_element::{
    element_on_cursor, expand_range_to_elements, shift_elements_delete, shift_elements_insert,
    snap_cursor_left, snap_cursor_right, InputElement, InputElementKind,
};
use super::{
    is_slash_prefix, slash_commands, slash_completed_command_range, slash_matches_with,
    SkillSlashEntry, SlashEntryView,
};
use crate::input::split_continuation;

const HISTORY_CAP: usize = 256;
const UNDO_CAP: usize = 100;

#[derive(Clone)]
struct UndoEntry {
    buffer: String,
    cursor: usize,
    pending_cont: Option<String>,
    elements: Vec<InputElement>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MutationKind {
    Insert,
    Delete,
    Kill,
    Replace,
}

#[derive(Default)]
struct UndoState {
    stack: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    last_kind: Option<MutationKind>,
    last_cursor: usize,
    last_insert_ws: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordStyle {
    Small,
    WhitespaceDelimited,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Whitespace,
    Word,
    Punctuation,
}

fn word_class(ch: char, style: WordStyle) -> WordClass {
    if ch.is_whitespace() {
        WordClass::Whitespace
    } else if style == WordStyle::WhitespaceDelimited || ch.is_alphanumeric() || ch == '_' {
        WordClass::Word
    } else {
        WordClass::Punctuation
    }
}

fn prev_char(text: &str, cursor: usize) -> Option<char> {
    text[..cursor].chars().next_back()
}

fn next_char(text: &str, cursor: usize) -> Option<char> {
    text[cursor..].chars().next()
}

#[derive(Default)]
pub struct InputBox {
    buffer: String,
    cursor: usize,
    history: VecDeque<String>,
    hist_idx: Option<usize>,
    slash_idx: usize,
    pending_cont: Option<String>,
    slash_dismissed: bool,
    mention_idx: usize,
    mention_dismissed: bool,
    elements: Vec<InputElement>,
    hist_draft: Option<String>,
    preferred_col: Option<usize>,
    undo: UndoState,
    skill_slash: Vec<SkillSlashEntry>,
    #[cfg(test)]
    edit_refreshes: usize,
}

impl InputBox {
    pub fn insert(&mut self, ch: char) {
        if self.undo.last_kind == Some(MutationKind::Insert)
            && self.undo.last_insert_ws != ch.is_whitespace()
        {
            self.undo.last_kind = None;
        }
        self.pre_mutate(MutationKind::Insert);
        let at = self.cursor;
        let n = ch.len_utf8();
        let ch_str = ch.to_string();
        if let Some(idx) = self.file_ref_grows_with_insert(at, &ch_str) {
            self.buffer.insert(at, ch);
            // Shift later chips first while this one still has end == at, so T1's
            // helper does not grow it; then extend the current FileRef.
            shift_elements_insert(&mut self.elements, at, n);
            self.elements[idx].end += n;
        } else {
            self.buffer.insert(at, ch);
            shift_elements_insert(&mut self.elements, at, n);
        }
        self.cursor += n;
        self.undo.last_insert_ws = ch.is_whitespace();
        self.post_mutate();
    }

    pub fn insert_str(&mut self, s: &str) {
        let filtered: String = s
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        if let Some(first) = filtered.chars().next() {
            if self.undo.last_kind == Some(MutationKind::Insert)
                && self.undo.last_insert_ws != first.is_whitespace()
            {
                self.undo.last_kind = None;
            }
        }
        self.pre_mutate(MutationKind::Insert);
        let at = self.cursor;
        let n = filtered.len();
        if let Some(idx) = self.file_ref_grows_with_insert(at, &filtered) {
            self.buffer.insert_str(at, &filtered);
            // Shift later chips first while this one still has end == at, so T1's
            // helper does not grow it; then extend the current FileRef.
            shift_elements_insert(&mut self.elements, at, n);
            self.elements[idx].end += n;
        } else {
            self.buffer.insert_str(at, &filtered);
            shift_elements_insert(&mut self.elements, at, n);
        }
        self.cursor += n;
        if let Some(last) = filtered.chars().last() {
            self.undo.last_insert_ws = last.is_whitespace();
        }
        self.post_mutate();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            self.edit_live();
            return;
        }
        if let Some((start, end)) = self.element_range_for_delete(false) {
            self.pre_mutate(MutationKind::Delete);
            self.buffer.replace_range(start..end, "");
            shift_elements_delete(&mut self.elements, start, end);
            self.cursor = start;
            self.post_mutate();
            return;
        }
        self.pre_mutate(MutationKind::Delete);
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        let start = self.cursor - prev;
        self.buffer.replace_range(start..self.cursor, "");
        shift_elements_delete(&mut self.elements, start, self.cursor);
        self.cursor = start;
        self.post_mutate();
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.buffer.len() {
            self.edit_live();
            return;
        }
        if let Some((start, end)) = self.element_range_for_delete(true) {
            self.pre_mutate(MutationKind::Delete);
            self.buffer.replace_range(start..end, "");
            shift_elements_delete(&mut self.elements, start, end);
            self.cursor = start;
            self.post_mutate();
            return;
        }
        self.pre_mutate(MutationKind::Delete);
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        let end = self.cursor + next;
        self.buffer.replace_range(self.cursor..end, "");
        shift_elements_delete(&mut self.elements, self.cursor, end);
        self.post_mutate();
    }

    fn eject_if_strictly_inside(&mut self, to_start: bool) {
        let Some(e) = self
            .elements
            .iter()
            .find(|e| self.cursor > e.start && self.cursor < e.end)
        else {
            return;
        };
        self.cursor = if to_start { e.start } else { e.end };
    }

    pub fn move_left(&mut self) {
        self.preferred_col = None;
        if self.cursor == 0 {
            return;
        }
        let snapped = snap_cursor_left(&self.elements, self.cursor);
        if snapped != self.cursor {
            self.cursor = snapped;
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        self.cursor -= prev;
        self.eject_if_strictly_inside(true);
    }

    pub fn move_right(&mut self) {
        self.preferred_col = None;
        if self.cursor >= self.buffer.len() {
            return;
        }
        let snapped = snap_cursor_right(&self.elements, self.cursor);
        if snapped != self.cursor {
            self.cursor = snapped;
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.cursor += next;
        self.eject_if_strictly_inside(false);
    }

    pub fn delete_word_backward(&mut self, style: WordStyle) {
        let start = self.word_boundary_left(style);
        if start == self.cursor {
            return;
        }
        let (start, end) = expand_range_to_elements(&self.elements, start, self.cursor);
        self.pre_mutate(MutationKind::Kill);
        self.buffer.replace_range(start..end, "");
        shift_elements_delete(&mut self.elements, start, end);
        self.cursor = start;
        self.post_mutate();
    }

    pub fn delete_word_forward(&mut self, style: WordStyle) {
        let end = self.word_boundary_right(style);
        if end == self.cursor {
            return;
        }
        let (start, end) = expand_range_to_elements(&self.elements, self.cursor, end);
        self.pre_mutate(MutationKind::Kill);
        self.buffer.replace_range(start..end, "");
        shift_elements_delete(&mut self.elements, start, end);
        self.cursor = start;
        self.post_mutate();
    }

    pub fn move_word_left(&mut self, style: WordStyle) {
        self.preferred_col = None;
        self.cursor = self.word_boundary_left(style);
        self.eject_if_strictly_inside(true);
    }

    pub fn move_word_right(&mut self, style: WordStyle) {
        self.preferred_col = None;
        self.cursor = self.word_boundary_right(style);
        self.eject_if_strictly_inside(false);
    }

    pub fn kill_to_line_start(&mut self) {
        let line_start = self.buffer[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let start = if self.cursor > line_start {
            line_start
        } else if self.cursor > 0 {
            self.cursor - 1
        } else {
            return;
        };
        let (start, end) = expand_range_to_elements(&self.elements, start, self.cursor);
        self.pre_mutate(MutationKind::Kill);
        self.buffer.replace_range(start..end, "");
        shift_elements_delete(&mut self.elements, start, end);
        self.cursor = start;
        self.post_mutate();
    }

    pub fn kill_to_line_end(&mut self) {
        let line_end = self.buffer[self.cursor..]
            .find('\n')
            .map_or(self.buffer.len(), |index| self.cursor + index);
        let end = if self.cursor < line_end {
            line_end
        } else if self.cursor < self.buffer.len() {
            self.cursor + 1
        } else {
            return;
        };
        let (start, end) = expand_range_to_elements(&self.elements, self.cursor, end);
        self.pre_mutate(MutationKind::Kill);
        self.buffer.replace_range(start..end, "");
        shift_elements_delete(&mut self.elements, start, end);
        self.cursor = start;
        self.post_mutate();
    }

    fn word_boundary_left(&self, style: WordStyle) -> usize {
        let mut index = self.cursor;
        while let Some(ch) = prev_char(&self.buffer, index) {
            if word_class(ch, style) != WordClass::Whitespace {
                break;
            }
            index -= ch.len_utf8();
        }
        let class = prev_char(&self.buffer, index).map(|ch| word_class(ch, style));
        let Some(class) = class else {
            return index;
        };
        if class == WordClass::Whitespace {
            return index;
        }
        while let Some(ch) = prev_char(&self.buffer, index) {
            if word_class(ch, style) != class {
                break;
            }
            index -= ch.len_utf8();
        }
        index
    }

    fn word_boundary_right(&self, style: WordStyle) -> usize {
        let mut index = self.cursor;
        while let Some(ch) = next_char(&self.buffer, index) {
            if word_class(ch, style) != WordClass::Whitespace {
                break;
            }
            index += ch.len_utf8();
        }
        let class = next_char(&self.buffer, index).map(|ch| word_class(ch, style));
        let Some(class) = class else {
            return index;
        };
        if class == WordClass::Whitespace {
            return index;
        }
        while let Some(ch) = next_char(&self.buffer, index) {
            if word_class(ch, style) != class {
                break;
            }
            index += ch.len_utf8();
        }
        index
    }

    pub fn move_home(&mut self) {
        self.preferred_col = None;
        self.cursor = self.buffer[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        self.eject_if_strictly_inside(true);
    }

    pub fn move_end(&mut self) {
        self.preferred_col = None;
        self.cursor = self.buffer[self.cursor..]
            .find('\n')
            .map_or(self.buffer.len(), |index| self.cursor + index);
        self.eject_if_strictly_inside(false);
    }

    /// Move by displayed rows; false means history navigation is appropriate.
    pub(crate) fn move_visual_vertical(&mut self, delta: i32, width: usize) -> bool {
        let stops = input_cursor_stops(&self.buffer, width);
        let (_, row, col) = stops
            .iter()
            .rev()
            .find(|(byte, _, _)| *byte <= self.cursor)
            .copied()
            .unwrap_or((0, 0, 0));
        let last = stops.last().map(|s| s.1).unwrap_or(0);
        let target = (row as i32 + delta).clamp(0, last as i32) as usize;
        if target == row {
            return false;
        }
        let col = *self.preferred_col.get_or_insert(col);
        self.cursor = stops
            .iter()
            .filter(|(_, r, _)| *r == target)
            .min_by_key(|(_, _, c)| c.abs_diff(col))
            .map(|s| s.0)
            .unwrap_or(self.cursor);
        self.eject_if_strictly_inside(delta < 0);
        true
    }

    pub fn tab_complete(&mut self) {
        let Some(entry) = self.selected_slash() else {
            return;
        };
        self.pre_mutate(MutationKind::Replace);
        self.buffer = format!("{} ", entry.command.trim_end());
        self.elements.clear();
        self.cursor = self.buffer.len();
        self.slash_idx = 0;
        self.slash_dismissed = false;
        self.undo.last_cursor = self.cursor;
    }

    pub fn move_slash(&mut self, delta: i32) {
        if !self.overlay_open() {
            return;
        }
        let n = self.slash_hits().len() as i32;
        if n == 0 {
            return;
        }
        self.slash_idx = (self.slash_idx as i32 + delta).clamp(0, n - 1) as usize;
    }

    pub fn select_slash(&mut self, index: usize) {
        if !self.overlay_open() {
            return;
        }
        let n = self.slash_hits().len();
        if n == 0 {
            return;
        }
        self.slash_idx = index.min(n - 1);
    }

    pub fn history(&mut self, delta: i32) {
        if self.overlay_open() || self.mention_open() || self.history.is_empty() || delta == 0 {
            return;
        }
        let len = self.history.len();
        match self.hist_idx {
            None => {
                if delta > 0 {
                    return;
                }
                self.push_history_checkpoint();
                self.hist_draft = Some(self.buffer.clone());
                let back = (-delta) as usize;
                self.hist_idx = Some(len.saturating_sub(back).min(len - 1));
            }
            Some(idx) => {
                let next = idx as i32 + delta;
                if next >= len as i32 {
                    self.push_history_checkpoint();
                    self.hist_idx = None;
                    self.buffer = self.hist_draft.take().unwrap_or_default();
                    self.elements.clear();
                    self.cursor = self.buffer.len();
                    self.slash_dismissed = true;
                    self.mention_dismissed = true;
                    self.undo.last_cursor = self.cursor;
                    return;
                }
                if idx == 0 && delta < 0 {
                    return;
                }
                self.push_history_checkpoint();
                self.hist_idx = Some(next.max(0) as usize);
            }
        }
        if let Some(idx) = self.hist_idx {
            if let Some(line) = self.history.get(idx) {
                self.buffer = line.clone();
                self.elements.clear();
                self.cursor = self.buffer.len();
                self.slash_dismissed = true;
                self.mention_dismissed = true;
                self.undo.last_cursor = self.cursor;
            }
        }
    }

    pub fn submit(&mut self) -> Option<String> {
        let raw = std::mem::take(&mut self.buffer);
        self.elements.clear();
        self.cursor = 0;
        self.hist_idx = None;
        self.hist_draft = None;
        self.undo = UndoState::default();

        let line = if !self.slash_dismissed && !self.slash_hits_for(&raw).is_empty() {
            match self.entry_for(&raw) {
                Some(entry) => entry.command,
                None => raw,
            }
        } else {
            raw
        };
        self.slash_idx = 0;
        self.slash_dismissed = false;
        self.mention_idx = 0;
        self.mention_dismissed = false;

        if let Some(part) = split_continuation(&line) {
            self.pending_cont = Some(match self.pending_cont.take() {
                Some(buf) => format!("{buf}\n{part}"),
                None => part,
            });
            return None;
        }

        let text = match self.pending_cont.take() {
            Some(buf) => format!("{buf}\n{line}"),
            None => line,
        };
        if !text.is_empty() {
            self.remember(text.clone());
        }
        Some(text)
    }

    pub fn dismiss_slash(&mut self) {
        self.slash_dismissed = true;
    }

    pub fn dismiss_mention(&mut self) {
        self.mention_dismissed = true;
    }

    pub fn mention_token(&self) -> Option<(usize, usize)> {
        mention_token_at(&self.buffer, self.cursor)
    }

    pub fn mention_open(&self) -> bool {
        !self.mention_dismissed
            && element_on_cursor(&self.elements, self.cursor).is_none()
            && self.mention_token().is_some()
            && !is_slash_prefix(&self.buffer)
    }

    pub(crate) fn file_ref_ranges(&self) -> Vec<(usize, usize)> {
        self.elements
            .iter()
            .filter(|e| e.kind == InputElementKind::FileRef)
            .map(|e| (e.start, e.end))
            .collect()
    }

    pub fn complete_mention(&mut self, path: &str) {
        let Some((start, end)) = self.mention_token() else {
            return;
        };
        let range = mention_token_range_suffix(&self.buffer[start..end]).to_string();
        let replacement = format!("@{path}{range}");
        self.pre_mutate(MutationKind::Replace);
        shift_elements_delete(&mut self.elements, start, end);
        self.buffer.replace_range(start..end, &replacement);
        shift_elements_insert(&mut self.elements, start, replacement.len());
        let chip_end = start + replacement.len();
        self.elements.push(InputElement {
            kind: InputElementKind::FileRef,
            start,
            end: chip_end,
        });
        self.elements.sort_by_key(|e| e.start);
        // Trailing space is plain text, matching Grok Tab/Enter accept.
        self.buffer.insert(chip_end, ' ');
        shift_elements_insert(&mut self.elements, chip_end, 1);
        self.cursor = chip_end + 1;
        self.mention_idx = 0;
        self.mention_dismissed = true;
        self.undo.last_cursor = self.cursor;
    }

    pub fn move_mention(&mut self, delta: i32, n: usize) {
        if !self.mention_open() || n == 0 {
            return;
        }
        self.mention_idx = (self.mention_idx as i32 + delta).clamp(0, n as i32 - 1) as usize;
    }

    pub fn mention_index(&self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            self.mention_idx.min(n - 1)
        }
    }

    pub fn select_mention(&mut self, index: usize, n: usize) {
        if !self.mention_open() || n == 0 {
            return;
        }
        self.mention_idx = index.min(n - 1);
    }

    pub fn reset_mention_index(&mut self) {
        self.mention_idx = 0;
    }

    pub fn set_text(&mut self, text: &str) {
        self.pre_mutate(MutationKind::Replace);
        self.buffer = text
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        self.elements.clear();
        self.cursor = self.buffer.len();
        self.slash_idx = 0;
        self.slash_dismissed = true;
        self.mention_idx = 0;
        self.mention_dismissed = true;
        self.pending_cont = None;
        self.undo.last_cursor = self.cursor;
    }

    pub fn clear(&mut self) {
        if self.is_empty() && self.cursor == 0 {
            self.hist_idx = None;
            self.hist_draft = None;
            self.slash_idx = 0;
            self.slash_dismissed = false;
            self.mention_idx = 0;
            self.mention_dismissed = false;
            return;
        }
        self.pre_mutate(MutationKind::Replace);
        self.buffer.clear();
        self.elements.clear();
        self.cursor = 0;
        self.hist_idx = None;
        self.hist_draft = None;
        self.slash_idx = 0;
        self.slash_dismissed = false;
        self.mention_idx = 0;
        self.mention_dismissed = false;
        self.pending_cont = None;
        self.post_mutate();
    }

    pub fn undo(&mut self) -> bool {
        self.preferred_col = None;
        let Some(entry) = self.undo.stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo.redo.push(current);
        self.restore(entry);
        true
    }

    pub fn redo(&mut self) -> bool {
        self.preferred_col = None;
        let Some(entry) = self.undo.redo.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo.stack.push(current);
        self.restore(entry);
        true
    }

    #[cfg(test)]
    pub fn can_undo(&self) -> bool {
        !self.undo.stack.is_empty()
    }

    #[cfg(test)]
    pub fn can_redo(&self) -> bool {
        !self.undo.redo.is_empty()
    }

    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty() && self.pending_cont.is_none()
    }

    #[cfg(test)]
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn slash_index(&self) -> usize {
        let n = self.slash_hits().len();
        if n == 0 {
            0
        } else {
            self.slash_idx.min(n - 1)
        }
    }

    pub fn overlay_open(&self) -> bool {
        !self.slash_dismissed && !self.slash_hits().is_empty()
    }

    pub(crate) fn slash_paint_range(&self) -> Option<(usize, usize)> {
        slash_completed_command_range(&self.buffer, self.cursor, |cmd| {
            slash_commands().iter().any(|entry| entry.command == cmd)
                || self.skill_slash.iter().any(|entry| entry.command == cmd)
        })
    }

    pub fn selected_slash(&self) -> Option<SlashEntryView> {
        if self.slash_dismissed {
            return None;
        }
        self.entry_for(&self.buffer)
    }

    pub fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        self.skill_slash = entries.to_vec();
        self.clamp_slash_idx();
    }

    pub fn remember(&mut self, prompt: String) {
        if prompt.is_empty() {
            return;
        }
        self.history.push_back(prompt);
        while self.history.len() > HISTORY_CAP {
            self.history.pop_front();
        }
    }

    fn entry_for(&self, buffer: &str) -> Option<SlashEntryView> {
        let matches = self.slash_hits_for(buffer);
        if matches.is_empty() {
            return None;
        }
        let idx = self.slash_idx.min(matches.len() - 1);
        matches.into_iter().nth(idx)
    }

    fn slash_hits(&self) -> Vec<SlashEntryView> {
        self.slash_hits_for(&self.buffer)
    }

    fn slash_hits_for(&self, buffer: &str) -> Vec<SlashEntryView> {
        slash_matches_with(buffer, &self.skill_slash)
    }

    fn clamp_slash_idx(&mut self) {
        let n = self.slash_hits().len();
        if n == 0 {
            self.slash_idx = 0;
        } else if self.slash_idx >= n {
            self.slash_idx = n - 1;
        }
    }

    fn snapshot(&self) -> UndoEntry {
        UndoEntry {
            buffer: self.buffer.clone(),
            cursor: self.cursor,
            pending_cont: self.pending_cont.clone(),
            elements: self.elements.clone(),
        }
    }

    fn restore(&mut self, entry: UndoEntry) {
        self.buffer = entry.buffer;
        self.cursor = entry.cursor;
        self.pending_cont = entry.pending_cont;
        self.elements = entry.elements;
        self.undo.last_kind = None;
        self.undo.last_cursor = self.cursor;
        self.edit_live();
        self.after_edit();
    }

    fn push_history_checkpoint(&mut self) {
        self.undo.stack.push(self.snapshot());
        if self.undo.stack.len() > UNDO_CAP {
            self.undo.stack.remove(0);
        }
        self.undo.redo.clear();
        self.undo.last_kind = Some(MutationKind::Replace);
    }

    fn pre_mutate(&mut self, kind: MutationKind) {
        self.preferred_col = None;
        self.edit_live();
        let should_push = match self.undo.last_kind {
            None => true,
            Some(prev) => {
                prev != kind
                    || self.cursor != self.undo.last_cursor
                    || matches!(kind, MutationKind::Kill | MutationKind::Replace)
            }
        };
        if should_push {
            self.undo.stack.push(self.snapshot());
            if self.undo.stack.len() > UNDO_CAP {
                self.undo.stack.remove(0);
            }
        }
        self.undo.redo.clear();
        self.undo.last_kind = Some(kind);
    }

    fn post_mutate(&mut self) {
        self.undo.last_cursor = self.cursor;
        self.after_edit();
    }

    fn edit_live(&mut self) {
        self.hist_idx = None;
        self.hist_draft = None;
    }

    fn after_edit(&mut self) {
        #[cfg(test)]
        {
            self.edit_refreshes = self.edit_refreshes.saturating_add(1);
        }
        self.slash_dismissed = false;
        self.mention_dismissed = element_on_cursor(&self.elements, self.cursor).is_some();
        self.clamp_slash_idx();
    }

    fn file_ref_grows_with_insert(&self, at: usize, insert: &str) -> Option<usize> {
        let (idx, elem) = self.elements.iter().enumerate().find(|(_, e)| {
            e.kind == InputElementKind::FileRef
                && at == e.end
                && !self.elements.iter().any(|other| other.start == at)
        })?;
        let mut token = self.buffer[elem.start..elem.end].to_string();
        token.push_str(insert);
        if token.chars().any(char::is_whitespace) {
            return None;
        }
        let rest = token.strip_prefix('@')?;
        mention_range_being_appended(rest).then_some(idx)
    }

    fn element_range_for_delete(&self, forward: bool) -> Option<(usize, usize)> {
        self.elements.iter().find_map(|e| {
            let hit = if forward {
                self.cursor >= e.start && self.cursor < e.end
            } else {
                self.cursor > e.start && self.cursor <= e.end
            };
            hit.then_some((e.start, e.end))
        })
    }
}

fn mention_token_range_suffix(token: &str) -> &str {
    let rest = token.strip_prefix('@').unwrap_or(token);
    let path = super::file_mentions::mention_filter_needle(token);
    rest.strip_prefix(path).unwrap_or("")
}

fn mention_range_being_appended(rest: &str) -> bool {
    let Some((path, suffix)) = rest.rsplit_once(':') else {
        return false;
    };
    !path.is_empty() && is_partial_line_range(suffix)
}

fn is_partial_line_range(suffix: &str) -> bool {
    if suffix.is_empty() {
        return true;
    }
    if let Some((start, end)) = suffix.split_once('-') {
        return !start.is_empty()
            && start.bytes().all(|b| b.is_ascii_digit())
            && end.bytes().all(|b| b.is_ascii_digit());
    }
    suffix.bytes().all(|b| b.is_ascii_digit())
}

fn mention_token_at(buffer: &str, cursor: usize) -> Option<(usize, usize)> {
    let cursor = cursor.min(buffer.len());
    if !buffer.is_char_boundary(cursor) {
        return None;
    }
    let on_token =
        cursor < buffer.len() && next_char(buffer, cursor).is_some_and(|ch| !ch.is_whitespace());
    let after_token = cursor > 0 && prev_char(buffer, cursor).is_some_and(|ch| !ch.is_whitespace());
    if !on_token && !after_token {
        return None;
    }
    let start = match buffer[..cursor].rfind(char::is_whitespace) {
        Some(ws) => {
            let ch = buffer[ws..].chars().next()?;
            ws + ch.len_utf8()
        }
        None => 0,
    };
    let end = buffer[cursor..]
        .find(char::is_whitespace)
        .map_or(buffer.len(), |rel| cursor + rel);
    buffer
        .get(start..end)
        .filter(|token| token.starts_with('@'))
        .map(|_| (start, end))
}

/// Byte positions and display coordinates share one wrapping rule with the painter.
pub(crate) fn input_cursor_stops(text: &str, width: usize) -> Vec<(usize, usize, usize)> {
    let width = width.max(1);
    let (mut row, mut col) = (0, 0);
    let mut stops = Vec::new();
    for (byte, grapheme) in text.grapheme_indices(true) {
        let mut w = input_grapheme_width(grapheme, col);
        if grapheme != "\n" && w > 0 && col + w > width && col > 0 {
            row += 1;
            col = 0;
            w = input_grapheme_width(grapheme, col);
        }
        stops.push((byte, row, col));
        if grapheme == "\n" {
            row += 1;
            col = 0;
        } else {
            col += w.min(width);
        }
    }
    if col >= width {
        row += 1;
        col = 0;
    }
    stops.push((text.len(), row, col));
    stops
}

pub(crate) fn input_grapheme_width(grapheme: &str, col: usize) -> usize {
    if grapheme == "\t" {
        4 - col % 4
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

/// A single-line editor viewport, keeping a whole-grapheme cursor visible.
pub(crate) fn edit_window(text: &str, cursor: usize, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    let cursor = text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .take_while(|i| *i <= cursor)
        .last()
        .unwrap_or(0);
    let budget = width - 1;
    let mut start = cursor;
    let mut col = 0;
    for (byte, g) in text[..cursor].grapheme_indices(true).rev() {
        let w = UnicodeWidthStr::width(g);
        if col + w > budget {
            break;
        }
        col += w;
        start = byte;
    }
    let mut shown = String::new();
    let mut used = 0;
    for g in text[start..].graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if used + w > width {
            break;
        }
        shown.push_str(g);
        used += w;
    }
    (shown, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_resume_completes_with_trailing_space_and_closes_overlay() {
        let mut box_ = InputBox::default();
        for c in "/res".chars() {
            box_.insert(c);
        }
        assert!(box_.overlay_open());
        box_.tab_complete();
        assert_eq!(box_.buffer(), "/resume ");
        assert!(!box_.overlay_open());
        assert_eq!(box_.slash_paint_range(), Some((0, "/resume".len())));
    }

    #[test]
    fn tab_on_full_command_still_appends_space_and_closes_overlay() {
        let mut box_ = InputBox::default();
        for c in "/resume".chars() {
            box_.insert(c);
        }
        assert!(box_.overlay_open());
        box_.tab_complete();
        assert_eq!(box_.buffer(), "/resume ");
        assert!(!box_.overlay_open());
    }

    #[test]
    fn enter_submits_completed_exit_command() {
        let mut box_ = InputBox::default();
        for c in "/ex".chars() {
            box_.insert(c);
        }
        let line = box_.submit().unwrap();
        assert_eq!(line, "/exit");
    }

    #[test]
    fn bare_slash_enter_sends_help() {
        let mut box_ = InputBox::default();
        box_.insert('/');
        assert_eq!(box_.submit().as_deref(), Some("/help"));
    }

    #[test]
    fn continuation_and_history_skip_permission_keys() {
        let mut box_ = InputBox::default();
        for c in "hello\\".chars() {
            box_.insert(c);
        }
        assert!(box_.submit().is_none());
        for c in "world".chars() {
            box_.insert(c);
        }
        assert_eq!(box_.submit().as_deref(), Some("hello\nworld"));
        box_.history(-1);
        assert_eq!(box_.buffer(), "hello\nworld");
    }

    #[test]
    fn clear_drops_pending_continuation() {
        let mut box_ = InputBox::default();
        for c in "hello\\".chars() {
            box_.insert(c);
        }
        assert!(box_.submit().is_none());
        box_.clear();
        for c in "world".chars() {
            box_.insert(c);
        }
        assert_eq!(box_.submit().as_deref(), Some("world"));
    }

    #[test]
    fn paste_keeps_newline_and_tab_drops_other_controls() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello\n\tworld\u{1b}!");
        assert_eq!(box_.buffer(), "hello\n\tworld!");
    }

    #[test]
    fn paste_refreshes_edit_state_once() {
        let mut box_ = InputBox::default();
        let pasted = "x".repeat(4096);

        box_.insert_str(&pasted);

        assert_eq!(box_.buffer(), pasted);
        assert_eq!(box_.edit_refreshes, 1);
    }

    #[test]
    fn set_text_replaces_draft_with_full_prompt() {
        let mut box_ = InputBox::default();
        box_.insert_str("draft");

        box_.set_text("line one\nline two\u{1b}!");

        assert_eq!(box_.buffer(), "line one\nline two!");
        assert_eq!(box_.cursor(), "line one\nline two!".len());
        assert!(!box_.overlay_open());
    }

    fn slash_index(box_: &InputBox, command: &str) -> usize {
        box_.slash_hits()
            .iter()
            .position(|entry| entry.command() == command)
            .unwrap_or_else(|| panic!("slash list missing {command}"))
    }

    #[test]
    fn slash_select_changes_index_without_submitting() {
        let mut box_ = InputBox::default();
        box_.insert('/');
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/help")
        );
        box_.select_slash(slash_index(&box_, "/exit"));
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/exit")
        );
        assert_eq!(box_.buffer(), "/");
        box_.select_slash(slash_index(&box_, "/accept-edits"));
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/accept-edits")
        );
        assert_eq!(box_.buffer(), "/");
    }

    #[test]
    fn slash_overlay_includes_skill_rows() {
        let mut box_ = InputBox::default();
        box_.set_skill_slash_entries(&[SkillSlashEntry {
            command: "/review".into(),
            help: "Review the diff.".into(),
            tab: "/review ".into(),
        }]);
        for c in "/re".chars() {
            box_.insert(c);
        }
        assert!(box_.overlay_open());
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/resume")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/rewind")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/rename")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/always-approve")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/review")
        );
        box_.tab_complete();
        assert_eq!(box_.buffer(), "/review ");
        box_.set_skill_slash_entries(&[]);
        box_.clear();
        for c in "/xyzzy".chars() {
            box_.insert(c);
        }
        assert!(!box_.overlay_open());
    }

    #[test]
    fn history_load_dismisses_slash_overlay() {
        let mut box_ = InputBox::default();
        for c in "/help".chars() {
            box_.insert(c);
        }
        assert_eq!(box_.submit().as_deref(), Some("/help"));
        for c in "hi".chars() {
            box_.insert(c);
        }
        assert_eq!(box_.submit().as_deref(), Some("hi"));

        box_.history(-1);
        assert_eq!(box_.buffer(), "hi");
        box_.history(-1);
        assert_eq!(box_.buffer(), "/help");
        assert!(box_.selected_slash().is_none());
        box_.history(-1);
        assert_eq!(box_.buffer(), "/help");
        box_.history(1);
        assert_eq!(box_.buffer(), "hi");
    }

    #[test]
    fn multiline_home_end_and_vertical_motion_follow_display_columns() {
        let mut box_ = InputBox::default();
        box_.insert_str("ab你\nx\nyz界");
        box_.move_home();
        assert_eq!(&box_.buffer()[box_.cursor()..], "yz界");
        box_.move_visual_vertical(-1, 80);
        assert_eq!(&box_.buffer()[box_.cursor()..], "x\nyz界");
        box_.move_visual_vertical(-1, 80);
        assert_eq!(&box_.buffer()[box_.cursor()..], "ab你\nx\nyz界");
        box_.move_end();
        assert_eq!(&box_.buffer()[box_.cursor()..], "\nx\nyz界");
    }

    #[test]
    fn ctrl_w_unix_word_rubout_deletes_to_whitespace() {
        let mut box_ = InputBox::default();
        box_.insert_str("git commit -m hello-world");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "git commit -m ");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "git commit ");
    }

    #[test]
    fn small_word_delete_stops_at_punctuation() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello-world");
        box_.delete_word_backward(WordStyle::Small);
        assert_eq!(box_.buffer(), "hello-");
        assert_eq!(box_.cursor(), "hello-".len());
    }

    #[test]
    fn small_word_move_and_forward_delete() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello-world");
        box_.move_home();
        box_.move_word_right(WordStyle::Small);
        assert_eq!(box_.cursor(), "hello".len());
        box_.delete_word_forward(WordStyle::Small);
        assert_eq!(box_.buffer(), "helloworld");
        box_.move_word_left(WordStyle::Small);
        assert_eq!(box_.cursor(), 0);
    }

    #[test]
    fn word_ops_are_noops_on_empty_and_edges() {
        let mut box_ = InputBox::default();
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        box_.delete_word_forward(WordStyle::Small);
        box_.move_word_left(WordStyle::Small);
        box_.move_word_right(WordStyle::Small);
        assert_eq!(box_.buffer(), "");
        assert_eq!(box_.cursor(), 0);
    }

    #[test]
    fn unix_word_rubout_treats_newline_as_whitespace() {
        let mut box_ = InputBox::default();
        box_.insert_str("foo\nbar");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "foo\n");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "");
    }

    #[test]
    fn kill_to_line_start_and_end_stay_on_logical_line() {
        let mut box_ = InputBox::default();
        box_.insert_str("aaa\nbb\nccc");
        box_.move_home();
        box_.move_visual_vertical(-1, 80);
        box_.move_right();
        box_.move_right();
        assert_eq!(&box_.buffer()[..box_.cursor()], "aaa\nbb");
        box_.kill_to_line_start();
        assert_eq!(box_.buffer(), "aaa\n\nccc");
        assert_eq!(box_.cursor(), "aaa\n".len());
        box_.kill_to_line_end();
        assert_eq!(box_.buffer(), "aaa\nccc");
        assert_eq!(box_.cursor(), "aaa\n".len());
    }

    #[test]
    fn kill_at_line_boundary_removes_newline() {
        let mut box_ = InputBox::default();
        box_.insert_str("aaa\nbbb");
        box_.move_home();
        box_.kill_to_line_start();
        assert_eq!(box_.buffer(), "aaabbb");
        assert_eq!(box_.cursor(), 3);

        let mut box_ = InputBox::default();
        box_.insert_str("aaa\nbbb");
        box_.move_home();
        box_.move_left();
        box_.kill_to_line_end();
        assert_eq!(box_.buffer(), "aaabbb");
        assert_eq!(box_.cursor(), 3);
    }

    #[test]
    fn kill_on_empty_buffer_is_noop() {
        let mut box_ = InputBox::default();
        box_.kill_to_line_start();
        box_.kill_to_line_end();
        assert_eq!(box_.buffer(), "");
    }

    #[test]
    fn consecutive_inserts_undo_as_one_step_until_whitespace() {
        let mut box_ = InputBox::default();
        for ch in "ab cd".chars() {
            box_.insert(ch);
        }
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "ab ");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "ab");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
        assert!(!box_.undo());
    }

    #[test]
    fn consecutive_backspaces_undo_as_one_step() {
        let mut box_ = InputBox::default();
        box_.insert_str("abcd");
        box_.backspace();
        box_.backspace();
        assert_eq!(box_.buffer(), "ab");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "abcd");
    }

    #[test]
    fn kill_steps_are_discrete() {
        let mut box_ = InputBox::default();
        box_.insert_str("git commit -m hello");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "git commit ");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "git commit -m ");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "git commit -m hello");
    }

    #[test]
    fn clear_is_undoable_and_restores_pending_continuation() {
        let mut box_ = InputBox::default();
        for ch in "hello\\".chars() {
            box_.insert(ch);
        }
        assert!(box_.submit().is_none());
        box_.insert_str("world");
        box_.clear();
        assert!(box_.is_empty());
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "world");
        box_.insert_str("!");
        assert_eq!(box_.submit().as_deref(), Some("hello\nworld!"));
    }

    #[test]
    fn submit_clears_undo_history() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello");
        assert!(box_.can_undo());
        assert_eq!(box_.submit().as_deref(), Some("hello"));
        assert!(!box_.can_undo());
        assert!(!box_.undo());
    }

    #[test]
    fn continuation_submit_clears_undo_history() {
        let mut box_ = InputBox::default();
        for ch in "hello\\".chars() {
            box_.insert(ch);
        }
        assert!(box_.submit().is_none());
        assert!(!box_.can_undo());
        box_.insert_str("world");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
    }

    #[test]
    fn redo_restores_undone_insert_and_new_edit_drops_redo() {
        let mut box_ = InputBox::default();
        box_.insert_str("ab");
        assert!(box_.undo());
        assert!(box_.can_redo());
        assert!(box_.redo());
        assert_eq!(box_.buffer(), "ab");
        assert!(!box_.can_redo());
        assert!(box_.undo());
        box_.insert('x');
        assert!(!box_.can_redo());
        assert_eq!(box_.buffer(), "x");
    }

    #[test]
    fn undo_stack_depth_is_capped_at_100() {
        let mut box_ = InputBox::default();
        for i in 0..105 {
            box_.insert_str(&format!("w{i} "));
        }
        let mut steps = 0;
        while box_.undo() {
            steps += 1;
        }
        assert_eq!(steps, 100);
    }

    #[test]
    fn history_replace_is_undoable_back_to_draft() {
        let mut box_ = InputBox::default();
        box_.insert_str("old");
        assert_eq!(box_.submit().as_deref(), Some("old"));
        box_.insert_str("draft");
        box_.history(-1);
        assert_eq!(box_.buffer(), "old");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "draft");
    }

    #[test]
    fn history_down_restores_live_draft() {
        let mut box_ = InputBox::default();
        box_.insert_str("old");
        assert_eq!(box_.submit().as_deref(), Some("old"));
        box_.insert_str("draft");
        box_.history(-1);
        assert_eq!(box_.buffer(), "old");
        box_.history(1);
        assert_eq!(box_.buffer(), "draft");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "old");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "draft");
    }

    #[test]
    fn history_up_at_oldest_does_not_checkpoint() {
        let mut box_ = InputBox::default();
        box_.insert_str("old");
        assert_eq!(box_.submit().as_deref(), Some("old"));
        box_.insert_str("draft");
        box_.history(-1);
        assert_eq!(box_.buffer(), "old");
        box_.history(-1);
        assert_eq!(box_.buffer(), "old");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "draft");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
    }

    #[test]
    fn set_text_is_a_discrete_undo_step() {
        let mut box_ = InputBox::default();
        box_.insert_str("draft");
        box_.set_text("restored");
        assert_eq!(box_.buffer(), "restored");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "draft");
    }

    #[test]
    fn undo_restores_cursor_position() {
        let mut box_ = InputBox::default();
        box_.insert_str("abcd");
        box_.move_left();
        box_.move_left();
        box_.insert('X');
        assert_eq!(box_.buffer(), "abXcd");
        assert_eq!(box_.cursor(), 3);
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "abcd");
        assert_eq!(box_.cursor(), 2);
    }

    #[test]
    fn cursor_motion_breaks_insert_batch() {
        let mut box_ = InputBox::default();
        box_.insert('a');
        box_.insert('b');
        box_.move_left();
        box_.insert('X');
        assert_eq!(box_.buffer(), "aXb");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "ab");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
    }

    #[test]
    fn mention_token_opens_mention_not_slash_overlay() {
        let mut box_ = InputBox::default();
        for c in "@src".chars() {
            box_.insert(c);
        }
        assert!(box_.mention_open());
        assert!(!box_.overlay_open());
        assert_eq!(box_.mention_token(), Some((0, 4)));
    }

    #[test]
    fn slash_prefix_suppresses_mention_open() {
        let mut box_ = InputBox::default();
        for c in "/@src".chars() {
            box_.insert(c);
        }
        assert!(!box_.mention_open());
    }

    #[test]
    fn mention_token_requires_cursor_inside_at_run() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello @src world");
        assert!(!box_.mention_open());
        box_.move_home();
        assert!(!box_.mention_open());
        for _ in 0.."hello ".len() {
            box_.move_right();
        }
        assert!(box_.mention_open());
        assert_eq!(
            box_.mention_token(),
            Some(("hello ".len(), "hello @src".len()))
        );
        box_.clear();
        box_.insert_str("user@example.com");
        assert!(!box_.mention_open());
    }

    #[test]
    fn complete_mention_appends_trailing_space_outside_file_ref() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let chip = "@src/main.rs";
        assert_eq!(box_.buffer(), format!("{chip} "));
        assert_eq!(box_.cursor(), format!("{chip} ").len());
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip.len())]);
        assert!(!box_.mention_open());
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "@src");
        assert!(box_.file_ref_ranges().is_empty());
    }

    #[test]
    fn complete_mention_then_backspace_deletes_chip() {
        let mut box_ = InputBox::default();
        for c in "@src".chars() {
            box_.insert(c);
        }
        assert!(box_.mention_open());
        box_.backspace();
        assert_eq!(box_.buffer(), "@sr");
        box_.insert('c');
        box_.complete_mention("src/main.rs");
        assert_eq!(box_.buffer(), "@src/main.rs ");
        assert!(!box_.mention_open());
        assert!(!box_.overlay_open());
        box_.backspace();
        assert_eq!(box_.buffer(), "@src/main.rs");
        box_.backspace();
        assert_eq!(box_.buffer(), "");
        assert_eq!(box_.cursor(), 0);
    }

    fn assert_cursor_on_file_ref_boundary(box_: &InputBox) {
        for &(s, e) in &box_.file_ref_ranges() {
            assert!(
                box_.cursor() <= s || box_.cursor() >= e,
                "cursor {} inside {s}..{e}",
                box_.cursor()
            );
        }
    }

    #[test]
    fn cursor_skips_whole_file_ref() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let chip_end = "@src/main.rs".len();
        assert_eq!(box_.cursor(), chip_end + 1);
        box_.move_left();
        assert_eq!(box_.cursor(), chip_end);
        assert_cursor_on_file_ref_boundary(&box_);
        box_.move_left();
        assert_eq!(box_.cursor(), 0);
        box_.move_right();
        assert_eq!(box_.cursor(), chip_end);
        box_.move_right();
        assert_eq!(box_.cursor(), chip_end + 1);
        box_.move_end();
        assert_cursor_on_file_ref_boundary(&box_);
        box_.move_home();
        assert_cursor_on_file_ref_boundary(&box_);
    }

    #[test]
    fn complete_mention_registers_file_ref_that_survives_space() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let first = "@src/main.rs".len();
        assert_eq!(box_.file_ref_ranges(), vec![(0, first)]);
        assert_eq!(box_.buffer(), "@src/main.rs ");
        box_.insert_str("@b");
        box_.complete_mention("b.rs");
        let second_start = "@src/main.rs ".len();
        let second_end = second_start + "@b.rs".len();
        assert_eq!(
            box_.file_ref_ranges(),
            vec![(0, first), (second_start, second_end)]
        );
        assert!(!box_.mention_open());
        box_.backspace();
        box_.backspace();
        assert_eq!(box_.buffer(), "@src/main.rs ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, first)]);
    }

    #[test]
    fn undo_restores_file_ref_elements() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        assert!(!box_.file_ref_ranges().is_empty());
        assert!(box_.undo());
        assert!(box_.file_ref_ranges().is_empty());
        assert_eq!(box_.buffer(), "@src");
        assert!(box_.redo());
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/main.rs".len())]);
    }

    #[test]
    fn delete_on_dismissed_chip_removes_whole_token() {
        let mut box_ = InputBox::default();
        box_.insert_str("see @src");
        box_.complete_mention("src/main.rs");
        assert_eq!(box_.buffer(), "see @src/main.rs ");
        box_.move_home();
        for _ in 0.."see ".len() {
            box_.move_right();
        }
        box_.delete();
        assert_eq!(box_.buffer(), "see  ");
    }

    #[test]
    fn dismiss_mention_leaves_typed_at_token() {
        let mut box_ = InputBox::default();
        for c in "@src".chars() {
            box_.insert(c);
        }
        assert!(box_.mention_open());
        box_.dismiss_mention();
        assert!(!box_.mention_open());
        assert_eq!(box_.buffer(), "@src");
        box_.backspace();
        assert_eq!(box_.buffer(), "@sr");
        assert_eq!(box_.cursor(), 3);
    }

    #[test]
    fn history_recall_dismisses_mention() {
        let mut box_ = InputBox::default();
        box_.remember("first @src".into());
        box_.remember("second".into());
        box_.history(-1);
        assert_eq!(box_.buffer(), "second");
        box_.history(-1);
        assert_eq!(box_.buffer(), "first @src");
        assert!(!box_.mention_open());
        box_.history(1);
        assert_eq!(box_.buffer(), "second");
    }

    #[test]
    fn mention_chip_stays_atomic_after_trailing_space() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        box_.backspace();
        box_.backspace();
        assert_eq!(box_.buffer(), "");
        assert!(box_.file_ref_ranges().is_empty());
    }

    #[test]
    fn typing_after_file_ref_without_range_is_plain_text() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let chip = "@src/main.rs".len();
        box_.insert('x');
        assert_eq!(box_.buffer(), "@src/main.rs x");
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip)]);
        box_.backspace();
        assert_eq!(box_.buffer(), "@src/main.rs ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip)]);
    }

    #[test]
    fn kill_to_line_start_swallows_file_ref() {
        let mut box_ = InputBox::default();
        box_.insert_str("see ");
        box_.insert_str("@src");
        box_.complete_mention("src/a.rs");
        box_.kill_to_line_start();
        assert_eq!(box_.buffer(), "");
        assert!(box_.file_ref_ranges().is_empty());
    }

    #[test]
    fn complete_mention_keeps_typed_line_range() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src/a.rs:2-3");
        box_.complete_mention("src/a.rs");
        assert_eq!(box_.buffer(), "@src/a.rs:2-3 ");
        assert_eq!(box_.cursor(), "@src/a.rs:2-3 ".len());
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/a.rs:2-3".len())]);
        assert!(!box_.mention_open());
    }

    #[test]
    fn complete_mention_keeps_single_line_range() {
        let mut box_ = InputBox::default();
        box_.insert_str("@lib.rs:10");
        box_.complete_mention("lib.rs");
        assert_eq!(box_.buffer(), "@lib.rs:10 ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@lib.rs:10".len())]);
        assert!(!box_.mention_open());
    }

    #[test]
    fn appending_range_after_complete_does_not_reopen_mention() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/a.rs");
        assert!(!box_.mention_open());
        box_.move_left();
        box_.insert_str(":2-3");
        assert_eq!(box_.buffer(), "@src/a.rs:2-3 ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/a.rs:2-3".len())]);
        assert!(
            !box_.mention_open(),
            "typing :range after a completed chip must not reopen the dropdown"
        );
        box_.backspace();
        assert_eq!(
            box_.buffer(),
            " ",
            "completed chip with range still deletes as one token"
        );
    }

    #[test]
    fn growing_range_on_first_file_ref_shifts_later_elements() {
        let mut box_ = InputBox::default();
        box_.insert_str("@a.rs");
        box_.complete_mention("a.rs");
        box_.insert_str("@b.rs");
        box_.complete_mention("b.rs");
        box_.move_home();
        box_.move_right();
        box_.insert_str(":2");
        assert_eq!(box_.buffer(), "@a.rs:2 @b.rs ");
        let second_start = "@a.rs:2 ".len();
        assert_eq!(
            box_.file_ref_ranges(),
            vec![
                (0, "@a.rs:2".len()),
                (second_start, second_start + "@b.rs".len())
            ]
        );
    }

    #[test]
    fn colon_at_shared_file_ref_boundary_does_not_grow_previous() {
        let mut box_ = InputBox::default();
        box_.insert_str("@a.rs");
        box_.complete_mention("a.rs");
        box_.insert_str("@b.rs");
        box_.complete_mention("b.rs");
        box_.move_left();
        box_.move_left();
        box_.backspace();
        assert_eq!(box_.buffer(), "@a.rs@b.rs ");
        let shared = "@a.rs".len();
        assert_eq!(
            box_.file_ref_ranges(),
            vec![(0, shared), (shared, shared + "@b.rs".len())]
        );
        assert_eq!(box_.cursor(), shared);
        box_.insert(':');
        assert_eq!(box_.buffer(), "@a.rs:@b.rs ");
        assert_eq!(
            box_.file_ref_ranges(),
            vec![
                (0, shared),
                ("@a.rs:".len(), "@a.rs:".len() + "@b.rs".len())
            ]
        );
    }
}
