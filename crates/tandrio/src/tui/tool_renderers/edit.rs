use std::ops::Range;
use std::path::Path;

use icu_properties::props::{
    CanonicalCombiningClass, Emoji, EmojiModifier, ExtendedPictographic, JoiningType, Script,
    UnifiedIdeograph,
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
    if !dual && width.saturating_sub(2 + digits + 3) < 12 {
        return omit;
    }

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
        for source in &hunk.lines {
            if source.kind != DiffLineKind::Hunk {
                layout_gutter(source, &mut lines[index], digits, dual, &mut omit[index]);
            }
            index += 1;
        }
    }
    omit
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
