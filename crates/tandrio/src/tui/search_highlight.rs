use crate::config::ThemePreference;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation;

pub(crate) fn subsequence_indices(text: &str, query: &str) -> Option<Vec<usize>> {
    let mut chars = text.chars().enumerate();
    query
        .chars()
        .map(|want| {
            chars
                .find(|(_, got)| got.eq_ignore_ascii_case(&want))
                .map(|(index, _)| index)
        })
        .collect()
}

fn substring_indices(text: &str, query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let folded = text.to_lowercase();
    let query = query.to_lowercase();
    // Unicode lowercase may expand a scalar (for example, İ -> i + dot).
    // Map positions in the folded string back to the original characters.
    let original_indices = text
        .chars()
        .enumerate()
        .flat_map(|(index, ch)| ch.to_lowercase().map(move |_| index));
    let positions: Vec<_> = folded.char_indices().zip(original_indices).collect();
    let mut indices = Vec::new();
    for (start, matched) in folded.match_indices(&query) {
        let end = start + matched.len();
        indices.extend(
            positions
                .iter()
                .filter_map(|&((byte, _), index)| (byte >= start && byte < end).then_some(index)),
        );
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}

pub(crate) fn highlighted_spans(
    theme: ThemePreference,
    text: &str,
    shown: &str,
    indices: &[usize],
    base: Style,
) -> Vec<Span<'static>> {
    let prefix_chars = text
        .chars()
        .zip(shown.chars())
        .take_while(|(original, visible)| original == visible)
        .count();
    let (r, g, b) = theme.colors().accent_primary;
    let highlight = base.fg(Color::Rgb(r, g, b)).add_modifier(Modifier::BOLD);
    let mut char_index = 0;
    let mut spans: Vec<Span<'static>> = Vec::new();
    for grapheme in shown.graphemes(true) {
        let end = char_index + grapheme.chars().count();
        let matched = indices
            .iter()
            .any(|&index| index >= char_index && index < end && index < prefix_chars);
        let style = if matched { highlight } else { base };
        if let Some(last) = spans.last_mut().filter(|span| span.style == style) {
            last.content.to_mut().push_str(grapheme);
        } else {
            spans.push(Span::styled(grapheme.to_string(), style));
        }
        char_index = end;
    }
    spans
}

pub(crate) fn substring_spans(
    theme: ThemePreference,
    text: &str,
    shown: &str,
    query: &str,
    base: Style,
) -> Vec<Span<'static>> {
    highlighted_spans(theme, text, shown, &substring_indices(text, query), base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched_text(spans: &[Span<'_>]) -> String {
        spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn substring_highlight_handles_unicode_case_expansion_and_final_sigma() {
        let text = "İstanbul 中文 ΟΣ";
        for (query, expected) in [("i\u{307}", "İ"), ("中文", "中文"), ("ος", "ΟΣ")] {
            let spans =
                substring_spans(ThemePreference::Oscura, text, text, query, Style::default());
            assert_eq!(matched_text(&spans), expected);
            assert_eq!(
                spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                text
            );
        }
    }

    #[test]
    fn highlight_keeps_combining_sequences_and_emoji_together() {
        let text = "e\u{301} 👩‍💻";
        let spans = highlighted_spans(
            ThemePreference::Oscura,
            text,
            text,
            &[0, 3],
            Style::default(),
        );
        assert_eq!(matched_text(&spans), "e\u{301}👩‍💻");
    }

    #[test]
    fn substring_highlight_marks_repeated_matches_without_coloring_ellipsis() {
        let spans = substring_spans(
            ThemePreference::Oscura,
            "code CODE review",
            "code CODE…",
            "code",
            Style::default(),
        );
        assert_eq!(matched_text(&spans), "codeCODE");
        let spans = substring_spans(
            ThemePreference::Oscura,
            "code-review",
            "code…",
            "review",
            Style::default(),
        );
        assert_eq!(matched_text(&spans), "");
    }
}
