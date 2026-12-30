use std::ops::Range;
use std::path::Path;

use icu_properties::props::{
    CanonicalCombiningClass, Emoji, EmojiModifier, ExtendedPictographic, GeneralCategory,
    JoiningType, Script, UnifiedIdeograph,
};
use icu_properties::{CodePointMapData, CodePointSetData};
use tools::{DiffHunk, DiffLine, DiffLineKind, EditDisplay, ToolDisplayData};
use unicode_segmentation::UnicodeSegmentation;

use super::render_generic;
use crate::tui::syntax_highlight::highlight_file_lines;
use crate::tui::text_selection::SelectionJoiner;

use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle, TerminalColor};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::Edit(display)) => {
            let mut lines = reason_lines(ctx.output, !display.hunks.is_empty());
            if display.hunks.is_empty() && display.preview.is_none() {
                if lines.is_empty() {
                    return render_generic(ctx);
                }
                return lines;
            }
            lines.extend(render_display(display));
            lines
        }
        _ => render_generic(ctx),
    }
}

fn reason_lines(output: &str, has_hunks: bool) -> Vec<ToolLogicalLine> {
    if output.is_empty()
        || (has_hunks && (looks_like_unified_diff(output) || is_edit_status(output)))
    {
        return Vec::new();
    }
    output
        .lines()
        .map(|text| ToolLogicalLine {
            spans: vec![styled(text, SpanRole::ToolAuxiliary)],
            joiner: SelectionJoiner::Newline,
            auxiliary: false,
            hanging_indent: 0,
        })
        .collect()
}

/// `updated path` is the tool's status line. The structured diff already names the file.
fn is_edit_status(text: &str) -> bool {
    let line = text.trim();
    let Some((verb, rest)) = line.split_once(' ') else {
        return false;
    };
    matches!(verb, "updated" | "created" | "deleted") && !rest.is_empty() && !line.contains('\n')
}

fn looks_like_unified_diff(text: &str) -> bool {
    text.starts_with("--- ") || text.contains("\n--- ")
}

pub(crate) fn render_display(display: &EditDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = display_lines(display);
    // Work on styled output, never the source text used for the edit.
    for line in &mut lines {
        show_controls(&mut line.spans);
    }
    lines
}

fn show_controls(spans: &mut Vec<MdSpan>) {
    use std::fmt::Write;

    // Reserve control pictures and the opening delimiter, so a change from
    // a real tab to the literal character '␉' remains visible in the diff.
    let special = |c| matches!(c, '␀'..='␟' | '⟨') || tools::needs_terminal_escape(c);
    if !spans.iter().any(|span| span.text.contains(special)) {
        return;
    }
    // Syntax tokens can split a single glyph. Consult the whole original
    // line for shaping, and keep each grapheme in its first byte's style
    // so later per-span wrapping cannot split it again.
    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    let mut graphemes = text.grapheme_indices(true).peekable();
    let mut end = 0;
    for span in spans.iter_mut() {
        end += span.text.len();
        span.text.clear();
        while let Some((start, cluster)) = graphemes.next_if(|&(offset, _)| offset < end) {
            for (i, c) in cluster.char_indices() {
                match c {
                    '\0'..='\u{1f}' => span
                        .text
                        .push(char::from_u32(0x2400 + c as u32).unwrap_or('�')),
                    _ if special(c) && !attached_diff_modifier(&text, start + i, c) => {
                        write!(span.text, "⟨U+{:04X}⟩", c as u32).expect("write to String")
                    }
                    _ => span.text.push(c),
                }
            }
        }
    }
    spans.retain(|span| !span.text.is_empty());
}

// Non-whitespace neighbors alone do not establish a shaping context: an
// invisible edit to an ordinary key or identifier must remain reviewable.
fn attached_diff_modifier(text: &str, offset: usize, c: char) -> bool {
    let before = &text[..offset];
    let after = &text[offset + c.len_utf8()..];
    let Some(left) = before.chars().next_back() else {
        return false;
    };
    match c {
        '\u{fe0e}' | '\u{fe0f}' => match left {
            '#' | '*' | '0'..='9' => c == '\u{fe0f}' && after.starts_with('\u{20e3}'),
            _ => CodePointSetData::new::<Emoji>().contains(left),
        },
        '\u{fe00}'..='\u{fe02}' | '\u{e0100}'..='\u{e01ef}' => {
            CodePointSetData::new::<UnifiedIdeograph>().contains(left)
        }
        '\u{180b}'..='\u{180d}' | '\u{180f}' => {
            left.is_alphabetic() && CodePointMapData::<Script>::new().get(left) == Script::Mongolian
        }
        '\u{200c}' | '\u{200d}' => {
            let Some(right) = after.chars().next() else {
                return false;
            };
            if c == '\u{200d}' && emoji_join(before, right) {
                return true;
            }
            if CodePointMapData::<CanonicalCombiningClass>::new().get(left)
                == CanonicalCombiningClass::Virama
            {
                let script = CodePointMapData::<Script>::new();
                return right.is_alphabetic() && script.get(left) == script.get(right);
            }
            cursive_join(before, after)
        }
        _ => false,
    }
}

