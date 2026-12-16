use super::*;

impl TuiView {
    /// Parked lines are visible, but cursor stops still address the editable buffer.
    pub(super) fn layout_composer(
        &self,
        width: usize,
        max_rows: usize,
        ghost: &str,
    ) -> InputLayout {
        let mut file_refs = self.input.file_ref_ranges();
        let mut images = self.input.image_ranges();
        let mut text = self.input.buffer();
        let mut prefix_len = 0;
        let joined;
        if let Some(previous) = self.input.continuation_text() {
            prefix_len = previous.len() + 1;
            joined = format!("{previous}\n{text}");
            text = &joined;
            for (start, end) in file_refs.iter_mut().chain(&mut images) {
                *start += prefix_len;
                *end += prefix_len;
            }
        }
        let mut layout = layout_input(
            self.theme,
            text,
            prefix_len + self.input.cursor(),
            width,
            max_rows,
            ghost,
            &file_refs,
            self.input.slash_paint_range(),
            &images,
        );
        if prefix_len > 0 {
            layout.stops.retain_mut(|(byte, _, _)| {
                if *byte < prefix_len {
                    return false;
                }
                *byte -= prefix_len;
                true
            });
        }
        layout
    }
}

fn mention_part_at(
    buffer: &str,
    chips: &[(usize, usize)],
    index: usize,
) -> Option<MentionChipPart> {
    let &(start, end) = chips.iter().find(|&&(s, e)| index >= s && index < e)?;
    let token = &buffer[start..end];
    let rel = index - start;
    let mut off = 0;
    for (piece, part) in mention_chip_parts(token) {
        let next = off + piece.len();
        if rel < next {
            return Some(part);
        }
        off = next;
    }
    None
}

