use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::text_selection::SelectionJoiner;
use super::{MdSpan, SpanStyle};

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
#[allow(dead_code)]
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

pub(crate) fn wrap_spans_with_joiners(spans: &[MdSpan], width: usize) -> Vec<WrappedRow> {
    if width == 0 {
        return Vec::new();
    }

    let mut rows: Vec<WrappedRow> = Vec::new();
    let mut line = LineBuf::default();
    let mut joiner = SelectionJoiner::Boundary;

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
                continue;
            }
            let g_width = UnicodeWidthStr::width(grapheme);
            if g_width == 0 {
                line.push(span_idx, start, end, 0, false);
                continue;
            }
            let is_space = grapheme == " ";
            if line.width + g_width <= width {
                line.push(span_idx, start, end, g_width, is_space);
                continue;
            }
            if is_space {
                if !line.is_empty() {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Space;
                }
                continue;
            }
            if line.break_at_last_space() {
                let prefix = line.take_broken_prefix(spans);
                if !prefix.is_empty() {
                    rows.push(WrappedRow {
                        spans: prefix,
                        joiner,
                    });
                    joiner = SelectionJoiner::Space;
                }
            } else if !line.is_empty() {
                rows.push(WrappedRow {
                    spans: line.flush(spans),
                    joiner,
                });
                joiner = SelectionJoiner::Empty;
            }
            if line.width + g_width <= width {
                line.push(span_idx, start, end, g_width, false);
            } else {
                if !line.is_empty() {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Empty;
                }
                line.push(span_idx, start, end, g_width, false);
                if line.width > width {
                    rows.push(WrappedRow {
                        spans: line.flush(spans),
                        joiner,
                    });
                    joiner = SelectionJoiner::Empty;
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
    rows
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

#[derive(Default)]
struct LineBuf {
    pieces: Vec<Piece>,
    width: usize,
    last_space: Option<SpaceMark>,
    broken: Option<Vec<Piece>>,
}

impl LineBuf {
    fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    fn push(&mut self, span_idx: usize, start: usize, end: usize, g_width: usize, is_space: bool) {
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
        }
        self.width += g_width;
    }

    fn break_at_last_space(&mut self) -> bool {
        let Some(space) = self.last_space.take() else {
            return false;
        };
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
        let text = "我是 **nanobuild**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。";
        let width = content_width(80);
        let lines = wrap_display(text, width);
        for line in &lines {
            assert!(!line.contains("23/2026"), "{line}");
            assert!(!line.contains("PM"), "{line} must not append timestamp");
            assert!(UnicodeWidthStr::width(line.as_str()) <= width);
        }
    }

    #[test]
    fn ascii_breaks_on_spaces() {
        let lines = wrap_display("hello world from nanobuild", 11);
        assert_eq!(lines, vec!["hello world", "from", "nanobuild"]);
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
}
