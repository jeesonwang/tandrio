use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::text_selection::SelectionJoiner;
use super::{MdSpan, SpanRole, SpanStyle};

pub const TIMESTAMP_COLS: usize = 11;

pub fn content_width(term_width: usize) -> usize {
    if term_width < 40 {
        term_width
    } else {
        term_width.saturating_sub(TIMESTAMP_COLS)
    }
}

/// Wrap by unicode display width. ASCII breaks on spaces; CJK may break
/// between graphemes; overlong tokens split by width. `width == 0` → empty.
///
/// Implemented as a single-span [`wrap_spans`] then join so User/Thought/Tool
/// output share the same grapheme primitive as Assistant Markdown.
pub fn wrap_display(text: &str, width: usize) -> Vec<String> {
    wrap_spans(
        &[MdSpan {
            text: text.to_string(),
            style: SpanStyle::default(),
            source_range: None,
        }],
        width,
    )
    .into_iter()
    .map(|row| row.into_iter().map(|span| span.text).collect())
    .collect()
}

pub fn wrap_spans(spans: &[MdSpan], width: usize) -> Vec<Vec<MdSpan>> {
    wrap_spans_with_joiners(spans, width)
        .into_iter()
        .map(|row| row.spans)
        .collect()
}

pub(crate) struct WrappedRow {
    pub spans: Vec<MdSpan>,
    pub joiner: SelectionJoiner,
}

pub(crate) struct WrapOptions {
    pub width: usize,
    pub hanging_indent: usize,
    pub preserve_whitespace: bool,
}

pub(crate) fn wrap_spans_with_joiners(spans: &[MdSpan], width: usize) -> Vec<WrappedRow> {
    wrap_spans_with_options(
        spans,
        WrapOptions {
            width,
            hanging_indent: 0,
            preserve_whitespace: false,
        },
    )
}

pub(crate) fn wrap_spans_with_options(spans: &[MdSpan], options: WrapOptions) -> Vec<WrappedRow> {
    let width = options.width;
    if width == 0 {
        return Vec::new();
    }
    let hanging = options.hanging_indent.min(width.saturating_sub(1));
    let cont_width = width.saturating_sub(hanging).max(1);

    let mut rows: Vec<WrappedRow> = Vec::new();
    let mut line = LineBuf::default();
    let mut joiner = SelectionJoiner::Boundary;
    let mut limit = width;

    for (span_idx, span) in spans.iter().enumerate() {
        for (start, grapheme) in span.text.grapheme_indices(true) {
            let end = start + grapheme.len();
            let newline = grapheme.contains('\n');
            if newline {
                let row = line.flush(spans);
                if row.is_empty() {
                    rows.push(WrappedRow {
                        spans: vec![MdSpan {
                            text: String::new(),
                            style: span.style,
                            source_range: slice_range(&span.source_range, start, start),
                        }],
                        joiner,
                    });
                } else {
                    rows.push(WrappedRow { spans: row, joiner });
                }
                joiner = SelectionJoiner::Newline;
                limit = width;
                continue;
            }
            let g_width = UnicodeWidthStr::width(grapheme);
            if g_width == 0 {
                line.push(span_idx, start, end, 0, false, false);
                continue;
            }
            let is_space = grapheme == " ";
            let is_punct = grapheme == "/" || grapheme == "-";
            if line.width + g_width <= limit {
                line.push(span_idx, start, end, g_width, is_space, is_punct);
                continue;
            }
            if options.preserve_whitespace {
                if !line.is_empty() {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Empty;
                    limit = cont_width;
                }
                line.push(span_idx, start, end, g_width, false, false);
                continue;
            }
            if is_space {
                if !line.is_empty() {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Space;
                    limit = cont_width;
                }
                continue;
            }
            let closing_phrase = matches!(span.style.role, SpanRole::Plain | SpanRole::Link)
                && closes_cjk_phrase(grapheme)
                && line.break_before_cjk_suffix(spans, cont_width.saturating_sub(g_width));
            if closing_phrase || line.break_at_cjk_boundary(spans, grapheme, span.style.role) {
                rows.push(WrappedRow {
                    spans: line.take_broken_prefix(spans),
                    joiner,
                });
                joiner = SelectionJoiner::Empty;
                limit = cont_width;
            } else if line.break_at_last_space(hanging) {
                let prefix = line.take_broken_prefix(spans);
                if !prefix.is_empty() {
                    rows.push(WrappedRow {
                        spans: prefix,
                        joiner,
                    });
                    joiner = SelectionJoiner::Space;
                    limit = cont_width;
                }
            } else if line.break_at_last_punct(hanging) {
                let prefix = line.take_broken_prefix(spans);
                if !prefix.is_empty() {
                    rows.push(WrappedRow {
                        spans: prefix,
                        joiner,
                    });
                    joiner = SelectionJoiner::Empty;
                    limit = cont_width;
                }
            } else if !line.is_empty() {
                rows.push(WrappedRow {
                    spans: line.flush(spans),
                    joiner,
                });
                joiner = SelectionJoiner::Empty;
                limit = cont_width;
            }
            if line.width + g_width <= limit {
                line.push(span_idx, start, end, g_width, false, is_punct);
            } else {
                if !line.is_empty() {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Empty;
                    limit = cont_width;
                }
                line.push(span_idx, start, end, g_width, false, is_punct);
                if line.width > limit {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Empty;
                    limit = cont_width;
                }
            }
        }
    }

    if !line.is_empty() {
        rows.push(WrappedRow {
            spans: line.flush(spans),
            joiner,
        });
    }
    if !options.preserve_whitespace {
        rebalance_orphan_extensions(&mut rows, width, hanging);
    }
    apply_hanging_indent(&mut rows, hanging);
    rows
}