fn mention_span_style(theme: ThemePreference, part: Option<MentionChipPart>) -> Style {
    let colors = theme.colors();
    match part {
        None => Style::default(),
        Some(MentionChipPart::At | MentionChipPart::RangeSep) => {
            Style::default().fg(rgb(colors.dim))
        }
        Some(MentionChipPart::Path) => Style::default().fg(rgb(colors.tool_path)),
        Some(MentionChipPart::Range) => Style::default().fg(rgb(colors.tool_number)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputPaint {
    Plain,
    Mention(MentionChipPart),
    Slash,
    Image,
}

fn image_range_at(ranges: &[(usize, usize)], index: usize) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| index >= start && index < end)
}

fn input_paint_at(
    buffer: &str,
    chips: &[(usize, usize)],
    slash_cmd: Option<(usize, usize)>,
    image_ranges: &[(usize, usize)],
    index: usize,
) -> InputPaint {
    if image_range_at(image_ranges, index) {
        return InputPaint::Image;
    }
    if let Some(part) = mention_part_at(buffer, chips, index) {
        return InputPaint::Mention(part);
    }
    if slash_cmd.is_some_and(|(start, end)| index >= start && index < end) {
        return InputPaint::Slash;
    }
    InputPaint::Plain
}

fn input_paint_style(theme: ThemePreference, paint: InputPaint) -> Style {
    let colors = theme.colors();
    match paint {
        InputPaint::Plain => Style::default(),
        InputPaint::Mention(part) => mention_span_style(theme, Some(part)),
        InputPaint::Slash => Style::default().fg(rgb(colors.accent_primary)),
        InputPaint::Image => Style::default().fg(rgb(colors.fg)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_input(
    theme: ThemePreference,
    buffer: &str,
    cursor: usize,
    inner_width: usize,
    max_rows: usize,
    ghost: &str,
    file_refs: &[(usize, usize)],
    slash_cmd: Option<(usize, usize)>,
    image_ranges: &[(usize, usize)],
) -> InputLayout {
    let inner_width = inner_width.max(1);
    let max_rows = max_rows.max(1);
    let prefix = if inner_width >= 2 { "› " } else { "" };
    let continuation = if inner_width >= 2 { "  " } else { "" };
    let prefix_width = UnicodeWidthStr::width(prefix);
    let content_width = inner_width.saturating_sub(prefix_width).max(1);
    let cursor = cursor.min(buffer.len());
    let chips = file_refs;

    let stops = input_cursor_stops(buffer, content_width);
    let &(.., row, _) = stops.last().expect("end cursor position");
    let mut rows: Vec<Vec<(String, InputPaint)>> = (0..=row)
        .map(|r| {
            vec![(
                if r == 0 { prefix } else { continuation }.to_string(),
                InputPaint::Plain,
            )]
        })
        .collect();
    for ((index, grapheme), &(_, row, col)) in buffer.grapheme_indices(true).zip(&stops) {
        if grapheme == "\n" {
            continue;
        }
        let text = if grapheme == "\t" {
            " ".repeat(input_grapheme_width(grapheme, col).min(content_width))
        } else if UnicodeWidthStr::width(grapheme) > content_width {
            "�".to_string()
        } else {
            grapheme.to_string()
        };
        push_input_span(
            &mut rows[row],
            text,
            input_paint_at(buffer, chips, slash_cmd, image_ranges, index),
        );
    }
    let (_, cursor_row, col) = stops
        .iter()
        .rev()
        .find(|(byte, _, _)| *byte <= cursor)
        .copied()
        .unwrap_or((0, 0, 0));
    let cursor_col = prefix_width + col;
    let start = cursor_row.saturating_sub(max_rows - 1);
    let end = (start + max_rows).min(rows.len());
    let show_ghost = !ghost.is_empty() && cursor == buffer.len();
    let last_row = row;
    let lines = rows[start..end]
        .iter()
        .enumerate()
        .map(|(index, spans)| {
            let abs_row = start + index;
            let mut line_spans: Vec<Span> = spans
                .iter()
                .filter(|(text, _)| !text.is_empty())
                .map(|(text, paint)| match paint {
                    InputPaint::Plain => Span::raw(text.clone()),
                    _ => Span::styled(text.clone(), input_paint_style(theme, *paint)),
                })
                .collect();
            if show_ghost && abs_row == last_row {
                let used = spans
                    .iter()
                    .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
                    .sum::<usize>();
                let budget = inner_width.saturating_sub(used);
                if budget > 0 {
                    line_spans.push(Span::styled(
                        truncate_cols(ghost, budget),
                        Style::default().fg(rgb(theme.colors().dim)),
                    ));
                }
            }
            if line_spans.is_empty() {
                Line::default()
            } else {
                Line::from(line_spans)
            }
        })
        .collect();

    let stops = stops
        .into_iter()
        .filter(|(_, row, _)| (start..end).contains(row))
        .map(|(byte, row, col)| (byte, row - start, prefix_width + col))
        .collect();
    InputLayout {
        stops,
        lines,
        cursor_row: cursor_row.saturating_sub(start) as u16,
        cursor_col: cursor_col.min(inner_width.saturating_sub(1)) as u16,
    }
}

fn push_input_span(
    spans: &mut Vec<(String, InputPaint)>,
    text: impl Into<String>,
    paint: InputPaint,
) {
    let text = text.into();
    if text.is_empty() {
        return;
    }
    if let Some((existing, existing_paint)) = spans.last_mut() {
        if *existing_paint == paint {
            existing.push_str(&text);
            return;
        }
    }
    spans.push((text, paint));
}

pub(super) fn is_new_command(line: &str) -> bool {
    let line = line.trim();
    line == "/new" || line.starts_with("/new ")
}

pub(super) fn image_paste_key(key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if !ctrl && !alt {
        return false;
    }
    matches!(key.code, KeyCode::Char('v' | 'V'))
}

pub(super) fn ctrl_char(key: &KeyEvent, expected: char) -> bool {
    matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&expected))
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

pub(super) fn has_edit_modifier(key: &KeyEvent) -> bool {
    key.modifiers.intersects(
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
    )
}