fn emoji_join(before: &str, right: char) -> bool {
    let pictographic = CodePointSetData::new::<ExtendedPictographic>();
    if !pictographic.contains(right) {
        return false;
    }
    let mut left = before.chars().rev().peekable();
    left.next_if(|&ch| CodePointSetData::new::<EmojiModifier>().contains(ch));
    left.next_if_eq(&'\u{fe0f}');
    left.next().is_some_and(|ch| pictographic.contains(ch))
}

fn cursive_join(before: &str, after: &str) -> bool {
    use JoiningType as J;
    let joining = CodePointMapData::<J>::new();
    // Diacritics are transparent to cursive joining, but terminal controls
    // and other escaped characters interrupt the displayed word.
    let neighbor = |ch| {
        let kind = joining.get(ch);
        (kind != J::Transparent || tools::needs_terminal_escape(ch)).then_some(kind)
    };
    matches!(
        before.chars().rev().find_map(neighbor),
        Some(J::LeftJoining | J::DualJoining | J::JoinCausing)
    ) && matches!(
        after.chars().find_map(neighbor),
        Some(J::RightJoining | J::DualJoining | J::JoinCausing)
    )
}

fn display_lines(display: &EditDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    if display.hunks.is_empty() {
        if let Some(preview) = display.preview.as_deref() {
            lines.extend(preview_lines(preview));
        }
        return lines;
    }

    for (index, hunk) in display.hunks.iter().enumerate() {
        if index > 0 {
            lines.push(gap_line(hunk_gap(&display.hunks[index - 1], hunk)));
        }
        let width = gutter_width(hunk);
        // A diff interleaves two versions. Context advances both parsers; a
        // truncation marker starts a fresh segment because text was omitted.
        for segment in hunk
            .lines
            .split_inclusive(|line| line.kind == DiffLineKind::Hunk)
        {
            let old = segment
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Delete))
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>();
            let new = segment
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Insert))
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>();
            let mut old_styles = highlight_file_lines(Path::new(&display.path), &old).into_iter();
            let mut new_styles = highlight_file_lines(Path::new(&display.path), &new).into_iter();
            for line in segment {
                if line.kind == DiffLineKind::Hunk {
                    lines.push(marker_line(&line.text));
                    continue;
                }
                let content = match line.kind {
                    DiffLineKind::Delete => old_styles.next(),
                    DiffLineKind::Insert => new_styles.next(),
                    DiffLineKind::Context => {
                        old_styles.next();
                        new_styles.next()
                    }
                    DiffLineKind::Hunk => None,
                }
                .unwrap_or_default();
                lines.push(diff_line(line, content, width));
            }
        }
    }
    lines
}

/// Decorate projected, unwrapped update rows without shifting any source offsets.
/// Returns byte ranges to omit from each logical line's first selectable row.
pub(crate) fn layout_update(
    edit: &EditDisplay,
    lines: &mut [ToolLogicalLine],
    width: usize,
) -> Vec<Vec<Range<usize>>> {
    let mut omit = vec![Vec::new(); lines.len()];
    let digits = edit.hunks.iter().map(gutter_width).max().unwrap_or(1);
    let dual = width >= 64 && width.saturating_sub(2 + 2 * digits + 1 + 3) >= 48;
    let uniform_gutter = dual || width.saturating_sub(2 + digits + 3) >= 12;

    // display_lines emits one row per hunk line and one gap between hunks.
    // Locate that suffix structurally, leaving any leading reason untouched.
    let count = edit
        .hunks
        .iter()
        .map(|hunk| hunk.lines.len())
        .sum::<usize>()
        + edit.hunks.len().saturating_sub(1);
    let Some(mut index) = lines.len().checked_sub(count) else {
        return omit;
    };
    for (i, hunk) in edit.hunks.iter().enumerate() {
        index += usize::from(i > 0);
        let rows = &mut lines[index..index + hunk.lines.len()];
        let is_change =
            |line: &DiffLine| matches!(line.kind, DiffLineKind::Delete | DiffLineKind::Insert);
        let mut start = 0;
        for run in hunk.lines.chunk_by(|a, b| is_change(a) == is_change(b)) {
            if let [old, new] = run {
                if old.kind == DiffLineKind::Delete && new.kind == DiffLineKind::Insert {
                    focus_pair(old, new, &mut rows[start..start + 2]);
                }
            }
            start += run.len();
        }
        for source in &hunk.lines {
            if uniform_gutter && source.kind != DiffLineKind::Hunk {
                layout_gutter(source, &mut lines[index], digits, dual, &mut omit[index]);
            }
            index += 1;
        }
    }
    omit
}