fn closes_cjk_phrase(grapheme: &str) -> bool {
    "，。！？、；：）》」』】〕〉〗〙〛…％".contains(grapheme)
}

fn cjk_grapheme(grapheme: &str) -> bool {
    grapheme.chars().next().is_some_and(|ch| {
        matches!(ch as u32,
            0x2e80..=0x2fff | 0x3040..=0x30ff | 0x3400..=0x9fff |
            0xac00..=0xd7af | 0xf900..=0xfaff | 0x20000..=0x3ffff
        )
    })
}

fn opens_phrase(grapheme: &str) -> bool {
    "（《「『【〔〈〖〘〚([{".contains(grapheme)
}

#[derive(Clone, Copy)]
struct Piece {
    span_idx: usize,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct SpaceMark {
    piece_idx: usize,
    start: usize,
    end: usize,
    width_before: usize,
    space_width: usize,
}

#[derive(Clone, Copy)]
struct PunctMark {
    piece_idx: usize,
    end: usize,
    width_after: usize,
}

#[derive(Default)]
struct LineBuf {
    pieces: Vec<Piece>,
    width: usize,
    last_space: Option<SpaceMark>,
    last_punct: Option<PunctMark>,
    broken: Option<Vec<Piece>>,
}

impl LineBuf {
    fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    fn push(
        &mut self,
        span_idx: usize,
        start: usize,
        end: usize,
        g_width: usize,
        is_space: bool,
        is_punct: bool,
    ) {
        if let Some(last) = self.pieces.last_mut() {
            if last.span_idx == span_idx && last.end == start {
                last.end = end;
            } else {
                self.pieces.push(Piece {
                    span_idx,
                    start,
                    end,
                });
            }
        } else {
            self.pieces.push(Piece {
                span_idx,
                start,
                end,
            });
        }
        if is_space {
            self.last_space = Some(SpaceMark {
                piece_idx: self.pieces.len() - 1,
                start,
                end,
                width_before: self.width,
                space_width: g_width,
            });
        } else if is_punct {
            self.last_punct = Some(PunctMark {
                piece_idx: self.pieces.len() - 1,
                end,
                width_after: self.width + g_width,
            });
        }
        self.width += g_width;
    }

