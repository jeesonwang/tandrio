use std::collections::VecDeque;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};

use protocol::file_mention::{
    encode_quoted_mention, parse_line_suffix, parse_quoted_path, scan_mentions, MentionLines,
};
use protocol::{ImageRef, ImageSpan};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::text_element::{
    element_on_cursor, expand_range_to_elements, shift_elements_delete, shift_elements_insert,
    snap_cursor_left, snap_cursor_right, InputElement, InputElementKind,
};
use super::{
    is_builtin_allowed_in_scope, is_slash_prefix, slash_commands, slash_completed_command_range,
    slash_matches_for_scope, SkillSlashEntry, SlashEntryView,
};
use crate::input::split_continuation;
use crate::ui::{image_chip_text, image_display_high_water};

const HISTORY_CAP: usize = 256;
const UNDO_CAP: usize = 100;

#[derive(Clone)]
struct PendingCont {
    text: String,
    image_spans: Vec<ImageSpan>,
}

struct KilledText {
    text: String,
    elements: Vec<KilledElement>,
    starts_with_raw_file_ref: bool,
    ends_with_raw_file_ref: bool,
}

struct KilledElement {
    range: Range<usize>,
    kind: KilledElementKind,
}

enum KilledElementKind {
    FileRef,
    Image(ImageRef),
}