/// Find the differing middle, measuring complete graphemes in original UTF-8 bytes.
fn changed_ranges(old: &str, new: &str) -> Option<(Range<usize>, Range<usize>)> {
    let prefix = old
        .grapheme_indices(true)
        .zip(new.graphemes(true))
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, g), _)| i + g.len());
    let suffix = old[prefix..]
        .graphemes(true)
        .rev()
        .zip(new[prefix..].graphemes(true).rev())
        .take_while(|(a, b)| a == b)
        .map(|(g, _)| g.len())
        .sum::<usize>();
    if prefix == 0 && suffix == 0 {
        return None;
    }
    let mut a = prefix..old.len() - suffix;
    let mut b = prefix..new.len() - suffix;
    let left = &old[a.clone()];
    let right = &new[b.clone()];
    if left
        .chars()
        .filter(|c| !c.is_whitespace())
        .eq(right.chars().filter(|c| !c.is_whitespace()))
    {
        return None;
    }
    let decimal =
        |c| CodePointMapData::<GeneralCategory>::new().get(c) == GeneralCategory::DecimalNumber;
    if left.chars().chain(right.chars()).all(decimal) {
        let digit = |g: &&str| {
            g.chars()
                .next()
                .is_some_and(|c| c.len_utf8() == g.len() && decimal(c))
        };
        for (text, range) in [(old, &mut a), (new, &mut b)] {
            range.start -= text[..range.start]
                .graphemes(true)
                .rev()
                .take_while(digit)
                .map(str::len)
                .sum::<usize>();
            range.end += text[range.end..]
                .graphemes(true)
                .take_while(digit)
                .map(str::len)
                .sum::<usize>();
        }
    }
    Some((a, b))
}

// The original single-column number and marker precede the projected code.
// Escapes, empty-line placeholders and incomplete projections invalidate the pair.
fn code_matches(row: &ToolLogicalLine, mut raw: &str) -> bool {
    // edit_file appends this notice directly to the retained source prefix.
    if raw.ends_with(" … truncated") {
        return false;
    }
    let Some(code) = row.spans.get(2..) else {
        return false;
    };
    for span in code {
        let Some(rest) = raw.strip_prefix(&span.text) else {
            return false;
        };
        if span
            .source_range
            .as_ref()
            .is_none_or(|r| r.end.checked_sub(r.start) != Some(span.text.len() as u64))
        {
            return false;
        }
        raw = rest;
    }
    raw.is_empty()
}

fn focus_pair(old: &DiffLine, new: &DiffLine, rows: &mut [ToolLogicalLine]) {
    if !code_matches(&rows[0], &old.text) || !code_matches(&rows[1], &new.text) {
        return;
    }
    let Some((removed, added)) = changed_ranges(&old.text, &new.text) else {
        return;
    };
    for (row, (range, bg)) in rows.iter_mut().zip([
        (removed, TerminalColor::DiffDeleteFocusBg),
        (added, TerminalColor::DiffInsertFocusBg),
    ]) {
        let mut code = row.spans.split_off(2);
        emphasize_change(&mut code, range, bg);
        row.spans.append(&mut code);
    }
}

fn emphasize_change(spans: &mut Vec<MdSpan>, range: Range<usize>, bg: TerminalColor) {
    let mut offset = 0;
    for span in std::mem::take(spans) {
        let len = span.text.len();
        let start = range.start.saturating_sub(offset).min(len);
        let end = range.end.saturating_sub(offset).min(len);
        offset += len;
        if start == end {
            spans.push(span);
            continue;
        }
        for part in [0..start, start..end, end..len]
            .into_iter()
            .filter(|p| !p.is_empty())
        {
            let mut style = span.style;
            if part.start == start && part.end == end {
                style.bg = Some(bg);
                style.underline = true;
            }
            spans.push(MdSpan {
                style,
                source_range: span
                    .source_range
                    .as_ref()
                    .map(|r| r.start + part.start as u64..r.start + part.end as u64),
                text: span.text[part].into(),
            });
        }
    }
}