    fn break_at_last_space(&mut self, hanging: usize) -> bool {
        let Some(space) = self
            .last_space
            .filter(|space| space.width_before >= hanging)
        else {
            return false;
        };
        self.last_space = None;
        let mut left = self.pieces[..space.piece_idx].to_vec();
        let piece = self.pieces[space.piece_idx];
        if space.start > piece.start {
            left.push(Piece {
                span_idx: piece.span_idx,
                start: piece.start,
                end: space.start,
            });
        }
        let mut right = Vec::new();
        if space.end < piece.end {
            right.push(Piece {
                span_idx: piece.span_idx,
                start: space.end,
                end: piece.end,
            });
        }
        right.extend_from_slice(&self.pieces[space.piece_idx + 1..]);
        self.broken = Some(left);
        self.pieces = right;
        self.width = self
            .width
            .saturating_sub(space.width_before + space.space_width);
        self.last_space = None;
        self.last_punct = None;
        true
    }

    fn break_at_last_punct(&mut self, hanging: usize) -> bool {
        let Some(punct) = self
            .last_punct
            .take()
            .filter(|punct| punct.width_after > hanging)
        else {
            return false;
        };
        self.break_at(punct)
    }

    fn break_at(&mut self, punct: PunctMark) -> bool {
        if punct.width_after == 0 || punct.piece_idx >= self.pieces.len() {
            return false;
        }
        let piece = self.pieces[punct.piece_idx];
        if punct.end <= piece.start || punct.end > piece.end {
            return false;
        }
        let mut left = self.pieces[..punct.piece_idx].to_vec();
        left.push(Piece {
            span_idx: piece.span_idx,
            start: piece.start,
            end: punct.end,
        });
        let mut right = Vec::new();
        if punct.end < piece.end {
            right.push(Piece {
                span_idx: piece.span_idx,
                start: punct.end,
                end: piece.end,
            });
        }
        right.extend_from_slice(&self.pieces[punct.piece_idx + 1..]);
        if left.is_empty() {
            return false;
        }
        self.broken = Some(left);
        self.pieces = right;
        self.width = self.width.saturating_sub(punct.width_after);
        self.last_space = None;
        self.last_punct = None;
        true
    }

    fn break_at_cjk_boundary(&mut self, spans: &[MdSpan], next: &str, next_role: SpanRole) -> bool {
        let mut previous = None;
        let mut candidate = None;
        let mut width = 0;
        let pieces = self.pieces.iter().enumerate().flat_map(|(index, piece)| {
            spans[piece.span_idx].text[piece.start..piece.end]
                .grapheme_indices(true)
                .map(move |(offset, text)| {
                    (
                        index,
                        piece.start + offset,
                        text,
                        spans[piece.span_idx].style.role,
                    )
                })
        });
        for (index, start, text, role) in
            pieces.chain(std::iter::once((self.pieces.len(), 0, next, next_role)))
        {
            if let Some((mark, prev, prev_role)) = previous {
                let prose = |role| matches!(role, SpanRole::Plain | SpanRole::Link);
                if prose(role)
                    && prose(prev_role)
                    && (cjk_grapheme(text) || cjk_grapheme(prev) || closes_cjk_phrase(prev))
                    && !opens_phrase(prev)
                    && !closes_cjk_phrase(text)
                    && !text.chars().all(char::is_whitespace)
                    && !prev.chars().all(char::is_whitespace)
                {
                    candidate = Some(mark);
                }
            }
            width += UnicodeWidthStr::width(text);
            previous = Some((
                PunctMark {
                    piece_idx: index,
                    end: start + text.len(),
                    width_after: width,
                },
                text,
                role,
            ));
        }
        let Some(mark) = candidate else { return false };
        if self
            .last_space
            .is_some_and(|space| space.width_before > mark.width_after)
            || self
                .last_punct
                .is_some_and(|punct| punct.width_after > mark.width_after)
        {
            return false;
        }
        self.break_at(mark)
    }