#[derive(Clone)]
struct UndoEntry {
    buffer: String,
    cursor: usize,
    pending_cont: Option<PendingCont>,
    elements: Vec<InputElement>,
    image_spans: Vec<ImageSpan>,
    image_counter: usize,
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

pub(super) enum PromptRecall {
    Text,
    TextWithoutImages,
    ImagesOnly,
    Unavailable,
}

#[derive(Default)]
pub struct InputBox {
    buffer: String,
    cursor: usize,
    history: VecDeque<String>,
    // History strips image chips. Keep only the submitted label text and
    // whether it added a history row, never the attached images.
    last_image_submission: Option<(String, bool)>,
    hist_idx: Option<usize>,
    slash_idx: usize,
    pending_cont: Option<PendingCont>,
    slash_dismissed: bool,
    mention_idx: usize,
    mention_dismissed: bool,
    elements: Vec<InputElement>,
    image_spans: Vec<ImageSpan>,
    /// Next chip is `[Image #{image_counter + 1}]`. Cleared prompts start again at 1.
    image_counter: usize,
    hist_draft: Option<(String, Vec<InputElement>, Vec<ImageSpan>, usize)>,
    preferred_col: Option<usize>,
    undo: UndoState,
    last_kill: Option<KilledText>,
    skill_slash: Vec<SkillSlashEntry>,
    subagent_scope: bool,
    #[cfg(test)]
    edit_refreshes: usize,
}

fn normalize_multiline_paste(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

impl InputBox {
    pub fn insert(&mut self, ch: char) {
        self.insert_text(ch.encode_utf8(&mut [0; 4]));
    }

    pub fn insert_str(&mut self, s: &str) {
        self.insert_text(&normalize_multiline_paste(s));
    }

    fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.undo.last_kind == Some(MutationKind::Insert)
            && self.undo.last_insert_ws != text.starts_with(char::is_whitespace)
        {
            self.undo.last_kind = None;
        }
        self.pre_mutate(MutationKind::Insert);
        let at = self.cursor;
        let previous_ref = self
            .elements
            .iter()
            .position(|e| e.end == at && e.kind == InputElementKind::FileRef);
        let before_ref = self
            .elements
            .iter()
            .any(|e| e.start == at && e.kind == InputElementKind::FileRef);
        self.buffer.insert_str(at, text);
        self.cursor += text.len();

        // Only a line range can join the preceding mention. At a shared boundary
        // the insertion is plain text between two independent mentions.
        let mut range_len = 0;
        if let Some(idx) = previous_ref {
            let suffix = if before_ref {
                Some(0)
            } else {
                appended_range_len(&self.buffer, &self.elements[idx], text)
            };
            // Keep a malformed suffix adjacent and editable. Inserting a space
            // before its colon would turn the reference into a whole file.
            range_len = suffix.unwrap_or(0);
            if suffix.is_some() && text[range_len..].starts_with(|ch: char| !ch.is_whitespace()) {
                self.buffer.insert(at + range_len, ' ');
                self.cursor += 1;
            }
        }
        // Keep the cursor before this separator so subsequent typing stays together.
        let ends_with_whitespace = text.ends_with(char::is_whitespace);
        let trailing_space = before_ref && !ends_with_whitespace;
        if trailing_space {
            self.buffer.insert(self.cursor, ' ');
        }
        self.shift_insert(at, self.cursor - at + usize::from(trailing_space));
        if let Some(idx) = previous_ref {
            self.elements[idx].end += range_len;
        }
        self.undo.last_insert_ws = ends_with_whitespace;
        self.post_mutate();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            self.edit_live();
            return;
        }
        if let Some((start, end)) = self.element_range_for_delete(false) {
            self.erase_range(start, end, MutationKind::Delete);
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        self.erase_range(self.cursor - prev, self.cursor, MutationKind::Delete);
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.buffer.len() {
            self.edit_live();
            return;
        }
        if let Some((start, end)) = self.element_range_for_delete(true) {
            self.erase_range(start, end, MutationKind::Delete);
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.erase_range(self.cursor, self.cursor + next, MutationKind::Delete);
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

    pub(crate) fn place_cursor(&mut self, byte: usize) {
        if !self.buffer.is_char_boundary(byte) {
            return;
        }
        self.preferred_col = None;
        self.cursor = byte;
        if let Some(element) = self
            .elements
            .iter()
            .find(|e| e.start < byte && byte < e.end)
        {
            self.cursor = if byte - element.start < element.end - byte {
                element.start
            } else {
                element.end
            };
        }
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
        self.delete_edit_range(start, self.cursor, false);
    }

    pub fn delete_word_forward(&mut self, style: WordStyle) {
        let end = self.word_boundary_right(style);
        self.delete_edit_range(self.cursor, end, false);
    }

    pub fn kill_word_backward(&mut self) {
        let start = self.word_boundary_left(WordStyle::WhitespaceDelimited);
        self.delete_edit_range(start, self.cursor, true);
    }

    fn delete_edit_range(&mut self, start: usize, end: usize, save_kill: bool) {
        if start == end {
            return;
        }
        let (start, end) = expand_range_to_elements(&self.elements, start, end);
        if save_kill {
            self.last_kill = Some(self.capture_kill(start, end));
        }
        self.erase_range(start, end, MutationKind::Kill);
    }

    fn erase_range(&mut self, start: usize, end: usize, kind: MutationKind) {
        let keep_space = self.needs_file_ref_separator(start, end);
        self.pre_mutate(kind);
        self.buffer
            .replace_range(start..end, if keep_space { " " } else { "" });
        self.shift_delete(start, end);
        if keep_space {
            self.shift_insert(start, 1);
        }
        // Cross the retained separator so repeated deletes still make progress.
        self.cursor = start + usize::from(keep_space && self.cursor == start);
        self.post_mutate();
    }

    fn needs_file_ref_separator(&self, start: usize, end: usize) -> bool {
        // The resolver scans each text segment between images independently.
        if self.elements.is_empty()
            || prev_char(&self.buffer, start).is_none_or(char::is_whitespace)
            || next_char(&self.buffer, end).is_none_or(char::is_whitespace)
            || self
                .image_spans
                .iter()
                .any(|s| s.end == start || s.start == end)
        {
            return false;
        }
        // Protect an existing boundary without splitting a suffix being edited.
        let separated = self.buffer[start..end].starts_with(char::is_whitespace)
            || self.image_spans.iter().any(|s| s.start == start);
        self.elements.iter().any(|e| {
            if e.kind != InputElementKind::FileRef {
                return false;
            }
            if e.start == end {
                return true;
            }
            if e.end != start || !separated {
                return false;
            }
            let next = &self.buffer[end..];
            let tail = quoted_tail(&self.buffer[e.start..e.end]).unwrap_or_default();
            if tail.is_empty() {
                !next
                    .strip_prefix([':', '：'])
                    .is_some_and(starts_line_number)
            } else {
                !extends_single_line(tail, next)
            }
        })
    }

    fn file_ref_delimited(&self, idx: usize) -> bool {
        let end = self.elements[idx].end;
        next_char(&self.buffer, end).is_none_or(char::is_whitespace)
            || self.elements.get(idx + 1).is_some_and(|e| e.start == end)
    }

    // Deleting a separator or repairing a suffix can change the token beyond
    // the edit itself. Only completed paths are atomic; raw mentions stay editable.
    fn reconcile_file_ref(&mut self) {
        let Some(idx) = self.elements.iter().rposition(|e| e.end <= self.cursor) else {
            return;
        };
        let chip = &self.elements[idx];
        if chip.kind != InputElementKind::FileRef || self.file_ref_delimited(idx) {
            return;
        }
        let limit = self
            .elements
            .get(idx + 1)
            .map_or(self.buffer.len(), |e| e.start);
        let end = self.buffer[chip.end..limit]
            .find(char::is_whitespace)
            .map_or(limit, |len| chip.end + len);
        let token = &self.buffer[chip.start..end];
        if scan_mentions(token).next().is_some_and(|m| {
            m.span == (0..token.len()) && m.quoted && m.lines != MentionLines::Invalid
        }) {
            self.elements[idx].end = end;
            self.cursor = self.cursor.max(end);
        } else if let Some(tail) = quoted_tail(token).filter(|s| s.starts_with([':', '：'])) {
            // Retain the path as a cursor stop while the suffix is editable.
            // It is not highlighted until the resolver accepts the entire token.
            self.elements[idx].end = end - tail.len();
        } else {
            // A broken suffix without a colon is no longer part of a reference.
            self.elements.remove(idx);
        }
    }

    fn raw_file_ref_at(&self, at: usize) -> Option<(usize, usize)> {
        let (start, end) = self.mention_span_in_text_segment(at, parsed_mention_span_at)?;
        (!self.elements.iter().any(|e| e.start < end && start < e.end)).then_some((start, end))
    }

    fn capture_kill(&self, start: usize, end: usize) -> KilledText {
        let mut elements: Vec<_> = self
            .elements
            .iter()
            .filter(|element| {
                element.kind == InputElementKind::FileRef
                    && element.start >= start
                    && element.end <= end
            })
            .map(|element| KilledElement {
                range: element.start - start..element.end - start,
                kind: KilledElementKind::FileRef,
            })
            .collect();
        elements.extend(
            self.image_spans
                .iter()
                .filter(|span| span.start >= start && span.end <= end)
                .map(|span| KilledElement {
                    range: span.start - start..span.end - start,
                    kind: KilledElementKind::Image(span.image.clone()),
                }),
        );
        elements.sort_by_key(|element| element.range.start);
        KilledText {
            text: self.buffer[start..end].to_string(),
            elements,
            // Interior raw mentions already have both delimiters in the copied text.
            starts_with_raw_file_ref: self
                .raw_file_ref_at(start)
                .is_some_and(|(token_start, token_end)| token_start == start && token_end <= end),
            ends_with_raw_file_ref: self
                .raw_file_ref_at(end)
                .is_some_and(|(token_start, token_end)| start <= token_start && token_end == end),
        }
    }

    fn yank_rejoins_cut(&self, text: &str) -> bool {
        // Undo/redo can also return to a cut. Rejoin a partial token verbatim if
        // inserting the saved text here reconstructs the pre-edit buffer.
        matches!(self.undo.last_kind, Some(MutationKind::Kill) | None)
            && self.undo.stack.last().is_some_and(|before| {
                let (left, right) = self.buffer.split_at(self.cursor);
                before
                    .buffer
                    .strip_prefix(left)
                    .and_then(|rest| rest.strip_suffix(right))
                    == Some(text)
            })
    }

    pub(crate) fn yank(&mut self) {
        let Some(killed) = self.last_kill.take() else {
            return;
        };
        let at = self.cursor;
        let rejoin = self.yank_rejoins_cut(&killed.text);
        let raw_neighbor = self.raw_file_ref_at(at);
        self.pre_mutate(MutationKind::Replace);
        let mut text = String::with_capacity(killed.text.len());
        let mut elements = Vec::new();
        let mut spans = Vec::new();
        let mut consumed = 0;
        let left = self.buffer[..at].chars().next_back();
        let right = self.buffer[at..].chars().next();
        // The shell recognizes mentions as whitespace-delimited tokens.
        let follows_file_ref = raw_neighbor.is_some_and(|(_, end)| end == at)
            || self
                .elements
                .iter()
                .any(|element| element.kind == InputElementKind::FileRef && element.end == at);
        // Only delimit the outside edges at a new location. Inserting a space
        // inside the cut could detach a malformed range and send a whole file.
        let starts_with_ref = killed.starts_with_raw_file_ref
            || killed.elements.first().is_some_and(|e| {
                e.range.start == 0 && matches!(e.kind, KilledElementKind::FileRef)
            });
        if !rejoin
            && ((follows_file_ref && killed.text.starts_with(|ch: char| !ch.is_whitespace()))
                || (starts_with_ref && left.is_some_and(|ch| !ch.is_whitespace())))
        {
            text.push(' ');
        }
        for element in &killed.elements {
            text.push_str(&killed.text[consumed..element.range.start]);
            match &element.kind {
                KilledElementKind::FileRef => {
                    let start = at + text.len();
                    text.push_str(&killed.text[element.range.clone()]);
                    elements.push(InputElement {
                        kind: InputElementKind::FileRef,
                        start,
                        end: at + text.len(),
                    });
                }
                KilledElementKind::Image(image) => {
                    let span = self.new_image_span(at + text.len(), image.clone());
                    text.push_str(&span.placeholder);
                    elements.push(image_element(&span));
                    spans.push(span);
                }
            }
            consumed = element.range.end;
        }
        text.push_str(&killed.text[consumed..]);
        let precedes_file_ref = raw_neighbor.is_some_and(|(start, _)| start == at)
            || self
                .elements
                .iter()
                .any(|element| element.kind == InputElementKind::FileRef && element.start == at);
        let ends_with_ref = killed.ends_with_raw_file_ref
            || killed.elements.last().is_some_and(|e| {
                e.range.end == killed.text.len() && matches!(e.kind, KilledElementKind::FileRef)
            });
        if !rejoin
            && ((precedes_file_ref && text.ends_with(|ch: char| !ch.is_whitespace()))
                || (ends_with_ref && right.is_some_and(|ch| !ch.is_whitespace())))
        {
            text.push(' ');
        }
        self.buffer.insert_str(at, &text);
        self.shift_insert(at, text.len());
        self.elements.extend(elements);
        self.elements.sort_by_key(|element| element.start);
        self.image_spans.extend(spans);
        self.image_spans.sort_by_key(|span| span.start);
        self.cursor = at + text.len();
        self.last_kill = Some(killed);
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
        self.delete_edit_range(start, self.cursor, true);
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
        self.delete_edit_range(self.cursor, end, true);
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
        self.image_spans.clear();
        if self.pending_cont.is_none() {
            self.image_counter = 0;
        }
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

    pub fn history(&mut self, delta: i32) -> bool {
        if self.overlay_open() || self.mention_open() || self.history.is_empty() || delta == 0 {
            return false;
        }
        let len = self.history.len();
        match self.hist_idx {
            None => {
                if delta > 0 {
                    return false;
                }
                self.push_history_checkpoint();
                self.hist_draft = Some((
                    self.buffer.clone(),
                    self.elements.clone(),
                    self.image_spans.clone(),
                    self.image_counter,
                ));
                let back = (-delta) as usize;
                self.hist_idx = Some(len.saturating_sub(back).min(len - 1));
            }
            Some(idx) => {
                let next = idx as i32 + delta;
                if next >= len as i32 {
                    self.push_history_checkpoint();
                    self.hist_idx = None;
                    match self.hist_draft.take() {
                        Some((text, elements, spans, image_counter)) => {
                            self.buffer = text;
                            self.elements = elements;
                            self.image_spans = spans;
                            self.image_counter =
                                image_counter.max(image_display_high_water(&self.image_spans));
                        }
                        None => {
                            self.buffer.clear();
                            self.elements.clear();
                            self.image_spans.clear();
                            if self.pending_cont.is_none() {
                                self.image_counter = 0;
                            }
                        }
                    }
                    self.cursor = self.buffer.len();
                    self.slash_dismissed = true;
                    self.mention_dismissed = true;
                    self.undo.last_cursor = self.cursor;
                    return true;
                }
                if idx == 0 && delta < 0 {
                    return false;
                }
                self.push_history_checkpoint();
                self.hist_idx = Some(next.max(0) as usize);
            }
        }
        let Some(idx) = self.hist_idx else {
            return false;
        };
        let Some(line) = self.history.get(idx) else {
            return false;
        };
        self.buffer = line.clone();
        self.elements = draft_elements(&self.buffer, &[]);
        self.image_spans.clear();
        // History replaces the visible line; parked images still belong to this prompt.
        if self.pending_cont.is_none() {
            self.image_counter = 0;
        }
        self.cursor = self.buffer.len();
        self.slash_dismissed = true;
        self.mention_dismissed = true;
        self.undo.last_cursor = self.cursor;
        true
    }

    pub fn submit(&mut self) -> Option<String> {
        self.take_submission().map(|submission| submission.text)
    }

    pub fn image_spans(&self) -> &[ImageSpan] {
        &self.image_spans
    }

    pub(crate) fn image_ranges(&self) -> Vec<(usize, usize)> {
        self.image_spans
            .iter()
            .map(|span| (span.start, span.end))
            .collect()
    }

    pub fn insert_image(&mut self, image: ImageRef) -> bool {
        self.pre_mutate(MutationKind::Replace);
        let at = self.cursor;
        let span = self.new_image_span(at, image);
        self.buffer.insert_str(at, &span.placeholder);
        self.shift_insert(at, span.placeholder.len());
        self.elements.push(image_element(&span));
        self.elements.sort_by_key(|element| element.start);
        self.cursor = span.end;
        self.image_spans.push(span);
        self.image_spans.sort_by_key(|span| span.start);
        self.post_mutate();
        true
    }

    fn new_image_span(&mut self, start: usize, image: ImageRef) -> ImageSpan {
        self.image_counter = self.image_counter.saturating_add(1);
        let placeholder = image_chip_text(self.image_counter);
        ImageSpan {
            id: uuid::Uuid::now_v7().to_string(),
            start,
            end: start + placeholder.len(),
            placeholder,
            image,
        }
    }

    fn submission_command(&self) -> Option<String> {
        if self.slash_dismissed || !self.image_spans.is_empty() {
            return None;
        }
        self.entry_for(&self.buffer).map(|entry| entry.command)
    }

    pub fn has_line_continuation(&self) -> bool {
        let command = self.submission_command();
        split_continuation(command.as_deref().unwrap_or(&self.buffer)).is_some()
    }

    pub fn preview_submission(&self) -> Option<crate::ui::Submission> {
        let line = self
            .submission_command()
            .unwrap_or_else(|| self.buffer.clone());
        if split_continuation(&line).is_some() {
            return None;
        }
        let (text, spans) = match &self.pending_cont {
            Some(prev) => {
                let joined = join_pending_line(prev.clone(), line, self.image_spans.clone());
                (joined.text, joined.image_spans)
            }
            None => (line, self.image_spans.clone()),
        };
        let command_text = command_text_for(&text, &spans);
        Some(crate::ui::Submission {
            text,
            image_spans: spans,
            command_text,
        })
    }

    pub fn take_submission(&mut self) -> Option<crate::ui::Submission> {
        let command = self.submission_command();
        let raw = std::mem::take(&mut self.buffer);
        let line = command.unwrap_or(raw);
        let spans = std::mem::take(&mut self.image_spans);
        self.elements.clear();
        self.cursor = 0;
        self.hist_idx = None;
        self.hist_draft = None;
        self.undo = UndoState::default();

        self.slash_idx = 0;
        self.slash_dismissed = false;
        self.mention_idx = 0;
        self.mention_dismissed = false;

        if let Some(part) = split_continuation(&line) {
            self.push_pending(part, spans);
            return None;
        }

        let (text, spans) = self.join_pending(line, spans);
        let command_text = command_text_for(&text, &spans);
        let recorded = protocol::text_without_image_spans(&text, &spans);
        let recalled = !recorded.trim().is_empty();
        if recalled {
            self.remember(recorded);
        }
        self.last_image_submission = (!spans.is_empty()).then(|| (text.clone(), recalled));
        self.image_counter = 0;
        Some(crate::ui::Submission {
            text,
            image_spans: spans,
            command_text,
        })
    }

    pub fn restore_draft(&mut self, text: &str, spans: &[ImageSpan], image_counter: usize) {
        self.pre_mutate(MutationKind::Replace);
        self.load_draft(text.to_owned(), spans, image_counter);
    }

    pub(crate) fn switch_session_draft(
        &mut self,
        text: &str,
        spans: &[ImageSpan],
        image_counter: usize,
    ) {
        self.undo = UndoState::default();
        self.clear_last_kill();
        self.preferred_col = None;
        self.edit_live();
        self.load_draft(text.to_owned(), spans, image_counter);
    }

    fn load_draft(&mut self, text: String, spans: &[ImageSpan], image_counter: usize) {
        self.elements = draft_elements(&text, spans);
        self.buffer = text;
        self.image_spans = spans.to_vec();
        self.image_counter = image_counter.max(image_display_high_water(spans));
        self.cursor = self.buffer.len();
        self.slash_idx = 0;
        self.slash_dismissed = true;
        self.mention_idx = 0;
        self.mention_dismissed = true;
        self.pending_cont = None;
        self.undo.last_cursor = self.cursor;
    }

    pub fn dismiss_slash(&mut self) {
        self.slash_dismissed = true;
    }

    pub fn dismiss_mention(&mut self) {
        self.mention_dismissed = true;
    }

    pub fn mention_token(&self) -> Option<(usize, usize)> {
        self.mention_span_in_text_segment(self.cursor, mention_token_at)
    }

    fn mention_span_in_text_segment(
        &self,
        at: usize,
        find: fn(&str, usize) -> Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        let image_index = self.image_spans.partition_point(|span| span.end <= at);
        let start = self.image_spans[..image_index]
            .last()
            .map_or(0, |span| span.end);
        let end = self
            .image_spans
            .get(image_index)
            .map_or(self.buffer.len(), |span| span.start);
        if at > end {
            return None;
        }
        let text = self.buffer.get(start..end)?;
        find(text, at - start)
            .map(|(token_start, token_end)| (start + token_start, start + token_end))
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
            .enumerate()
            .filter(|(idx, e)| e.kind == InputElementKind::FileRef && self.file_ref_delimited(*idx))
            .map(|(_, e)| (e.start, e.end))
            .collect()
    }

    pub(crate) fn has_invalid_mention_range(&self) -> bool {
        let command = self.submission_command();
        let line = command.as_deref().unwrap_or(&self.buffer);
        let part = split_continuation(line);
        let line = part.as_deref().unwrap_or(line);
        if let Some(previous) = &self.pending_cont {
            let joined =
                join_pending_line(previous.clone(), line.to_owned(), self.image_spans.clone());
            return invalid_mention_ranges(&joined.text, &joined.image_spans);
        }
        invalid_mention_ranges(line, &self.image_spans)
    }

    /// Return false when a malformed range needs editing before completion.
    pub fn complete_mention(&mut self, path: &str) -> bool {
        let Some((start, end)) = self.mention_token() else {
            return true;
        };
        let Some((range, trailing)) = mention_completion_suffix(&self.buffer[start..end]) else {
            return false;
        };
        let end = end - trailing;
        let after_mention = self.cursor.saturating_sub(end);
        let replacement = encode_quoted_mention(path, range);
        self.pre_mutate(MutationKind::Replace);
        self.shift_delete(start, end);
        self.buffer.replace_range(start..end, &replacement);
        self.shift_insert(start, replacement.len());
        let chip_end = start + replacement.len();
        self.elements.push(InputElement {
            kind: InputElementKind::FileRef,
            start,
            end: chip_end,
        });
        self.elements.sort_by_key(|e| e.start);
        // Trailing space is plain text after Tab/Enter accept.
        self.buffer.insert(chip_end, ' ');
        self.shift_insert(chip_end, 1);
        self.cursor = chip_end + 1 + after_mention;
        self.mention_idx = 0;
        self.mention_dismissed = true;
        self.undo.last_cursor = self.cursor;
        true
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
        let text = text
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        self.load_draft(text, &[], 0);
    }

    pub fn clear(&mut self) {
        if self.is_empty() && self.cursor == 0 && self.image_counter == 0 {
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
        self.image_spans.clear();
        self.image_counter = 0;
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

    pub(crate) fn clear_last_kill(&mut self) {
        self.last_kill = None;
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

    pub(crate) fn has_pending_continuation(&self) -> bool {
        self.pending_cont.is_some()
    }

    pub(crate) fn continuation_text(&self) -> Option<&str> {
        self.pending_cont
            .as_ref()
            .map(|pending| pending.text.as_str())
    }

    pub(crate) fn image_counter(&self) -> usize {
        self.image_counter
    }

    /// Includes a parked continuation so a composer replace does not drop its images.
    pub(crate) fn materialized_draft(&self) -> (String, Vec<ImageSpan>) {
        match &self.pending_cont {
            Some(prev) if self.buffer.is_empty() && self.image_spans.is_empty() => {
                (prev.text.clone(), prev.image_spans.clone())
            }
            Some(prev) => {
                let joined =
                    join_pending_line(prev.clone(), self.buffer.clone(), self.image_spans.clone());
                (joined.text, joined.image_spans)
            }
            None => (self.buffer.clone(), self.image_spans.clone()),
        }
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
        if self.has_pending_continuation() {
            return None;
        }
        slash_completed_command_range(&self.buffer, self.cursor, |cmd| {
            slash_commands().iter().any(|entry| {
                entry.command == cmd && is_builtin_allowed_in_scope(cmd, self.subagent_scope)
            }) || self.skill_slash.iter().any(|entry| entry.command == cmd)
        })
    }

    pub fn set_subagent_scope(&mut self, active: bool) {
        if self.subagent_scope != active {
            self.subagent_scope = active;
            self.clamp_slash_idx();
        }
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

    pub(super) fn prompt_recall(&self, prompt: &str) -> PromptRecall {
        if self.hist_idx.is_some() {
            return PromptRecall::Unavailable;
        }
        if let Some((submitted, recalled)) = &self.last_image_submission {
            if submitted == prompt {
                return if *recalled {
                    PromptRecall::TextWithoutImages
                } else {
                    PromptRecall::ImagesOnly
                };
            }
        } else if self.history.back().is_some_and(|last| last == prompt) {
            return PromptRecall::Text;
        }
        PromptRecall::Unavailable
    }

    pub fn remember(&mut self, prompt: String) {
        if prompt.is_empty() {
            return;
        }
        self.last_image_submission = None;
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
        if self.has_pending_continuation() {
            return Vec::new();
        }
        slash_matches_for_scope(buffer, &self.skill_slash, self.subagent_scope)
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
            image_spans: self.image_spans.clone(),
            image_counter: self.image_counter,
        }
    }

    fn restore(&mut self, entry: UndoEntry) {
        self.buffer = entry.buffer;
        self.cursor = entry.cursor;
        self.pending_cont = entry.pending_cont;
        self.elements = entry.elements;
        self.image_spans = entry.image_spans;
        self.image_counter = entry
            .image_counter
            .max(image_display_high_water(&self.image_spans));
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
        self.reconcile_file_ref();
        self.slash_dismissed = false;
        self.mention_dismissed = element_on_cursor(&self.elements, self.cursor).is_some();
        self.clamp_slash_idx();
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

    fn shift_insert(&mut self, at: usize, len: usize) {
        shift_elements_insert(&mut self.elements, at, len);
        shift_image_spans_insert(&mut self.image_spans, at, len);
    }

    fn shift_delete(&mut self, start: usize, end: usize) {
        shift_elements_delete(&mut self.elements, start, end);
        shift_image_spans_delete(&mut self.image_spans, start, end);
    }

    fn push_pending(&mut self, part: String, spans: Vec<ImageSpan>) {
        match self.pending_cont.take() {
            Some(prev) => {
                let joined = join_pending_line(prev, part, spans);
                self.pending_cont = Some(joined);
            }
            None => {
                self.pending_cont = Some(PendingCont {
                    text: part,
                    image_spans: spans,
                });
            }
        }
    }

    fn join_pending(&mut self, line: String, spans: Vec<ImageSpan>) -> (String, Vec<ImageSpan>) {
        match self.pending_cont.take() {
            Some(prev) => {
                let joined = join_pending_line(prev, line, spans);
                (joined.text, joined.image_spans)
            }
            None => (line, spans),
        }
    }
}

fn image_element(span: &ImageSpan) -> InputElement {
    InputElement {
        kind: InputElementKind::Image {
            id: span.id.clone(),
        },
        start: span.start,
        end: span.end,
    }
}

fn draft_elements(text: &str, spans: &[ImageSpan]) -> Vec<InputElement> {
    let mut elements: Vec<_> = spans.iter().map(image_element).collect();
    let starts = std::iter::once(0).chain(spans.iter().map(|span| span.end));
    let ends = spans
        .iter()
        .map(|span| span.start)
        .chain(std::iter::once(text.len()));
    for (start, end) in starts.zip(ends) {
        if let Some(segment) = text.get(start..end) {
            elements.extend(scan_mentions(segment).filter_map(|mention| {
                (mention.quoted && mention.lines != MentionLines::Invalid).then_some(InputElement {
                    kind: InputElementKind::FileRef,
                    start: start + mention.span.start,
                    end: start + mention.span.end,
                })
            }));
        }
    }
    elements.sort_by_key(|element| element.start);
    elements
}

/// Return the validated line suffix and how many trailing bytes belong to the message.
fn mention_completion_suffix(token: &str) -> Option<(&str, usize)> {
    let rest = token.strip_prefix('@').unwrap_or(token);
    if let Some(quoted) = rest.strip_prefix('"') {
        let (_, tail) = parse_quoted_path(quoted)?;
        let tail = tail.unwrap_or_default();
        let Some(suffix) = tail.strip_prefix(':') else {
            if suspect_range_tail(tail) {
                return None;
            }
            return Some(("", tail.len()));
        };
        let len = line_range_prefix_len(suffix);
        return match parse_line_suffix(&suffix[..len]) {
            Some(MentionLines::Inclusive { .. }) => Some((&tail[..1 + len], suffix.len() - len)),
            _ => None,
        };
    }
    if invalid_bare_range(rest) {
        return None;
    }
    let path = super::file_mentions::mention_filter_needle(token);
    Some((rest.strip_prefix(path).unwrap_or(""), 0))
}

fn line_range_prefix_len(suffix: &str) -> usize {
    suffix
        .bytes()
        .take_while(|b| b.is_ascii_digit() || matches!(b, b'L' | b'-'))
        .count()
}

fn quoted_tail(token: &str) -> Option<&str> {
    parse_quoted_path(token.strip_prefix("@\"")?)?.1
}

fn starts_line_number(text: &str) -> bool {
    let text = text.trim_start();
    let number = text
        .strip_prefix(['L', 'l', '\u{ff2c}', '\u{ff4c}'])
        .unwrap_or(text);
    number.is_empty()
        || number.starts_with(|ch: char| ch.is_numeric() || matches!(ch, '-' | '\u{ff0d}'))
}

fn extends_single_line(tail: &str, text: &str) -> bool {
    tail.starts_with(':')
        && !tail.contains('-')
        && text.strip_prefix('-').is_some_and(starts_line_number)
}

// A fullwidth colon or a missing colon after a quoted path must not turn
// likely line numbers into ordinary prose during completion.
fn suspect_range_tail(tail: &str) -> bool {
    !tail.is_empty() && starts_line_number(tail.strip_prefix('：').unwrap_or(tail))
}

fn invalid_bare_range(token: &str) -> bool {
    if token
        .rsplit_once('：')
        .is_some_and(|(path, suffix)| !path.is_empty() && starts_line_number(suffix))
    {
        return true;
    }
    let Some((_, suffix)) = token.rsplit_once(':').filter(|(path, _)| !path.is_empty()) else {
        return false;
    };
    // A rejected continuation keeps its backslash in the editable draft.
    // Validate the range even when queued text follows it.
    let range = suffix.split_once('\\').map_or(suffix, |(part, _)| part);
    parse_line_suffix(range) == Some(MentionLines::Invalid)
        || (range.contains('l')
            && range.bytes().any(|b| b.is_ascii_digit())
            && range
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'L' | b'l' | b'-')))
}

pub(super) fn invalid_mention_ranges(text: &str, spans: &[ImageSpan]) -> bool {
    // Images delimit text segments in the attachment resolver.
    let starts = std::iter::once(0).chain(spans.iter().map(|s| s.end));
    let ends = spans
        .iter()
        .map(|s| s.start)
        .chain(std::iter::once(text.len()));
    starts
        .zip(ends)
        .any(|(start, end)| text.get(start..end).is_some_and(invalid_mention_range))
}

fn invalid_mention_range(text: &str) -> bool {
    if !text.contains('@') {
        return false;
    }
    // The protocol intentionally skips malformed quoted tokens. Catch those
    // before sending, even after the file picker has been dismissed.
    if scan_mentions(text)
        .any(|m| m.lines == MentionLines::Invalid || (!m.quoted && invalid_bare_range(&m.path)))
    {
        return true;
    }
    text.match_indices("@\"").any(|(start, _)| {
        if start > 0 && !text[..start].ends_with(char::is_whitespace) {
            return false;
        }
        let Some(tail) = quoted_tail(&text[start..]) else {
            return false;
        };
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let tail = &tail[..end];
        !tail.is_empty()
            && !matches!(
                tail.strip_prefix(':').and_then(parse_line_suffix),
                Some(MentionLines::Inclusive { .. })
            )
    })
}

/// The text is already in the buffer, but the chip still has its pre-edit span.
/// None leaves invalid input untouched. Some(0) separates ordinary prose.
fn appended_range_len(buffer: &str, chip: &InputElement, text: &str) -> Option<usize> {
    let token = &buffer[chip.start..chip.end];
    let tail = quoted_tail(token)?;
    if tail.is_empty() && !text.starts_with(':') {
        if text.strip_prefix('：').is_some_and(starts_line_number) {
            return None;
        }
        return Some(0);
    }
    let len = match text.strip_prefix(':') {
        Some(suffix) => 1 + line_range_prefix_len(suffix),
        None => line_range_prefix_len(text),
    };
    let complete = tail
        .strip_prefix(':')
        .is_some_and(|s| matches!(parse_line_suffix(s), Some(MentionLines::Inclusive { .. })));
    // "-8 explain" can extend :3, but "2 questions" after :3-8 is prose.
    if complete && !extends_single_line(tail, text) && (len < text.len() || text.starts_with(':')) {
        return Some(0);
    }
    let suffix = buffer[chip.end - tail.len()..chip.end + len].strip_prefix(':')?;
    if len == text.len()
        && (suffix.is_empty() || suffix.ends_with(['-', 'L']))
        && is_partial_line_range(suffix)
    {
        return Some(len);
    }
    matches!(
        parse_line_suffix(suffix),
        Some(MentionLines::Inclusive { .. })
    )
    .then_some(len)
}

fn is_partial_line_range(suffix: &str) -> bool {
    if let Some((start, end)) = suffix.split_once('-') {
        let start = start.strip_prefix('L').unwrap_or(start);
        return !start.is_empty()
            && start.bytes().all(|b| b.is_ascii_digit())
            && is_partial_line_range_part(end);
    }
    is_partial_line_range_part(suffix)
}

fn is_partial_line_range_part(part: &str) -> bool {
    part.strip_prefix('L')
        .unwrap_or(part)
        .bytes()
        .all(|byte| byte.is_ascii_digit())
}

fn parsed_mention_span_at(buffer: &str, cursor: usize) -> Option<(usize, usize)> {
    let start = buffer
        .get(..cursor)?
        .rfind(['\r', '\n'])
        .map_or(0, |offset| offset + 1);
    let end = buffer
        .get(cursor..)?
        .find(['\r', '\n'])
        .map_or(buffer.len(), |offset| cursor + offset);
    let mention = scan_mentions(&buffer[start..end]).find(|mention| {
        mention.span.start <= cursor - start && cursor - start <= mention.span.end
    })?;
    Some((start + mention.span.start, start + mention.span.end))
}

fn quoted_mention_at(buffer: &str, cursor: usize) -> Option<(usize, usize)> {
    let before = buffer.get(..cursor)?;
    let line_start = before.rfind(['\r', '\n']).map_or(0, |offset| offset + 1);
    let end = buffer[cursor..]
        .find(['\r', '\n'])
        .map_or(buffer.len(), |offset| cursor + offset);
    let (offset, _) = before[line_start..]
        .rmatch_indices("@\"")
        .find(|(offset, _)| {
            *offset == 0 || prev_char(before, line_start + offset).is_some_and(char::is_whitespace)
        })?;
    let start = line_start + offset;
    let (_, tail) = parse_quoted_path(&buffer[start + 2..end])?;
    let token_end = tail.map_or(end, |tail| {
        end - tail.len() + tail.find(char::is_whitespace).unwrap_or(tail.len())
    });
    (cursor <= token_end).then_some((start, token_end))
}

fn mention_token_at(buffer: &str, cursor: usize) -> Option<(usize, usize)> {
    if let Some(span) =
        parsed_mention_span_at(buffer, cursor).or_else(|| quoted_mention_at(buffer, cursor))
    {
        return Some(span);
    }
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

fn shift_image_spans_insert(spans: &mut [ImageSpan], at: usize, len: usize) {
    if len == 0 {
        return;
    }
    for span in spans {
        if span.start >= at {
            span.start += len;
            span.end += len;
        } else if span.end > at {
            span.end += len;
        }
    }
}

fn shift_image_spans_delete(spans: &mut Vec<ImageSpan>, start: usize, end: usize) {
    if end <= start {
        return;
    }
    let len = end - start;
    spans.retain_mut(|span| {
        if span.end <= start {
            true
        } else if span.start >= end {
            span.start -= len;
            span.end -= len;
            true
        } else {
            false
        }
    });
}

fn join_pending_line(
    mut prev: PendingCont,
    line: String,
    mut spans: Vec<ImageSpan>,
) -> PendingCont {
    let prefix = prev.text.len().saturating_add(1);
    if protocol::try_shift_image_spans(&mut spans, prefix).is_ok() {
        prev.image_spans.append(&mut spans);
    }
    prev.text.push('\n');
    prev.text.push_str(&line);
    prev
}

fn command_text_for(text: &str, spans: &[ImageSpan]) -> String {
    let mut out = text.to_string();
    for span in spans.iter().rev() {
        if span.start > span.end || span.end > out.len() {
            continue;
        }
        if !out.is_char_boundary(span.start) || !out.is_char_boundary(span.end) {
            continue;
        }
        out.replace_range(span.start..span.end, "");
        collapse_meeting_whitespace(&mut out, span.start);
    }
    // A slash on a continuation line stays literal even when removing images
    // leaves the first line empty. Both command parsers respect leading newlines.
    out.trim_end()
        .trim_start_matches(inline_whitespace)
        .to_owned()
}

fn inline_whitespace(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\n' | '\r')
}

fn collapse_meeting_whitespace(text: &mut String, at: usize) {
    let at = at.min(text.len());
    if !text.is_char_boundary(at) {
        return;
    }
    let mut left = at;
    while left > 0 {
        let ch = match text[..left].chars().next_back() {
            Some(ch) => ch,
            None => break,
        };
        if !inline_whitespace(ch) {
            break;
        }
        left -= ch.len_utf8();
    }
    let mut right = at;
    while right < text.len() {
        let ch = match text[right..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if !inline_whitespace(ch) {
            break;
        }
        right += ch.len_utf8();
    }
    if left < at && right > at {
        text.replace_range(left..right, " ");
    }
}

pub(crate) fn image_paths_from_paste(
    paste: &str,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    let segments = split_paste_segments(paste)?;
    let mut paths = Vec::with_capacity(segments.len());
    for segment in &segments {
        let path = resolve_pasted_segment(segment, cwd, home)?;
        if !sniff_image_leaf(&path) {
            return None;
        }
        paths.push(path);
    }
    Some(paths)
}

fn split_paste_segments(paste: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut rest = paste;
    loop {
        rest = trim_start_whitespace(rest);
        if rest.is_empty() {
            break;
        }
        let (segment, next) = take_paste_segment(rest)?;
        if segment.is_empty() {
            return None;
        }
        segments.push(segment);
        rest = next;
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

fn trim_start_whitespace(text: &str) -> &str {
    let mut start = 0usize;
    for ch in text.chars() {
        if !ch.is_whitespace() {
            break;
        }
        start += ch.len_utf8();
    }
    &text[start..]
}

fn take_paste_segment(input: &str) -> Option<(String, &str)> {
    let first = input.chars().next()?;
    if first == '"' || first == '\'' {
        return take_quoted_segment(input, first);
    }
    let mut end = 0usize;
    for ch in input.chars() {
        if ch.is_whitespace() {
            break;
        }
        if ch == '"' || ch == '\'' {
            return None;
        }
        end += ch.len_utf8();
    }
    Some((input[..end].to_string(), &input[end..]))
}

fn take_quoted_segment(input: &str, quote: char) -> Option<(String, &str)> {
    let mut buf = String::new();
    let mut consumed = quote.len_utf8();
    let mut closed = false;
    for ch in input[quote.len_utf8()..].chars() {
        consumed += ch.len_utf8();
        if ch == quote {
            closed = true;
            break;
        }
        if ch == '"' || ch == '\'' {
            return None;
        }
        buf.push(ch);
    }
    if !closed {
        return None;
    }
    let next = &input[consumed..];
    match next.chars().next() {
        Some(ch) if !ch.is_whitespace() => None,
        _ => Some((buf, next)),
    }
}

fn resolve_pasted_segment(segment: &str, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = file_url_to_path(segment) {
        return Some(path);
    }
    let expanded = expand_tilde(segment, home)?;
    if expanded.is_absolute() {
        Some(expanded)
    } else {
        Some(cwd.join(expanded))
    }
}

fn file_url_to_path(segment: &str) -> Option<PathBuf> {
    if !segment.starts_with("file:") {
        return None;
    }
    let parsed = url::Url::parse(segment).ok()?;
    if parsed.scheme() != "file" {
        return None;
    }
    match parsed.host_str() {
        None => {}
        Some(host) if host.eq_ignore_ascii_case("localhost") => {}
        Some(_) => return None,
    }
    parsed.to_file_path().ok()
}

fn expand_tilde(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    if path == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = path.strip_prefix("~/") {
        let dir = home?;
        return Some(dir.join(rest));
    }
    Some(PathBuf::from(path))
}

fn sniff_image_leaf(path: &Path) -> bool {
    let mut file = match open_leaf_nofollow(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut buf = [0u8; 12];
    let read = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    image_magic(&buf[..read])
}

fn image_magic(input: &[u8]) -> bool {
    if input.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    if input.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    if input.starts_with(b"GIF87a") || input.starts_with(b"GIF89a") {
        return true;
    }
    input.len() >= 12 && input.starts_with(b"RIFF") && &input[8..12] == b"WEBP"
}

fn open_leaf_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nofollow_flags() | nonblock_flag())
            .open(path)?;
        let opened = file.metadata()?;
        if !opened.file_type().is_file() {
            drop(file);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        // A FIFO open can block; drop O_NONBLOCK only after fstat says regular.
        clear_nonblock(file.as_raw_fd())?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "nofollow open is unsupported",
        ))
    }
}

#[cfg(unix)]
fn nofollow_flags() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0x20000 | 0x80000
    }
    #[cfg(not(target_os = "linux"))]
    {
        0x100 | 0x01000000
    }
}

#[cfg(unix)]
fn nonblock_flag() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0x800
    }
    #[cfg(not(target_os = "linux"))]
    {
        0x4
    }
}

#[cfg(unix)]
fn clear_nonblock(fd: i32) -> std::io::Result<()> {
    let flags = unsafe { fcntl(fd, 3, 0) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let cleared = flags & !nonblock_flag();
    if cleared != flags {
        let rc = unsafe { fcntl(fd, 4, cleared) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
extern "C" {
    fn fcntl(fd: i32, cmd: i32, arg: i32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{parse_input, ParsedInput, SlashCommand};
    use crate::ui::SessionView;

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
    fn paste_normalizes_cr_and_crlf_to_newlines() {
        let mut box_ = InputBox::default();
        box_.insert_str("a\r\nb\rc\nd\u{1b}!");
        assert_eq!(box_.buffer(), "a\nb\nc\nd!");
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
        box_.select_slash(slash_index(&box_, "/permissions"));
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/permissions")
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
            Some("/reload")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/rename")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/review")
        );
        box_.move_slash(1);
        assert_eq!(
            box_.selected_slash().as_ref().map(|e| e.command()),
            Some("/worktree")
        );
        box_.move_slash(-1);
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
    fn yank_delimits_whole_typed_and_recalled_file_mentions() {
        for recalled in [false, true] {
            let mut box_ = InputBox::default();
            box_.insert_str("read\u{2003}@src/日本.rs:02-04");
            if recalled {
                box_.submit().unwrap();
                assert!(box_.history(-1));
            }
            box_.kill_word_backward();
            box_.set_text("leftright");
            box_.cursor = "left".len();
            box_.yank();
            assert_eq!(box_.buffer(), "left @src/日本.rs:02-04 right");
        }
    }

    #[test]
    fn yank_preserves_existing_raw_file_mentions_at_either_edge() {
        let mut box_ = InputBox::default();
        box_.insert_str("word");
        box_.kill_word_backward();
        for (target, cursor, expected) in [
            ("@a.rs:2", 7, "@a.rs:2 word"),
            ("@a.rs:2", 0, "word @a.rs:2"),
            ("@a.rs:bad,", 0, "word @a.rs:bad,"),
            ("@a.rs:2", 3, "@a.wordrs:2"),
            ("user@a.rs", 4, "userword@a.rs"),
            ("@", 1, "@word"),
        ] {
            box_.clear();
            box_.insert_str(target);
            box_.cursor = cursor;
            box_.yank();
            assert_eq!(box_.buffer(), expected);
        }
    }

    #[test]
    fn yank_keeps_partial_tokens_literal_and_rejoins_them_at_the_cut() {
        for (source, cursor, kill_prefix, fragment) in [
            ("@src.rs:2-4", 7, true, "@src.rs"),
            ("@src.rs:2-4", 7, false, ":2-4"),
            ("user@src.rs", 4, false, "@src.rs"),
            ("user@src.rs", 4, true, "user"),
            ("@", 1, true, "@"),
        ] {
            let mut box_ = InputBox::default();
            box_.insert_str(source);
            box_.cursor = cursor;
            if kill_prefix {
                box_.kill_to_line_start();
            } else {
                box_.kill_to_line_end();
            }
            box_.yank();
            assert_eq!(box_.buffer(), source);
            assert!(box_.undo());
            box_.yank();
            assert_eq!(box_.buffer(), source);
            box_.set_text("xy");
            box_.move_left();
            box_.yank();
            assert_eq!(box_.buffer(), format!("x{fragment}y"));
        }
    }

    #[test]
    fn yank_preserves_raw_mentions_and_real_images_in_one_kill() {
        let mut box_ = InputBox::default();
        box_.insert_str("@a:3\t");
        let image = image_ref("/tmp/a.png");
        box_.insert_image(image.clone());
        box_.insert_str(" [Image #9] @b:2-4");
        box_.kill_to_line_start();
        box_.insert_str("xy");
        box_.move_left();
        box_.yank();
        assert_eq!(box_.buffer(), "x @a:3\t[Image #2] [Image #9] @b:2-4 y");
        let spans = box_.image_spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].image, image);
        assert!(protocol::validate_image_spans(box_.buffer(), spans).is_ok());
    }

    #[test]
    fn yank_delimits_a_raw_file_mention_followed_by_an_image() {
        let mut box_ = InputBox::default();
        box_.insert_str("@file");
        box_.insert_image(image_ref("/tmp/a.png"));
        box_.kill_to_line_start();
        box_.insert_str("prefix");
        box_.yank();
        assert_eq!(box_.buffer(), "prefix @file[Image #2]");
        assert!(protocol::validate_image_spans(box_.buffer(), box_.image_spans()).is_ok());
    }

    #[test]
    fn yank_keeps_a_quoted_token_overlapping_an_image_literal() {
        let mut box_ = InputBox::default();
        box_.insert_str(r#"@"design"#);
        box_.insert_image(image_ref("/tmp/a.png"));
        box_.insert_str(r#" notes.md""#);
        box_.kill_to_line_start();
        box_.insert_str("prefix");
        box_.yank();
        assert_eq!(box_.buffer(), r#"prefix@"design[Image #2] notes.md""#);
        assert!(protocol::validate_image_spans(box_.buffer(), box_.image_spans()).is_ok());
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
    fn can_complete_an_unfinished_quoted_path_with_spaces() {
        let mut box_ = InputBox::default();
        box_.insert_str(r#"Review @"docs/design notes"#);
        assert!(box_.mention_open());
        assert_eq!(
            box_.mention_token(),
            Some(("Review ".len(), box_.buffer().len()))
        );
        box_.complete_mention("docs/design notes.md");
        assert_eq!(box_.buffer(), r#"Review @"docs/design notes.md" "#);
    }

    #[test]
    fn complete_mention_appends_trailing_space_outside_file_ref() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let chip = "@\"src/main.rs\"";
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
        assert_eq!(box_.buffer(), "@\"src/main.rs\" ");
        assert!(!box_.mention_open());
        assert!(!box_.overlay_open());
        box_.backspace();
        assert_eq!(box_.buffer(), "@\"src/main.rs\"");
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
        let chip_end = "@\"src/main.rs\"".len();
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
        let first = "@\"src/main.rs\"".len();
        assert_eq!(box_.file_ref_ranges(), vec![(0, first)]);
        assert_eq!(box_.buffer(), "@\"src/main.rs\" ");
        box_.insert_str("@b");
        box_.complete_mention("b.rs");
        let second_start = "@\"src/main.rs\" ".len();
        let second_end = second_start + "@\"b.rs\"".len();
        assert_eq!(
            box_.file_ref_ranges(),
            vec![(0, first), (second_start, second_end)]
        );
        assert!(!box_.mention_open());
        box_.backspace();
        box_.backspace();
        assert_eq!(box_.buffer(), "@\"src/main.rs\" ");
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
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@\"src/main.rs\"".len())]);
    }

    #[test]
    fn delete_on_dismissed_chip_removes_whole_token() {
        let mut box_ = InputBox::default();
        box_.insert_str("see @src");
        box_.complete_mention("src/main.rs");
        assert_eq!(box_.buffer(), "see @\"src/main.rs\" ");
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
    fn quoted_mention_boundary_typing_after_chip_undoes_as_one_edit() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        box_.backspace();
        let chip = r#"@"src/main.rs""#;
        for ch in "explain".chars() {
            box_.insert(ch);
        }
        assert_eq!(box_.buffer(), format!("{chip} explain"));
        assert_eq!(box_.cursor(), box_.buffer().len());
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip.len())]);
        assert!(box_.undo());
        assert_eq!(box_.buffer(), chip);
        assert_eq!(box_.cursor(), chip.len());
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip.len())]);
    }

    #[test]
    fn quoted_mention_boundary_paste_before_chip_undoes_with_its_separator() {
        let chip = r#"@"design notes.md":L3-L8"#;
        for (paste, prefix) in [("review this", "review this "), ("review\n", "review\n")] {
            let mut box_ = InputBox::default();
            box_.set_text(chip);
            box_.move_home();
            box_.insert_str(paste);
            assert_eq!(box_.buffer(), format!("{prefix}{chip}"));
            assert_eq!(box_.cursor(), paste.len());
            assert_eq!(
                box_.file_ref_ranges(),
                vec![(prefix.len(), prefix.len() + chip.len())]
            );
            assert!(box_.undo());
            assert_eq!(box_.buffer(), chip);
            assert_eq!(box_.cursor(), 0);
            assert_eq!(box_.file_ref_ranges(), vec![(0, chip.len())]);
        }
    }

    #[test]
    fn quoted_mention_boundary_keeps_partial_and_complete_ranges_while_typing() {
        for range in [":L3-L8", ":3-8"] {
            let mut box_ = InputBox::default();
            box_.insert_str("@src");
            box_.complete_mention("src/main.rs");
            box_.move_left();
            let chip = r#"@"src/main.rs""#;
            for (i, ch) in range.char_indices() {
                box_.insert(ch);
                let typed = &range[..i + ch.len_utf8()];
                assert_eq!(box_.buffer(), format!("{chip}{typed} "));
                assert_eq!(box_.cursor(), chip.len() + typed.len());
                assert_eq!(box_.file_ref_ranges(), vec![(0, box_.cursor())]);
            }
            box_.insert('!');
            assert_eq!(box_.buffer(), format!("{chip}{range} ! "));
            let mention = scan_mentions(box_.buffer()).next().unwrap();
            assert_eq!(mention.lines, MentionLines::Inclusive { start: 3, end: 8 });
            assert_eq!(box_.file_ref_ranges(), vec![(0, mention.span.end)]);
        }
    }

    #[test]
    fn quoted_mention_boundary_pasted_range_stays_attached_before_prose() {
        let chip = r#"@"notes.md""#;
        for (paste, expected) in [
            (":3-8 explain", ":3-8 explain"),
            (":3-8,explain", ":3-8 ,explain"),
            (":3-8: explain", ":3-8 : explain"),
        ] {
            let mut box_ = InputBox::default();
            box_.set_text(chip);
            box_.insert_str(paste);
            assert_eq!(box_.buffer(), format!("{chip}{expected}"));
            let mention = scan_mentions(box_.buffer()).next().unwrap();
            assert_eq!(mention.lines, MentionLines::Inclusive { start: 3, end: 8 });
            assert_eq!(box_.file_ref_ranges(), vec![(0, mention.span.end)]);
        }
    }

    #[test]
    fn quoted_mention_boundary_numeric_prose_does_not_extend_a_range() {
        let chip = r#"@"notes.md":3-8"#;
        let mut box_ = InputBox::default();
        box_.set_text(chip);
        box_.insert_str("2 questions");
        assert_eq!(box_.buffer(), format!("{chip} 2 questions"));
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip.len())]);
        let mention = scan_mentions(box_.buffer()).next().unwrap();
        assert_eq!(mention.lines, MentionLines::Inclusive { start: 3, end: 8 });
    }

    #[test]
    fn removing_a_space_extends_only_a_single_line_into_a_range() {
        let mut box_ = InputBox::default();
        for (token, expected) in [
            (r#"@"example.txt":3"#, r#"@"example.txt":3-8 explain"#),
            (r#"@"example.txt":3-4"#, r#"@"example.txt":3-4 -8 explain"#),
        ] {
            box_.set_text(&format!("{token} -8 explain"));
            box_.place_cursor(token.len());
            box_.delete();
            assert_eq!(box_.buffer(), expected);
            let mention = scan_mentions(expected).next().unwrap();
            assert_eq!(box_.file_ref_ranges(), [(0, mention.span.end)]);
        }
    }

    #[test]
    fn typing_after_file_ref_without_range_is_plain_text() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let chip = "@\"src/main.rs\"".len();
        box_.insert('x');
        assert_eq!(box_.buffer(), "@\"src/main.rs\" x");
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip)]);
        box_.backspace();
        assert_eq!(box_.buffer(), "@\"src/main.rs\" ");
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
        assert_eq!(box_.buffer(), "@\"src/a.rs\":2-3 ");
        assert_eq!(box_.cursor(), "@\"src/a.rs\":2-3 ".len());
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@\"src/a.rs\":2-3".len())]);
        assert!(!box_.mention_open());
    }

    #[test]
    fn recalled_bare_text_stays_editable_next_to_a_quoted_reference() {
        let mut box_ = InputBox::default();
        let prompt = r#"@"docs/design notes.md" ask @alice"#;
        box_.insert_str(prompt);
        assert_eq!(box_.take_submission().unwrap().text, prompt);
        assert!(box_.history(-1));
        assert_eq!(box_.file_ref_ranges(), [(0, prompt.find(" ask").unwrap())]);
        box_.backspace();
        assert_eq!(box_.buffer(), prompt.strip_suffix('e').unwrap());
    }

    #[test]
    fn completed_mention_survives_history_yank_and_queue_edit() {
        let mut box_ = InputBox::default();
        box_.insert_str("@design:L3-L8");
        box_.complete_mention("docs/design notes.md");
        let file_ref_ranges = box_.file_ref_ranges();
        let submission = box_.take_submission().unwrap();
        let submitted_text = submission.text;
        assert_eq!(submitted_text, r#"@"docs/design notes.md":L3-L8 "#);
        assert_eq!(file_ref_ranges, vec![(0, submitted_text.len() - 1)]);
        assert!(box_.history(-1));
        assert_eq!(box_.buffer(), submitted_text);
        assert_eq!(box_.file_ref_ranges(), file_ref_ranges);

        box_.move_left();
        box_.kill_word_backward();
        assert_eq!(box_.buffer(), " ");
        box_.yank();
        assert_eq!(box_.buffer(), submitted_text);
        assert_eq!(box_.file_ref_ranges(), file_ref_ranges);
        assert!(box_.undo());
        assert_eq!(box_.buffer(), " ");
        assert!(box_.undo());
        assert_eq!(box_.file_ref_ranges(), file_ref_ranges);

        let quoted = submitted_text.trim_end();
        let queued = format!("[Image #1]{quoted}[Image #2]");
        let original_image_spans: Vec<_> = ["[Image #1]", "[Image #2]"]
            .into_iter()
            .map(|placeholder| {
                let start = queued.find(placeholder).unwrap();
                ImageSpan {
                    id: placeholder.into(),
                    start,
                    end: start + placeholder.len(),
                    placeholder: placeholder.into(),
                    image: image_ref("/tmp/a.png"),
                }
            })
            .collect();
        protocol::validate_image_spans(&queued, &original_image_spans).unwrap();
        box_.restore_draft(&queued, &original_image_spans, 2);
        let restored_image_spans = box_.image_spans();
        assert_eq!(restored_image_spans, original_image_spans);
        let start = original_image_spans[0].end;
        let end = original_image_spans[1].start;
        assert_eq!(box_.file_ref_ranges(), vec![(start, end)]);
        box_.move_left();
        assert_eq!(box_.cursor(), end);
        box_.move_left();
        assert_eq!(box_.cursor(), start);
        let submission = box_.take_submission().unwrap();
        assert_eq!(submission.text, queued);
        assert_eq!(submission.image_spans, original_image_spans);
    }

    #[test]
    fn exact_mention_spans_round_trip_for_each_path_spelling() {
        use protocol::file_mention::{scan_mentions, MentionLines};

        for (path, token) in [
            ("docs/design notes.md", r#"@"docs/design notes.md""#),
            (r#"docs/a"b.md"#, r#"@"docs/a\"b.md""#),
            (r"a\b.rs", r#"@"a\\b.rs""#),
            ("日本語.md", r#"@"日本語.md""#),
            ("notes:3", r#"@"notes:3""#),
        ] {
            let mut box_ = InputBox::default();
            box_.insert_str("Café @find");
            box_.complete_mention(path);
            let text = format!("Café {token} ");
            assert_eq!(box_.buffer(), text);
            for suffix in ["", ":3", ":L3-L8", ":3-L8", ":L3-8"] {
                box_.set_text(&text);
                box_.move_left();
                for ch in suffix.chars() {
                    box_.insert(ch);
                    assert!(!box_.mention_open());
                }
                let start = "Café ".len();
                let end = start + token.len() + suffix.len();
                assert_eq!(box_.file_ref_ranges(), vec![(start, end)]);
                let mention = scan_mentions(box_.buffer()).next().unwrap();
                assert_eq!(mention.span, start..end);
                assert_eq!(mention.path, path);
                assert_ne!(mention.lines, MentionLines::Invalid);
            }
            box_.set_text(&text);
            box_.move_left();
            box_.insert_str(r#""other":3"#);
            let start = "Café ".len();
            assert_eq!(box_.file_ref_ranges(), vec![(start, start + token.len())]);
        }
    }

    #[test]
    fn complete_mention_keeps_single_line_range() {
        let mut box_ = InputBox::default();
        box_.insert_str("@lib.rs:10");
        box_.complete_mention("lib.rs");
        assert_eq!(box_.buffer(), "@\"lib.rs\":10 ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, r#"@"lib.rs":10"#.len())]);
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
        assert_eq!(box_.buffer(), "@\"src/a.rs\":2-3 ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@\"src/a.rs\":2-3".len())]);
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
        assert_eq!(box_.buffer(), "@\"a.rs\":2 @\"b.rs\" ");
        let second_start = "@\"a.rs\":2 ".len();
        assert_eq!(
            box_.file_ref_ranges(),
            vec![
                (0, "@\"a.rs\":2".len()),
                (second_start, second_start + "@\"b.rs\"".len())
            ]
        );
    }

    #[test]
    fn restored_file_ref_range_grows_at_image_boundary() {
        let mut box_ = InputBox::default();
        let chip = r#"@"notes.md""#;
        let placeholder = "[Image #1]";
        let draft = format!("{chip}{placeholder}");
        let mut image = ImageSpan {
            id: "image".into(),
            start: chip.len(),
            end: draft.len(),
            placeholder: placeholder.into(),
            image: image_ref("/tmp/a.png"),
        };
        box_.restore_draft(&draft, &[image.clone()], 1);
        box_.move_left();
        assert_eq!(box_.cursor(), chip.len());
        let range = ":L3-L8";
        for ch in range.chars() {
            box_.insert(ch);
        }
        image.start += range.len();
        image.end += range.len();
        assert_eq!(box_.buffer(), format!("{chip}{range}{placeholder}"));
        assert_eq!(box_.file_ref_ranges(), vec![(0, image.start)]);
        assert_eq!(box_.image_spans(), vec![image.clone()]);
        box_.backspace();
        assert_eq!(box_.buffer(), placeholder);
        assert!(box_.file_ref_ranges().is_empty());
        image.start = 0;
        image.end = placeholder.len();
        assert_eq!(box_.image_spans(), vec![image]);
    }

    #[test]
    fn final_range_validation_checks_parked_text_without_joining_across_images() {
        let mut box_ = InputBox::default();
        box_.insert_image(image_ref("/tmp/a.png"));
        let spans = box_.image_spans.clone();
        for (token, invalid) in [
            ("@example.txt:8-3", true),
            (r#"@"example.txt":3-8"#, false),
            ("@example.txt:3-8", false),
        ] {
            box_.clear();
            box_.push_pending(format!("[Image #1]{token}"), spans.clone());
            box_.insert_str("explain");
            assert_eq!(box_.has_invalid_mention_range(), invalid, "{token}");
            assert_eq!(box_.buffer(), "explain");
        }
    }

    #[test]
    fn range_validation_preserves_colons_inside_filenames() {
        let mut box_ = InputBox::default();
        for path in [
            r#"@"notes：3-8""#,
            r#"@"notes:8-3""#,
            "@notes:foo",
            "@notes:l",
        ] {
            box_.set_text(path);
            assert!(!box_.has_invalid_mention_range(), "{path}");
        }
        for token in ["@notes:l3-l8", "@notes：3-8", "@notes：\u{ff13}-\u{ff18}"] {
            box_.set_text(token);
            assert!(box_.has_invalid_mention_range(), "{token}");
        }
    }

    #[test]
    fn pasting_a_correction_restores_the_highlight_and_keeps_later_references() {
        let mut box_ = InputBox::default();
        let chip = r#"@"example.txt""#;
        let other = r#"@"other.txt""#;
        box_.set_text(&format!("{chip} {other}"));
        box_.place_cursor(chip.len());
        box_.insert_str(":-8");
        assert!(box_.has_invalid_mention_range());
        assert_eq!(box_.file_ref_ranges().len(), 1);
        box_.place_cursor(chip.len() + 1);
        box_.insert_str("3");
        let token = format!("{chip}:3-8");
        assert_eq!(box_.buffer(), format!("{token} {other}"));
        assert_eq!(box_.cursor(), token.len());
        assert_eq!(
            box_.file_ref_ranges(),
            [(0, token.len()), (token.len() + 1, box_.buffer().len())]
        );
        assert!(!box_.has_invalid_mention_range());
        assert!(box_.undo());
        assert!(box_.has_invalid_mention_range());
        assert_eq!(box_.file_ref_ranges().len(), 1);
    }

    #[test]
    fn correcting_a_malformed_suffix_recalculates_the_chip_before_an_image() {
        let mut box_ = InputBox::default();
        let chip = r#"@"example.txt""#;
        box_.set_text(chip);
        box_.insert_image(image_ref("/tmp/a.png"));
        box_.move_left();
        box_.insert_str("::3-8");
        assert!(box_.has_invalid_mention_range());
        box_.place_cursor(chip.len());
        box_.delete();
        let token = format!("{chip}:3-8");
        assert_eq!(box_.file_ref_ranges(), [(0, token.len())]);
        assert_eq!(box_.image_spans()[0].start, token.len());
        assert!(!box_.has_invalid_mention_range());
        assert!(box_.undo());
        assert!(box_.has_invalid_mention_range());
        assert!(box_.redo());
        assert_eq!(box_.file_ref_ranges(), [(0, token.len())]);
        assert!(protocol::validate_image_spans(box_.buffer(), box_.image_spans()).is_ok());
    }

    #[test]
    fn deleting_a_separator_after_a_file_keeps_prose_separate_but_ranges_editable() {
        let mut box_ = InputBox::default();
        let chip = r#"@"notes.md""#;
        box_.set_text(&format!("{chip} explain"));
        box_.place_cursor(chip.len());
        box_.delete();
        assert_eq!(box_.buffer(), format!("{chip} explain"));
        assert_eq!(box_.cursor(), chip.len() + 1);
        box_.delete();
        assert_eq!(box_.buffer(), format!("{chip} xplain"));

        box_.set_text(chip);
        box_.insert_str("::l3-l8");
        box_.place_cursor(chip.len());
        box_.delete();
        assert_eq!(box_.buffer(), format!("{chip}:l3-l8"));
        assert!(box_.has_invalid_mention_range());
    }

    #[test]
    fn colon_at_shared_file_ref_boundary_does_not_grow_previous() {
        let mut box_ = InputBox::default();
        box_.insert_str("@a.rs");
        box_.complete_mention("a.rs");
        box_.insert_str("@b.rs");
        box_.complete_mention("b.rs");
        // Build the shared boundary directly. Backspace now preserves a separator.
        let shared = "@\"a.rs\"".len();
        box_.buffer.remove(shared);
        box_.shift_delete(shared, shared + 1);
        box_.place_cursor(shared);
        assert_eq!(box_.buffer(), "@\"a.rs\"@\"b.rs\" ");
        assert_eq!(
            box_.file_ref_ranges(),
            vec![(0, shared), (shared, shared + "@\"b.rs\"".len())]
        );
        assert_eq!(box_.cursor(), shared);
        box_.insert(':');
        assert_eq!(box_.buffer(), "@\"a.rs\" : @\"b.rs\" ");
        let second = "@\"a.rs\" : ".len();
        assert_eq!(
            box_.file_ref_ranges(),
            vec![(0, shared), (second, second + "@\"b.rs\"".len())]
        );
        assert_eq!(scan_mentions(box_.buffer()).count(), 2);
    }

    fn image_ref(path: &str) -> protocol::ImageRef {
        protocol::ImageRef::path(path)
    }

    #[test]
    fn insert_image_chip_is_not_a_typed_placeholder() {
        let mut box_ = InputBox::default();
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        assert_eq!(box_.buffer(), "[Image #1]");
        assert_eq!(box_.image_spans().len(), 1);
        assert!(matches!(
            &box_.elements[0].kind,
            InputElementKind::Image { id } if id == &box_.image_spans()[0].id
        ));
        let span = &box_.image_spans()[0];
        assert_eq!(
            &box_.buffer()[span.start..span.end],
            span.placeholder.as_str()
        );
        assert_eq!(span.image, image_ref("/tmp/a.png"));

        assert!(box_.insert_image(image_ref("/tmp/b.png")));
        assert!(box_.buffer().contains("[Image #2]"));
        assert!(box_.insert_image(image_ref("/tmp/c.png")));
        assert!(box_.buffer().contains("[Image #3]"));
        assert_eq!(box_.image_spans().len(), 3);
        assert!(box_.undo());
        assert!(box_.undo());
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
        assert!(box_.image_spans().is_empty());

        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        box_.move_home();
        box_.insert('x');
        assert_eq!(box_.buffer(), "x[Image #1]");
        assert_eq!(box_.image_spans()[0].start, 1);
        box_.move_end();
        box_.backspace();
        assert_eq!(box_.buffer(), "x");
        assert!(box_.image_spans().is_empty());
        assert!(box_.elements.is_empty());

        let mut typed = InputBox::default();
        typed.insert_str("[Image #1]");
        assert!(typed.image_spans().is_empty());
        assert!(typed
            .elements
            .iter()
            .all(|element| !matches!(element.kind, InputElementKind::Image { .. })));

        let mut skills = InputBox::default();
        skills.insert_str("/skills review ");
        assert!(skills.insert_image(image_ref("/tmp/a.png")));
        let submitted = skills.take_submission().expect("submission");
        assert_eq!(submitted.command_text, "/skills review");
        assert!(submitted.text.contains("[Image #1]"));
        assert_eq!(submitted.image_spans.len(), 1);

        let mut compact = InputBox::default();
        compact.insert_str("/compact ");
        assert!(compact.insert_image(image_ref("/tmp/a.png")));
        let submitted = compact.take_submission().expect("submission");
        assert!(matches!(
            parse_input(&submitted.command_text),
            ParsedInput::Slash(SlashCommand::Compact { .. })
        ));
        assert!(submitted.text.contains("[Image #1]"));

        let mut spaced = InputBox::default();
        spaced.insert_str("a  b ");
        assert!(spaced.insert_image(image_ref("/tmp/a.png")));
        spaced.insert_str("  c\nkeep  me");
        let submitted = spaced.take_submission().expect("submission");
        assert_eq!(submitted.command_text, "a  b c\nkeep  me");

        let mut only = InputBox::default();
        assert!(only.insert_image(image_ref("/tmp/a.png")));
        let before = only.history_len();
        let submitted = only.take_submission().expect("chip only");
        assert_eq!(submitted.command_text, "");
        assert_eq!(submitted.text, "[Image #1]");
        assert_eq!(only.history_len(), before);

        let mut slash = InputBox::default();
        for ch in "/comp".chars() {
            slash.insert(ch);
        }
        assert!(slash.overlay_open());
        assert!(slash.insert_image(image_ref("/tmp/a.png")));
        let submitted = slash.take_submission().expect("submission");
        assert_ne!(submitted.text, "/compact");
        assert!(submitted.text.contains("[Image #1]"));

        let mut continued = InputBox::default();
        for ch in "foo\\".chars() {
            continued.insert(ch);
        }
        assert!(continued.take_submission().is_none());
        assert!(continued.insert_image(image_ref("/tmp/a.png")));
        let submitted = continued.take_submission().expect("joined");
        assert_eq!(submitted.text, "foo\n[Image #1]");
        assert_eq!(submitted.image_spans[0].start, "foo\n".len());
        assert_eq!(
            &submitted.text[submitted.image_spans[0].start..submitted.image_spans[0].end],
            "[Image #1]"
        );

        let mut painted = InputBox::default();
        assert!(painted.insert_image(image_ref("/tmp/a.png")));
        let ranges: Vec<(usize, usize)> = painted
            .image_spans()
            .iter()
            .map(|span| (span.start, span.end))
            .collect();
        let layout = super::super::app::layout_input(
            crate::ThemePreference::Oscura,
            painted.buffer(),
            painted.cursor(),
            40,
            2,
            "",
            &[],
            None,
            &ranges,
        );
        let chip = layout.lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("[Image #"))
            .expect("image chip span");
        assert_eq!(
            chip.style.fg,
            Some(ratatui::style::Color::Rgb(
                super::super::FG.0,
                super::super::FG.1,
                super::super::FG.2
            ))
        );
        assert_eq!(chip.style.bg, None);
        assert!(layout
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| {
                span.style.fg
                    != Some(ratatui::style::Color::Rgb(
                        super::super::TOOL_PATH.0,
                        super::super::TOOL_PATH.1,
                        super::super::TOOL_PATH.2,
                    ))
            }));

        let mut view = super::super::TuiView::headless_for_test(80, 24);
        view.set_queue(&crate::ui::PromptQueueView {
            running_prompt_id: Some("running".into()),
            queued: vec![shell::QueuedPromptView {
                prompt_id: "q1".into(),
                preview: "later".into(),
                text: "later".into(),
                image_spans: Vec::new(),
                kind: shell::QueuedKind::Prompt,
                inject: false,
                leased: false,
            }],
            unconfirmed: Vec::new(),
        });
        assert!(view.input.insert_image(image_ref("/tmp/a.png")));
        let event = view.handle_crossterm(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        ));
        assert!(
            matches!(event, Some(crate::ui::InputEvent::ComposerSubmit(ref submission)) if submission.command_text.is_empty() && !submission.image_spans.is_empty()),
            "chip-only enter must submit the chip, not the queue head: {event:?}"
        );
        assert!(view.input.insert_image(image_ref("/tmp/b.png")));
        let draft = view.input_draft();
        assert_eq!(draft.image_spans.len(), 1);
        view.clear_input();
        assert!(view.input.image_spans().is_empty());
        view.set_input_draft(&draft);
        assert_eq!(view.input.buffer(), draft.text);
        assert_eq!(view.input.image_spans(), draft.image_spans.as_slice());
    }

    #[test]
    fn image_chip_numbers_are_monotonic_until_clear_or_submit() {
        let mut box_ = InputBox::default();
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        assert!(box_.insert_image(image_ref("/tmp/b.png")));
        assert_eq!(box_.buffer(), "[Image #1][Image #2]");
        box_.move_end();
        box_.backspace();
        assert_eq!(box_.buffer(), "[Image #1]");
        assert!(box_.insert_image(image_ref("/tmp/c.png")));
        assert_eq!(box_.buffer(), "[Image #1][Image #3]");
        box_.clear();
        assert!(box_.insert_image(image_ref("/tmp/d.png")));
        assert_eq!(box_.buffer(), "[Image #1]");
        assert!(box_.undo());
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "[Image #1][Image #3]");
        assert!(box_.insert_image(image_ref("/tmp/e.png")));
        assert_eq!(box_.buffer(), "[Image #1][Image #3][Image #4]");

        let submitted = box_.take_submission().expect("submit");
        assert_eq!(submitted.text, "[Image #1][Image #3][Image #4]");
        assert!(box_.insert_image(image_ref("/tmp/f.png")));
        assert_eq!(box_.buffer(), "[Image #1]");
    }

    #[test]
    fn image_number_regression_history_preserves_parked_continuation() {
        let mut box_ = InputBox::default();
        box_.remember("older".into());
        box_.remember("newer".into());
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        assert!(box_.insert_image(image_ref("/tmp/deleted.png")));
        box_.backspace();
        box_.insert('\\');
        assert!(box_.take_submission().is_none());

        assert!(box_.history(-1));
        assert!(box_.history(-1));
        assert!(box_.history(2));
        assert!(box_.history(-1));
        assert!(box_.insert_image(image_ref("/tmp/b.png")));
        let submitted = box_.take_submission().expect("joined submission");
        assert_eq!(submitted.text, "[Image #1]\nnewer[Image #3]");
        assert_eq!(submitted.image_spans[0].image, image_ref("/tmp/a.png"));
        assert_eq!(submitted.image_spans[1].image, image_ref("/tmp/b.png"));
        assert!(protocol::validate_image_spans(&submitted.text, &submitted.image_spans).is_ok());
    }

    #[test]
    fn image_number_regression_completion_preserves_parked_continuation() {
        let mut box_ = InputBox::default();
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        box_.insert('\\');
        assert!(box_.take_submission().is_none());
        box_.insert_str("/help");
        box_.tab_complete();
        assert!(box_.insert_image(image_ref("/tmp/b.png")));
        let submitted = box_.take_submission().expect("joined submission");
        assert_eq!(submitted.text, "[Image #1]\n/help[Image #2]");
        assert!(protocol::validate_image_spans(&submitted.text, &submitted.image_spans).is_ok());
    }

    #[test]
    fn image_number_regression_clear_empty_composer_resets_and_undoes() {
        let mut box_ = InputBox::default();
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        box_.backspace();
        assert!(box_.is_empty());
        box_.clear();
        assert_eq!(box_.image_counter(), 0);
        assert!(box_.undo());
        assert!(box_.is_empty());
        assert_eq!(box_.image_counter(), 1);
        assert!(box_.redo());
        assert_eq!(box_.image_counter(), 0);
        assert!(box_.insert_image(image_ref("/tmp/b.png")));
        assert_eq!(box_.buffer(), "[Image #1]");
    }

    #[test]
    fn history_ignores_whitespace_left_by_an_image_chip() {
        let mut box_ = InputBox::default();
        box_.insert_str("older");
        assert_eq!(box_.submit().as_deref(), Some("older"));
        assert_eq!(box_.history_len(), 1);
        box_.insert_str(" ");
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        box_.insert_str(" ");
        let _ = box_.take_submission().expect("image submission");
        assert_eq!(box_.history_len(), 1);
        box_.history(-1);
        assert_eq!(box_.buffer(), "older");
    }

    #[test]
    fn history_up_strips_image_placeholders_and_down_restores_spans() {
        let mut box_ = InputBox::default();
        box_.insert_str("older");
        assert_eq!(box_.submit().as_deref(), Some("older"));
        box_.insert_str("look ");
        assert!(box_.insert_image(image_ref("/tmp/a.png")));
        let _ = box_.take_submission().expect("submission");
        box_.history(-1);
        assert_eq!(box_.buffer(), "look ");
        assert!(box_.image_spans().is_empty());
        assert!(box_.elements.is_empty());
        box_.history(1);
        assert_eq!(box_.buffer(), "");

        box_.insert_str("draft ");
        assert!(box_.insert_image(image_ref("/tmp/b.png")));
        let draft = box_.buffer().to_string();
        box_.history(-1);
        assert_eq!(box_.buffer(), "look ");
        assert!(box_.image_spans().is_empty());
        box_.history(1);
        assert_eq!(box_.buffer(), draft);
        assert_eq!(box_.image_spans().len(), 1);
        assert_eq!(box_.image_spans()[0].placeholder, "[Image #1]");
        let span = box_.image_spans()[0].clone();
        assert_eq!(
            &box_.buffer()[span.start..span.end],
            span.placeholder.as_str()
        );
        assert!(matches!(&box_.elements[0].kind, InputElementKind::Image { id } if id == &span.id));
    }

    #[test]
    fn image_paths_from_paste_accepts_quoted_file_urls_and_rejects_bad_segments() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        std::fs::write(cwd.join("pic.png"), png).unwrap();
        let spaced = cwd.join("my shot.png");
        std::fs::write(&spaced, png).unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("tilde.png"), png).unwrap();

        let relative = image_paths_from_paste("pic.png", cwd, Some(home.path())).unwrap();
        assert_eq!(relative, vec![cwd.join("pic.png")]);

        let quoted = format!("\"{}\"", spaced.display());
        assert_eq!(
            image_paths_from_paste(&quoted, cwd, Some(home.path())).unwrap(),
            vec![spaced.clone()]
        );

        let encoded = spaced.display().to_string().replace(' ', "%20");
        let file_url = format!("file://{encoded}");
        assert_eq!(
            image_paths_from_paste(&file_url, cwd, None).unwrap(),
            vec![spaced.clone()]
        );
        let localhost = format!("file://localhost{encoded}");
        assert_eq!(
            image_paths_from_paste(&localhost, cwd, None).unwrap(),
            vec![spaced.clone()]
        );

        assert!(image_paths_from_paste("see pic.png please", cwd, None).is_none());
        assert!(image_paths_from_paste("\"pic.png", cwd, None).is_none());
        assert!(
            image_paths_from_paste(&format!("file://example.com{encoded}"), cwd, None).is_none()
        );
        assert_eq!(
            image_paths_from_paste("~/tilde.png", cwd, Some(home.path())).unwrap(),
            vec![home.path().join("tilde.png")]
        );
        assert!(image_paths_from_paste("~/tilde.png", cwd, None).is_none());

        let mut view = super::super::TuiView::headless_for_test(80, 24);
        view.set_header(None, cwd);
        assert!(view
            .handle_crossterm(crossterm::event::Event::Paste("pic.png".into()))
            .is_none());
        assert_eq!(view.input.buffer(), "[Image #1]");
        assert_eq!(view.input.image_spans().len(), 1);
        assert!(view
            .handle_crossterm(crossterm::event::Event::Paste("see pic.png please".into()))
            .is_none());
        assert!(view.input.buffer().contains("see pic.png please"));
        assert_eq!(view.input.image_spans().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn paste_fifo_is_not_an_image_within_two_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("paste.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let pasted = fifo.to_str().unwrap().to_string();
        let cwd = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let found = image_paths_from_paste(&pasted, &cwd, None);
            let _ = tx.send(found);
        });
        let found = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(found) => {
                let _ = handle.join();
                found
            }
            Err(_) => {
                use std::os::unix::fs::OpenOptionsExt;
                let unblock = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo);
                drop(unblock);
                panic!("fifo paste sniff blocked for 2 seconds");
            }
        };
        assert!(found.is_none());
    }
}