fn layout_gutter(
    source: &DiffLine,
    line: &mut ToolLogicalLine,
    digits: usize,
    dual: bool,
    omit: &mut Vec<Range<usize>>,
) {
    // Keep the projected per-hunk number intact. All new spans are decorations.
    let Some(number) = line.spans.first() else {
        return;
    };
    let role = number.style.role;
    let padding = digits.saturating_sub(number.text.len());
    let keep_left = source.kind == DiffLineKind::Delete
        || (source.kind == DiffLineKind::Context && source.new_line.is_none());
    if dual && !keep_left {
        // An incomplete insert may have only the legacy single-column fallback.
        // Keep it selectable but mark it for blanking after selection projection.
        if source.kind == DiffLineKind::Insert
            && source.new_line.is_none()
            && source.old_line.is_some()
        {
            line.spans[0].style.role = SpanRole::ToolNumber;
        }
        let old = if source.kind == DiffLineKind::Context {
            source.old_line
        } else {
            None
        };
        let mut prefix = gutter_span(old, digits, role);
        prefix.text.extend(std::iter::repeat_n(' ', 1 + padding));
        line.spans.insert(0, prefix);
        omit.push(0..digits + 1 + padding);
    } else {
        if padding > 0 {
            line.spans.insert(0, gutter_span(None, padding, role));
            omit.push(0..padding);
        }
        if dual {
            let after_number = 1 + usize::from(padding > 0);
            line.spans
                .insert(after_number, gutter_span(None, digits + 1, role));
            omit.push(digits..2 * digits + 1);
        }
    }
    line.hanging_indent = if dual { 2 * digits + 1 } else { digits } + 3;
}

/// New-file lines omitted between two hunks. Deletes have no new-file number.
fn hunk_gap(prev: &DiffHunk, next: &DiffHunk) -> Option<usize> {
    let anchor = |line: &DiffLine| match line.kind {
        DiffLineKind::Context | DiffLineKind::Insert => line.new_line,
        DiffLineKind::Delete | DiffLineKind::Hunk => None,
    };
    let prev_last = prev.lines.iter().rev().find_map(anchor)?;
    let next_first = next.lines.iter().find_map(anchor)?;
    next_first
        .checked_sub(prev_last)
        .and_then(|distance| distance.checked_sub(1))
        .filter(|n| *n > 0)
}

fn gap_line(gap: Option<usize>) -> ToolLogicalLine {
    let text = match gap {
        Some(1) => "… 1 unchanged line".to_string(),
        Some(n) => format!("… {n} unchanged lines"),
        None => "…".to_string(),
    };
    marker_line(&text)
}

fn preview_lines(preview: &str) -> Vec<ToolLogicalLine> {
    preview
        .lines()
        .map(|text| ToolLogicalLine {
            spans: vec![plain(text)],
            joiner: SelectionJoiner::Newline,
            auxiliary: false,
            hanging_indent: 0,
        })
        .collect()
}

fn diff_line(line: &DiffLine, mut content: Vec<MdSpan>, width: usize) -> ToolLogicalLine {
    let number = match line.kind {
        DiffLineKind::Delete => line.old_line,
        DiffLineKind::Insert | DiffLineKind::Context => line.new_line.or(line.old_line),
        DiffLineKind::Hunk => None,
    };
    let (gutter_role, marker) = match line.kind {
        DiffLineKind::Delete => (SpanRole::ToolDiffDelete, " - "),
        DiffLineKind::Insert => (SpanRole::ToolDiffInsert, " + "),
        DiffLineKind::Context | DiffLineKind::Hunk => (SpanRole::ToolAuxiliary, "   "),
    };
    let mut spans = vec![
        gutter_span(number, width, gutter_role),
        styled(marker, gutter_role),
    ];
    for span in &mut content {
        span.source_range = None;
    }
    content.retain(|span| !span.text.is_empty());
    if content.is_empty() {
        let text = if line.text.is_empty() {
            " "
        } else {
            line.text.as_str()
        };
        content.push(plain(text));
    }
    // The gutter and background carry the diff. Syntax foreground stays so a markdown
    // list marker or a keyword does not get repainted as the whole line.
    overlay_diff(&mut content, line.kind);
    spans.extend(content);
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: width + marker.len(),
    }
}