    // Carry the preceding grapheme and any closing punctuation along with the overflow.
    fn break_before_cjk_suffix(&mut self, spans: &[MdSpan], budget: usize) -> bool {
        let mut suffix_width = 0;
        let mut split = None;
        'pieces: for (index, piece) in self.pieces.iter().enumerate().rev() {
            let text = &spans[piece.span_idx].text[piece.start..piece.end];
            for (offset, grapheme) in text.grapheme_indices(true).rev() {
                let cols = UnicodeWidthStr::width(grapheme);
                suffix_width += cols;
                if suffix_width > budget || grapheme == " " {
                    return false;
                }
                if cols > 0 && !closes_cjk_phrase(grapheme) {
                    split = Some((index, piece.start + offset));
                    break 'pieces;
                }
            }
        }
        let Some((index, start)) = split.filter(|_| suffix_width < self.width) else {
            return false;
        };
        let piece = self.pieces[index];
        let mut right = self.pieces.split_off(index);
        right[0].start = start;
        if piece.start < start {
            self.pieces.push(Piece {
                end: start,
                ..piece
            });
        }
        self.broken = Some(std::mem::replace(&mut self.pieces, right));
        self.width = suffix_width;
        self.last_space = None;
        self.last_punct = None;
        true
    }

    fn take_broken_prefix(&mut self, spans: &[MdSpan]) -> Vec<MdSpan> {
        let pieces = self.broken.take().unwrap_or_default();
        pieces_to_spans(pieces, spans)
    }

    fn flush(&mut self, spans: &[MdSpan]) -> Vec<MdSpan> {
        let pieces = std::mem::take(&mut self.pieces);
        self.width = 0;
        self.last_space = None;
        self.last_punct = None;
        self.broken = None;
        pieces_to_spans(pieces, spans)
    }
}

fn pieces_to_spans(pieces: Vec<Piece>, spans: &[MdSpan]) -> Vec<MdSpan> {
    pieces
        .into_iter()
        .filter(|piece| piece.start < piece.end)
        .map(|piece| {
            let span = &spans[piece.span_idx];
            MdSpan {
                text: span.text[piece.start..piece.end].to_string(),
                style: span.style,
                source_range: slice_range(&span.source_range, piece.start, piece.end),
            }
        })
        .collect()
}

fn slice_range(
    range: &Option<std::ops::Range<u64>>,
    start: usize,
    end: usize,
) -> Option<std::ops::Range<u64>> {
    range
        .as_ref()
        .map(|range| range.start + start as u64..range.start + end as u64)
}

fn row_text(row: &WrappedRow) -> String {
    row.spans.iter().map(|span| span.text.as_str()).collect()
}

fn is_orphan_extension(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('.') else {
        return false;
    };
    !rest.is_empty() && rest.len() <= 8 && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn is_continuation_row(joiner: SelectionJoiner) -> bool {
    matches!(joiner, SelectionJoiner::Space | SelectionJoiner::Empty)
}

fn apply_hanging_indent(rows: &mut [WrappedRow], hanging: usize) {
    if hanging == 0 {
        return;
    }
    let pad = " ".repeat(hanging);
    for row in rows {
        if !is_continuation_row(row.joiner) {
            continue;
        }
        row.spans.insert(
            0,
            MdSpan {
                text: pad.clone(),
                style: SpanStyle::default(),
                source_range: None,
            },
        );
    }
}

fn rebalance_orphan_extensions(rows: &mut [WrappedRow], width: usize, hanging: usize) {
    for i in 1..rows.len() {
        if rows[i].joiner != SelectionJoiner::Empty || !is_orphan_extension(&row_text(&rows[i])) {
            continue;
        }
        let row_budget = if is_continuation_row(rows[i].joiner) {
            width.saturating_sub(hanging).max(1)
        } else {
            width
        };
        let prev_width = UnicodeWidthStr::width(row_text(&rows[i - 1]).as_str());
        let cur_width = UnicodeWidthStr::width(row_text(&rows[i]).as_str());
        let steal = 3
            .min(prev_width.saturating_sub(1))
            .min(row_budget.saturating_sub(cur_width));
        if steal == 0 {
            continue;
        }
        let stolen = take_suffix_cols(&mut rows[i - 1], steal);
        if stolen.is_empty() {
            continue;
        }
        let mut spans = stolen;
        spans.append(&mut rows[i].spans);
        rows[i].spans = spans;
    }
}

fn take_suffix_cols(row: &mut WrappedRow, cols: usize) -> Vec<MdSpan> {
    let mut stolen = Vec::new();
    let mut remaining = cols;
    while remaining > 0 && !row.spans.is_empty() {
        let mut span = row.spans.pop().expect("non-empty spans");
        let graphemes: Vec<(usize, &str)> = span.text.grapheme_indices(true).collect();
        let mut cut_at = None;
        for (index, grapheme) in graphemes.iter().rev() {
            let width = UnicodeWidthStr::width(*grapheme);
            if width == 0 {
                if cut_at.is_some() {
                    cut_at = Some(*index);
                }
                continue;
            }
            if width > remaining {
                break;
            }
            remaining -= width;
            cut_at = Some(*index);
            if remaining == 0 {
                break;
            }
        }
        let Some(cut_at) = cut_at else {
            row.spans.push(span);
            break;
        };
        if cut_at == 0 {
            stolen.push(span);
            continue;
        }
        stolen.push(MdSpan {
            text: span.text[cut_at..].to_string(),
            style: span.style,
            source_range: slice_range(&span.source_range, cut_at, span.text.len()),
        });
        span.text.truncate(cut_at);
        if let Some(range) = span.source_range.as_mut() {
            range.end = range.start + cut_at as u64;
        }
        row.spans.push(span);
        break;
    }
    stolen.reverse();
    stolen
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    fn plain(text: &str, start: u64) -> MdSpan {
        MdSpan {
            text: text.to_string(),
            style: SpanStyle::default(),
            source_range: Some(start..start + text.len() as u64),
        }
    }

    fn styled(text: &str, start: u64, style: SpanStyle) -> MdSpan {
        MdSpan {
            text: text.to_string(),
            style,
            source_range: Some(start..start + text.len() as u64),
        }
    }

    #[test]
    fn cjk_regression_does_not_eat_timestamp() {
        let text = "我是 **Tandrio**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。";
        let width = content_width(80);
        let lines = wrap_display(text, width);
        for line in &lines {
            assert!(!line.contains("23/2026"), "{line}");
            assert!(!line.contains("PM"), "{line} must not append timestamp");
            assert!(UnicodeWidthStr::width(line.as_str()) <= width);
        }
    }

    #[test]
    fn soft_wrap_keeps_closing_cjk_punctuation_with_the_preceding_character() {
        assert_eq!(wrap_display("甲乙丙丁。后续", 8), ["甲乙丙", "丁。后续"]);
        assert_eq!(
            wrap_display("甲乙丙丁。）后续", 8),
            ["甲乙丙", "丁。）后", "续"]
        );
        assert_eq!(wrap_display("甲乙丙丁\n。后续", 8), ["甲乙丙丁", "。后续"]);
    }

    #[test]
    fn ascii_breaks_on_spaces() {
        let lines = wrap_display("hello world from tandrio", 11);
        assert_eq!(lines, vec!["hello world", "from", "tandrio"]);
    }

    #[test]
    fn content_width_reserves_timestamp() {
        assert_eq!(content_width(80), 69);
        assert_eq!(content_width(20), 20); // < 40：不留时间列
    }

    #[test]
    fn wrap_display_does_not_split_extended_graphemes() {
        let family = "👨‍👩‍👧‍👦";
        let flag = "🇺🇸";
        let tone = "👍🏽";
        let combining = "e\u{0301}";
        for cluster in [family, flag, tone, combining] {
            assert!(
                cluster.chars().count() > 1,
                "{cluster} should be a multi-char cluster"
            );
            let lines = wrap_display(cluster, 1);
            assert_eq!(
                lines,
                vec![cluster.to_string()],
                "cluster split: {cluster:?}"
            );
            assert_eq!(wrap_display(&format!("a{cluster}b"), 1).len(), 3);
        }
    }

    #[test]
    fn wrap_spans_cjk_and_wide_grapheme_is_terminating() {
        let src = "你好世界";
        let rows = wrap_spans(&[plain(src, 0)], 4);
        let texts: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(texts, vec!["你好".to_string(), "世界".to_string()]);
        assert_eq!(rows[0][0].source_range, Some(0..6));
        assert_eq!(rows[1][0].source_range, Some(6..12));

        let family = "👨‍👩‍👧‍👦";
        let g_width = UnicodeWidthStr::width(family);
        assert!(g_width > 1, "family emoji width is {g_width}");
        let rows = wrap_spans(&[plain(family, 10)], 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].text, family);
        assert_eq!(rows[0][0].source_range, Some(10..10 + family.len() as u64));
    }

    #[test]
    fn wrap_spans_breaks_on_space_across_styles() {
        let bold = SpanStyle {
            bold: true,
            ..SpanStyle::default()
        };
        let spans = vec![plain("hello ", 0), styled("world", 8, bold)];
        let rows = wrap_spans(&spans, 8);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 1);
        assert_eq!(rows[0][0].text, "hello");
        assert_eq!(rows[0][0].source_range, Some(0..5));
        assert!(!rows[0][0].style.bold);
        assert_eq!(rows[1].len(), 1);
        assert_eq!(rows[1][0].text, "world");
        assert!(rows[1][0].style.bold);
        assert_eq!(rows[1][0].source_range, Some(8..13));
    }

    #[test]
    fn wrap_breaks_paths_at_separators_instead_of_orphaning_extensions() {
        let plans = "docs/superpowers/plans/2026-09-03-tool-frame-rendering.md";
        let specs = "docs/superpowers/specs/2026-09-03-tool-frame-rendering-design.md";
        for path in [plans, specs] {
            for width in 8..=path.chars().count() {
                let lines = wrap_display(path, width);
                for line in &lines {
                    assert_ne!(
                        line.trim(),
                        ".md",
                        "width {width} left a dangling extension for {path}: {lines:?}"
                    );
                }
                let joined: String = lines.concat();
                assert_eq!(
                    joined, path,
                    "wrap must not drop path characters: {lines:?}"
                );
            }
        }

        let rows = wrap_display(
            "docs/superpowers/plans/2026-09-03-tool-frame-rendering.md",
            24,
        );
        assert!(
            rows.iter().any(|row| row.ends_with('/')),
            "path wrap should prefer '/' over a mid-token split: {rows:?}"
        );
        assert!(
            rows.last().is_some_and(|row| row.ends_with(".md")),
            "basename plus extension should stay together: {rows:?}"
        );
    }

    #[test]
    fn orphan_extension_rebalancing_preserves_explicit_newlines() {
        assert_eq!(wrap_display("hello\n.md", 80), vec!["hello", ".md"]);
    }

    #[test]
    fn orphan_extension_rebalancing_preserves_wrapped_spaces() {
        assert_eq!(wrap_display("foo .md", 4), vec!["foo", ".md"]);
    }

    #[test]
    fn orphan_extension_rebalancing_respects_wide_grapheme_budget() {
        let rows = wrap_display("你你.md", 4);
        assert_eq!(rows.concat(), "你你.md");
        assert!(
            rows.iter()
                .all(|row| UnicodeWidthStr::width(row.as_str()) <= 4),
            "wrapped rows must stay within the requested display width: {rows:?}"
        );
    }

    #[test]
    fn hanging_indent_applies_to_continuation_rows_only() {
        let spans = vec![MdSpan {
            text: "hello world".into(),
            style: SpanStyle::default(),
            source_range: Some(0..11),
        }];
        let rows = wrap_spans_with_options(
            &spans,
            WrapOptions {
                width: 5,
                hanging_indent: 2,
                preserve_whitespace: false,
            },
        );
        let first: String = rows[0].spans.iter().map(|s| s.text.as_str()).collect();
        let second: String = rows[1].spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(first, "hello");
        assert!(second.starts_with("  "), "{second:?}");
        assert!(
            second.contains("wo") || second.contains("wor"),
            "{second:?}"
        );
    }
}