fn marker_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn gutter_width(hunk: &DiffHunk) -> usize {
    let mut max_line = 1usize;
    for line in &hunk.lines {
        if let Some(n) = line.old_line {
            max_line = max_line.max(n);
        }
        if let Some(n) = line.new_line {
            max_line = max_line.max(n);
        }
    }
    digit_width(max_line)
}

fn digit_width(n: usize) -> usize {
    n.to_string().len()
}

fn gutter_span(number: Option<usize>, width: usize, role: SpanRole) -> MdSpan {
    let text = match number {
        Some(n) => format!("{n:>width$}"),
        None => " ".repeat(width),
    };
    MdSpan {
        text,
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn overlay_diff(spans: &mut [MdSpan], kind: DiffLineKind) {
    let Some((role, bg)) = diff_style(kind) else {
        return;
    };
    for span in spans {
        span.style.role = role;
        span.style.bg = Some(bg);
    }
}

fn diff_style(kind: DiffLineKind) -> Option<(SpanRole, TerminalColor)> {
    match kind {
        DiffLineKind::Insert => Some((SpanRole::ToolDiffInsert, TerminalColor::DiffInsertBg)),
        DiffLineKind::Delete => Some((SpanRole::ToolDiffDelete, TerminalColor::DiffDeleteBg)),
        DiffLineKind::Context | DiffLineKind::Hunk => None,
    }
}

fn styled(text: &str, role: SpanRole) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn plain(text: &str) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle::default(),
        source_range: None,
    }
}

#[cfg(test)]
mod tests {
    use tools::{DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData};

    #[test]
    fn context_highlight_keeps_multiline_comment_state() {
        let mut display = sample_update_display();
        display.path = "test.rs".into();
        display.hunks = vec![DiffHunk {
            header: String::new(),
            lines: ["/*", "value", "*/", "/* value */"]
                .into_iter()
                .map(|text| DiffLine {
                    old_line: Some(1),
                    new_line: Some(1),
                    kind: DiffLineKind::Context,
                    text: text.into(),
                })
                .collect(),
        }];
        let rows = super::render_display(&display);
        let fg = |row: &crate::tui::tool_display::ToolLogicalLine| {
            row.spans
                .iter()
                .find(|s| s.text.contains("value"))
                .unwrap()
                .style
                .fg
        };
        assert_eq!(fg(&rows[1]), fg(&rows[3]));
    }

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine, ToolProfile};
    use crate::tui::SpanRole;

    fn sample_update_display() -> EditDisplay {
        EditDisplay {
            path: "file.rs".into(),
            kind: EditKind::Update,
            prior_existence_unknown: false,
            hunks: vec![DiffHunk {
                header: "@@ -1,1 +1,1 @@".into(),
                lines: vec![
                    DiffLine {
                        old_line: Some(1),
                        new_line: None,
                        kind: DiffLineKind::Delete,
                        text: "old".into(),
                    },
                    DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: DiffLineKind::Insert,
                        text: "new".into(),
                    },
                ],
            }],
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
        }
    }

    fn render_edit(display: &EditDisplay) -> Vec<ToolLogicalLine> {
        render_edit_with_output(display, "")
    }

    fn render_edit_with_output(display: &EditDisplay, output: &str) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::Edit(display.clone());
        render(RenderToolContext {
            name: "edit_file",
            display: Some(&data),
            output,
            output_base_offset: 0,
            output_truncated: false,
            cwd: None,
        })
    }

    fn replacement(old: &str, new: &str) -> EditDisplay {
        let mut edit = sample_update_display();
        let pair = &mut edit.hunks[0].lines;
        pair[0].old_line = Some(19);
        pair[0].text = old.into();
        pair[1].new_line = Some(19);
        pair[1].text = new.into();
        edit
    }

    fn projected(edit: &EditDisplay) -> Vec<ToolLogicalLine> {
        crate::tui::tool_display::render_tool_body(RenderToolContext {
            name: "edit_file",
            display: Some(&ToolDisplayData::Edit(edit.clone())),
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            cwd: None,
        })
        .lines
    }

    fn focused(rows: &[ToolLogicalLine]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .filter(|s| s.style.underline)
                    .map(|s| s.text.as_str())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn records_5c_ranges() {
        use super::changed_ranges;
        assert_eq!(
            changed_ranges("    c >= 400", "    c >= 500"),
            Some((9..12, 9..12))
        );
        assert_eq!(changed_ranges("x４００", "x５００"), Some((1..10, 1..10)));
        assert_eq!(changed_ranges("旧", "新"), None);
        assert_eq!(changed_ranges("a b", "a  b"), None);
        assert_eq!(changed_ranges("aaa", "aaa"), None);
        assert_eq!(changed_ranges("xabab", "xabbab"), Some((3..3, 3..4)));
    }

    #[test]
    fn records_5c_changed_tokens() {
        let edit = replacement("    c >= 400", "    c >= 500");
        let mut rows = projected(&edit);
        let text = |rows: &[ToolLogicalLine]| rows.iter().map(row_text).collect::<Vec<_>>();
        let offsets = |rows: &[ToolLogicalLine]| {
            rows.iter()
                .flat_map(|r| r.spans.iter().skip(2))
                .flat_map(|s| s.source_range.clone().unwrap())
                .collect::<Vec<_>>()
        };
        let text_before = text(&rows);
        let offsets_before = offsets(&rows);
        assert_eq!(focused(&super::render_display(&edit)), ["", ""]);
        super::layout_update(&edit, &mut rows, 36);
        assert_eq!(text(&rows), text_before);
        assert_eq!(offsets(&rows), offsets_before);
        assert_eq!(focused(&rows), ["400", "500"]);
    }

    #[test]
    fn records_5c_fallbacks() {
        let check = |edit: EditDisplay, expected: &[&str]| {
            let mut rows = projected(&edit);
            super::layout_update(&edit, &mut rows, 15);
            assert_eq!(focused(&rows), expected);
        };
        for (old, new) in [
            ("old", "new"),
            ("a b", "a  b"),
            ("", "x"),
            ("a\tb", "acb"),
            ("a\u{200b}b", "acb"),
            ("a␉b", "acb"),
        ] {
            check(replacement(old, new), &["", ""]);
        }
        let pair = replacement("a old", "a new");
        for kind in [
            DiffLineKind::Context,
            DiffLineKind::Hunk,
            DiffLineKind::Delete,
        ] {
            let mut edit = pair.clone();
            let mut separator = edit.hunks[0].lines[0].clone();
            separator.kind = kind;
            edit.hunks[0].lines.insert(1, separator);
            check(edit, &["", "", ""]);
        }
        let mut split = pair.clone();
        let mut second = split.hunks[0].clone();
        second.lines.remove(0);
        split.hunks[0].lines.pop();
        split.hunks.push(second);
        check(split, &["", "", ""]);
        for (old, new) in [
            ("e\u{301}", "é"),
            ("👩‍💻", "👨‍💻"),
            ("旧", "新"),
            ("a + 42", "b * 53"),
        ] {
            check(
                replacement(&format!("({old})"), &format!("({new})")),
                &[old, new],
            );
        }
    }

    #[test]
    fn records_5c_asymmetric_truncation_skips_both_sides() {
        let truncated = "let threshold = 400 … truncated";
        let shorter = "let threshold = 500";
        for (old, new) in [(truncated, shorter), (shorter, truncated)] {
            let edit = replacement(old, new);
            let mut rows = projected(&edit);
            super::layout_update(&edit, &mut rows, 36);
            assert_eq!(focused(&rows), ["", ""]);
            assert!(row_text(&rows[0]).ends_with(old));
            assert!(row_text(&rows[1]).ends_with(new));
        }
    }

    #[test]
    fn records_5c_wrap_preserves_focus() {
        let edit = replacement("let threshold = 123400789;", "let threshold = 123500789;");
        let mut rows = projected(&edit);
        super::layout_update(&edit, &mut rows, 13);
        for (row, expected) in rows.iter().zip(["123400789", "123500789"]) {
            let wrapped = crate::tui::wrap::wrap_spans(&row.spans, 7);
            assert!(wrapped.len() > 2);
            let text: String = wrapped
                .iter()
                .flatten()
                .filter(|s| s.style.underline)
                .map(|s| s.text.as_str())
                .collect();
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn cancelled_edit_body_leads_with_reason_then_colored_hunks() {
        let lines = render_edit_with_output(&sample_update_display(), "cancelled");
        let text = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("cancelled"), "{text}");
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolDiffInsert && span.style.bg.is_some())
        }));
        assert!(!text.contains("+++ "), "{text}");
    }

    fn row_text(line: &ToolLogicalLine) -> String {
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    #[test]
    fn edit_diff_keeps_keycaps_whole_across_markdown_highlight_boundaries() {
        let mut display = sample_update_display();
        display.path = "README.md".into();
        let keys = "1\u{fe0f}\u{20e3} *\u{fe0f}\u{20e3} #\u{fe0f}\u{20e3}";
        display.hunks[0].lines[1].text = format!("{keys} end\u{202e}");
        let lines = render_edit(&display);
        assert_eq!(row_text(&lines[1]), format!("1 + {keys} end⟨U+202E⟩"));
        // Wrapping operates per span, so matching the concatenated text is
        // insufficient if the highlighter separated '*' from its selector.
        for key in keys.split_whitespace() {
            assert!(lines[1].spans.iter().any(|span| span.text.contains(key)));
        }
        let style = |needle: &str| {
            lines[1]
                .spans
                .iter()
                .find(|s| s.text.contains(needle))
                .unwrap()
                .style
        };
        assert_ne!(style("*"), style("end"));
    }

    #[test]
    fn edit_diff_reveals_invisible_changes_in_json_keys_and_values() {
        let mut display = sample_update_display();
        display.path = "settings.json".into();
        display.hunks[0].lines[0].text = r#"{"userName":"admin","id":"A"}"#.into();
        let changed = "{\"user\u{200c}Name\":\"ad\u{200d}min\",\"id\":\"A\u{fe0f}\"}";
        display.hunks[0].lines[1].text = changed.into();
        let lines = render_edit(&display);
        assert_eq!(row_text(&lines[0]), r#"1 - {"userName":"admin","id":"A"}"#);
        assert_eq!(
            row_text(&lines[1]),
            r#"1 + {"user⟨U+200C⟩Name":"ad⟨U+200D⟩min","id":"A⟨U+FE0F⟩"}"#
        );
        assert_eq!(display.hunks[0].lines[1].text, changed);
    }

    #[test]
    fn edit_diff_distinguishes_shaping_from_unrelated_hidden_modifiers() {
        let mut display = sample_update_display();
        display.path = "unicode.txt".into();
        let shaped = "👩🏽\u{200d}💻 1\u{fe0f}\u{20e3} بَ\u{200c}ب क्\u{200d}ष";
        display.hunks[0].lines[0].text = shaped.into();
        display.hunks[0].lines[1].text =
            "x\u{e0100} 文\u{200d}字 👩\u{200c}💻 A\u{200d}💻 1\u{fe0f} X\u{180b}".into();
        let lines = render_edit(&display);
        assert_eq!(row_text(&lines[0]), format!("1 - {shaped}"));
        assert_eq!(
            row_text(&lines[1]),
            "1 + x⟨U+E0100⟩ 文⟨U+200D⟩字 👩⟨U+200C⟩💻 A⟨U+200D⟩💻 1⟨U+FE0F⟩ X⟨U+180B⟩"
        );
    }

    #[test]
    fn edit_diff_keeps_joined_glyphs_but_marks_isolated_formatting_characters() {
        let mut display = sample_update_display();
        display.path = "unicode.txt".into();
        let joined = "❤\u{fe0f}\u{200d}🔥 葛\u{e0100} ب\u{200d}ب";
        display.hunks[0].lines[0].text = joined.into();
        display.hunks[0].lines[1].text = "\u{200d} \u{200c} \u{fe0f}".into();
        let lines = render_edit(&display);
        assert_eq!(row_text(&lines[0]), format!("1 - {joined}"));
        assert_eq!(row_text(&lines[1]), "1 + ⟨U+200D⟩ ⟨U+200C⟩ ⟨U+FE0F⟩");
    }

    #[test]
    fn edit_diff_control_characters_cannot_erase_or_reorder_a_review_row() {
        let mut display = sample_update_display();
        let raw = "head\rtail\tend\u{1b}\u{202e}\u{200b}";
        display.hunks[0].lines[0].text = raw.to_owned();
        display.hunks[0].lines[1].text = "head␍tail␉end␛⟨U+202E⟩⟨U+200B⟩".into();
        let lines = render_edit(&display);
        let old = row_text(&lines[0]);
        let new = row_text(&lines[1]);
        assert_eq!(old, "1 - head␍tail␉end␛⟨U+202E⟩⟨U+200B⟩");
        assert_ne!(
            &old[4..],
            &new[4..],
            "literal symbols must remain distinguishable"
        );
        assert_eq!(display.hunks[0].lines[0].text, raw);
        assert!(new.starts_with("1 + head"));
        assert!(!new.chars().any(char::is_control));
    }

    #[test]
    fn edit_hunk_marks_changes_and_aligns_wrapped_content() {
        let lines = render_edit(&sample_update_display());
        let text = lines.iter().map(row_text).collect::<Vec<_>>().join("\n");
        assert_eq!(text, "1 - old\n1 + new");
        assert!(lines.iter().all(|line| line.hanging_indent == 4));
        let delete = &lines[0];
        let insert = &lines[1];
        assert!(delete.spans.iter().any(|span| {
            span.text == "1"
                && span.style.role == SpanRole::ToolDiffDelete
                && span.style.bg.is_none()
        }));
        assert!(insert.spans.iter().any(|span| {
            span.text == "1"
                && span.style.role == SpanRole::ToolDiffInsert
                && span.style.bg.is_none()
        }));
        assert!(insert.spans.iter().any(|span| {
            span.text == "new"
                && span.style.role == SpanRole::ToolDiffInsert
                && span.style.bg == Some(super::TerminalColor::DiffInsertBg)
        }));
    }

    #[test]
    fn edit_hunk_omits_headers_and_collapses_the_gap() {
        let mut display = sample_update_display();
        display.hunks.push(DiffHunk {
            header: "@@ -20,1 +40,1 @@".into(),
            lines: vec![DiffLine {
                old_line: Some(20),
                new_line: Some(40),
                kind: DiffLineKind::Context,
                text: "later".into(),
            }],
        });
        let lines = render_edit(&display);
        let text = lines.iter().map(row_text).collect::<Vec<_>>().join("\n");
        assert!(!text.contains("@@"), "{text}");
        assert!(text.contains("… 38 unchanged lines"), "{text}");
        assert!(text.contains("40   later"), "{text}");
    }

    #[test]
    fn edit_hunk_gap_uses_singular_for_one_line() {
        let mut display = sample_update_display();
        display.hunks.push(DiffHunk {
            header: String::new(),
            lines: vec![DiffLine {
                old_line: Some(3),
                new_line: Some(3),
                kind: DiffLineKind::Context,
                text: "next".into(),
            }],
        });
        let text = render_edit(&display)
            .iter()
            .map(row_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("… 1 unchanged line\n"), "{text}");
        assert!(!text.contains("unchanged lines"), "{text}");
    }

    #[test]
    fn write_file_without_hunks_shows_preview_not_diff_roles() {
        let display = EditDisplay {
            path: "new.rs".into(),
            kind: EditKind::Create,
            prior_existence_unknown: false,
            hunks: Vec::new(),
            additions: 0,
            deletions: 0,
            line_count: Some(1),
            preview: Some("fn main() {}".into()),
        };
        let lines = render_edit(&display);
        assert!(lines.iter().all(|line| {
            line.spans.iter().all(|span| {
                !matches!(
                    span.style.role,
                    SpanRole::ToolDiffMeta
                        | SpanRole::ToolDiffHunk
                        | SpanRole::ToolDiffInsert
                        | SpanRole::ToolDiffDelete
                )
            })
        }));
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("fn main"))));
    }

    #[test]
    fn bash_diff_never_uses_edit_renderer() {
        assert_eq!(ToolProfile::for_name("bash"), ToolProfile::Execute);
    }

    #[test]
    fn edit_markdown_diff_keeps_syntax_color_on_the_wash() {
        let mut display = sample_update_display();
        display.path = "progress.md".into();
        for line in &mut display.hunks[0].lines {
            line.text = "- **item** — description".into();
        }
        let lines = render_edit(&display);
        for role in [SpanRole::ToolDiffInsert, SpanRole::ToolDiffDelete] {
            let row = lines
                .iter()
                .find(|line| line.spans.iter().any(|span| span.style.role == role))
                .unwrap();
            let marker = if role == SpanRole::ToolDiffInsert {
                "+"
            } else {
                "-"
            };
            assert_eq!(
                row_text(row),
                format!("1 {marker} - **item** — description")
            );
            let body: Vec<_> = row
                .spans
                .iter()
                .filter(|span| span.text.contains("item"))
                .collect();
            assert!(!body.is_empty());
            assert!(body
                .iter()
                .all(|span| span.style.role == role && span.style.bg.is_some()));
            assert!(body.iter().any(|span| span.style.fg.is_some()));
        }
    }
}
