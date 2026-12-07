use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::markdown::{MdSpan, SpanRole, SpanStyle};
use super::transcript::{ToolStatus, TranscriptEntry};

const INDICATOR_COLLAPSED: &str = "▸";
const INDICATOR_EXPANDED: &str = "▾";
const ELLIPSIS: &str = "…";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivityKind {
    Read,
    Search,
    List,
}

impl ActivityKind {
    fn from_tool_name(name: &str) -> Option<Self> {
        match name {
            "read_file" => Some(Self::Read),
            "grep" => Some(Self::Search),
            "list_dir" => Some(Self::List),
            _ => None,
        }
    }

    fn verb(self, running: bool) -> &'static str {
        match (self, running) {
            (Self::Read, false) => "Read",
            (Self::Read, true) => "Reading",
            (Self::Search, false) => "Searched",
            (Self::Search, true) => "Searching",
            (Self::List, false) => "Listed",
            (Self::List, true) => "Listing",
        }
    }

    fn noun(self, count: usize) -> &'static str {
        match (self, count == 1) {
            (Self::Read, true) => "file",
            (Self::Read, false) => "files",
            (Self::Search, true) => "pattern",
            (Self::Search, false) => "patterns",
            (Self::List, true) => "dir",
            (Self::List, false) => "dirs",
        }
    }

    fn bucket_label(self, count: usize, running: bool) -> String {
        format!("{} {} {}", self.verb(running), count, self.noun(count))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivityHeader {
    pub buckets: Vec<(ActivityKind, usize, bool)>,
    pub running: usize,
    pub failed: usize,
}

impl ActivityHeader {
    pub(crate) fn status(&self) -> ToolStatus {
        if self.running > 0 {
            ToolStatus::Running
        } else if self.failed > 0 {
            ToolStatus::Failed
        } else {
            ToolStatus::Ok
        }
    }

    pub(crate) fn from_members(members: &[&TranscriptEntry]) -> Self {
        let mut buckets = Vec::new();
        let mut running = 0;
        let mut failed = 0;
        for entry in members {
            let TranscriptEntry::Tool { name, status, .. } = entry else {
                continue;
            };
            let Some(kind) = ActivityKind::from_tool_name(name) else {
                continue;
            };
            let is_running = *status == ToolStatus::Running;
            running += usize::from(is_running);
            failed += usize::from(*status == ToolStatus::Failed);
            if let Some((_, count, has_running)) = buckets
                .iter_mut()
                .find(|(existing, _, _)| *existing == kind)
            {
                *count += 1;
                *has_running |= is_running;
            } else {
                buckets.push((kind, 1, is_running));
            }
        }
        Self {
            buckets,
            running,
            failed,
        }
    }

    pub(crate) fn label(&self) -> String {
        let mut label = self.buckets_text();
        label.push_str(&full_status_text(self.running, self.failed));
        label
    }

    fn buckets_text(&self) -> String {
        self.buckets
            .iter()
            .map(|(kind, count, running)| kind.bucket_label(*count, *running))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(crate) fn spans(&self, expanded: bool, width: usize) -> Vec<MdSpan> {
        if width == 0 {
            return Vec::new();
        }

        let glyph = if expanded {
            INDICATOR_EXPANDED
        } else {
            INDICATOR_COLLAPSED
        };
        let has_status = self.running > 0 || self.failed > 0;
        if width == 1 {
            if self.failed > 0 {
                return vec![role_span("!", SpanRole::ToolFailed)];
            }
            if self.running > 0 {
                return vec![role_span("~", SpanRole::ToolRunning)];
            }
            return vec![role_span(glyph, SpanRole::ToolIndicator)];
        }

        let show_indicator = !has_status || width >= 5;
        let rest = width.saturating_sub(if show_indicator { 2 } else { 0 });
        let full = full_status_text(self.running, self.failed);
        let mut spans = Vec::new();
        if show_indicator {
            spans.push(role_span(glyph, SpanRole::ToolIndicator));
            spans.push(role_span(" ", SpanRole::Plain));
        }
        if display_cols(&full) <= rest {
            let buckets = truncate_right(&self.buckets_text(), rest - display_cols(&full));
            if !buckets.is_empty() {
                spans.push(role_span(buckets, SpanRole::Plain));
            }
            spans.extend(full_status_spans(self.running, self.failed));
            return spans;
        }
        spans.extend(compact_status_spans(self.running, self.failed, rest));
        spans
    }
}

fn full_status_text(running: usize, failed: usize) -> String {
    let mut text = String::new();
    if running > 0 {
        text.push_str(&format!(" · {running} running"));
    }
    if failed > 0 {
        text.push_str(&format!(" · {failed} failed"));
    }
    text
}

fn full_status_spans(running: usize, failed: usize) -> Vec<MdSpan> {
    let mut spans = Vec::new();
    if running > 0 {
        spans.push(role_span(
            format!(" · {running} running"),
            SpanRole::ToolRunning,
        ));
    }
    if failed > 0 {
        spans.push(role_span(
            format!(" · {failed} failed"),
            SpanRole::ToolFailed,
        ));
    }
    spans
}

fn compact_status_spans(running: usize, failed: usize, budget: usize) -> Vec<MdSpan> {
    if failed > 0 && running > 0 {
        let counted = format!("!{failed} ~{running}");
        if display_cols(&counted) <= budget {
            return vec![
                role_span(format!("!{failed}"), SpanRole::ToolFailed),
                role_span(" ", SpanRole::Plain),
                role_span(format!("~{running}"), SpanRole::ToolRunning),
            ];
        }
        if display_cols("!~") <= budget {
            return vec![
                role_span("!", SpanRole::ToolFailed),
                role_span("~", SpanRole::ToolRunning),
            ];
        }
        return vec![role_span("!", SpanRole::ToolFailed)];
    }
    if failed > 0 {
        let counted = format!("!{failed}");
        if display_cols(&counted) <= budget {
            return vec![role_span(counted, SpanRole::ToolFailed)];
        }
        return vec![role_span("!", SpanRole::ToolFailed)];
    }
    if running > 0 {
        let counted = format!("~{running}");
        if display_cols(&counted) <= budget {
            return vec![role_span(counted, SpanRole::ToolRunning)];
        }
        return vec![role_span("~", SpanRole::ToolRunning)];
    }
    Vec::new()
}

fn display_cols(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

fn take_prefix_cols(text: &str, cols: usize) -> &str {
    let mut width = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > cols {
            return &text[..index];
        }
        width += grapheme_width;
    }
    text
}

fn truncate_right(text: &str, budget: usize) -> String {
    if display_cols(text) <= budget {
        return text.to_string();
    }
    if budget == 0 {
        return String::new();
    }
    let ellipsis_width = display_cols(ELLIPSIS);
    if budget < ellipsis_width {
        return take_prefix_cols(text, budget).to_string();
    }
    format!(
        "{}{ELLIPSIS}",
        take_prefix_cols(text, budget - ellipsis_width)
    )
}

fn role_span(text: impl Into<String>, role: SpanRole) -> MdSpan {
    MdSpan {
        text: text.into(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use chrono::Local;
    use protocol::InvocationOutcome;
    use shell::SessionEvent;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    use super::super::markdown::SpanRole;
    use super::super::transcript::{TranscriptEntry, TranscriptModel};
    use super::*;

    fn joined(spans: &[MdSpan]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    fn display_width(spans: &[MdSpan]) -> usize {
        spans
            .iter()
            .map(|span| {
                span.text
                    .graphemes(true)
                    .map(UnicodeWidthStr::width)
                    .sum::<usize>()
            })
            .sum()
    }

    fn has_role(spans: &[MdSpan], role: SpanRole) -> bool {
        spans.iter().any(|span| span.style.role == role)
    }

    fn sample_mixed() -> ActivityHeader {
        ActivityHeader {
            buckets: vec![
                (ActivityKind::Read, 2, false),
                (ActivityKind::Search, 1, true),
            ],
            running: 1,
            failed: 1,
        }
    }

    #[test]
    fn activity_status_survives_narrow_width() {
        let h = ActivityHeader {
            buckets: vec![
                (ActivityKind::Read, 2, false),
                (ActivityKind::Search, 1, true),
            ],
            running: 1,
            failed: 1,
        };
        assert_eq!(
            h.label(),
            "Read 2 files, Searching 1 pattern · 1 running · 1 failed"
        );
        for (width, expected) in [(5, "▸ !~"), (2, "!~"), (1, "!"), (0, "")] {
            let text: String = h
                .spans(false, width)
                .iter()
                .map(|s| s.text.as_str())
                .collect();
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn activity_header_width_budget_keeps_status_roles() {
        let h = sample_mixed();
        assert_eq!(
            joined(&h.spans(false, 80)),
            "▸ Read 2 files, Searching 1 pattern · 1 running · 1 failed"
        );
        assert_eq!(
            joined(&h.spans(true, 80)),
            "▾ Read 2 files, Searching 1 pattern · 1 running · 1 failed"
        );
        for width in [80, 20, 5, 4, 2, 1, 0] {
            let spans = h.spans(false, width);
            assert!(
                display_width(&spans) <= width,
                "width {width} overflowed: {:?}",
                joined(&spans)
            );
            if width >= 2 {
                assert!(
                    has_role(&spans, SpanRole::ToolFailed),
                    "width {width} dropped failed: {:?}",
                    joined(&spans)
                );
                assert!(
                    has_role(&spans, SpanRole::ToolRunning),
                    "width {width} dropped running: {:?}",
                    joined(&spans)
                );
            }
            if width >= 5 {
                assert!(
                    has_role(&spans, SpanRole::ToolIndicator),
                    "width {width} dropped indicator: {:?}",
                    joined(&spans)
                );
            }
            if (2..5).contains(&width) {
                assert!(
                    !has_role(&spans, SpanRole::ToolIndicator),
                    "width {width} kept indicator with status: {:?}",
                    joined(&spans)
                );
            }
        }
        let wide = h.spans(false, 80);
        let running = wide
            .iter()
            .find(|span| span.style.role == SpanRole::ToolRunning)
            .expect("running span");
        let failed = wide
            .iter()
            .find(|span| span.style.role == SpanRole::ToolFailed)
            .expect("failed span");
        assert_eq!(running.text, " · 1 running");
        assert_eq!(failed.text, " · 1 failed");
        assert_eq!(joined(&h.spans(false, 5)), "▸ !~");
        assert_eq!(joined(&h.spans(false, 2)), "!~");
        assert_eq!(joined(&h.spans(false, 1)), "!");
        assert_eq!(joined(&h.spans(false, 0)), "");
        assert!(h.spans(false, 0).is_empty());
    }

    #[test]
    fn activity_header_counts_multiple_failures() {
        let h = ActivityHeader {
            buckets: vec![(ActivityKind::Read, 3, false)],
            running: 0,
            failed: 2,
        };
        assert_eq!(h.label(), "Read 3 files · 2 failed");
        let spans = h.spans(false, 80);
        assert_eq!(joined(&spans), "▸ Read 3 files · 2 failed");
        assert!(has_role(&spans, SpanRole::ToolFailed));
        assert!(!has_role(&spans, SpanRole::ToolRunning));
        assert_eq!(
            spans
                .iter()
                .find(|span| span.style.role == SpanRole::ToolFailed)
                .map(|span| span.text.as_str()),
            Some(" · 2 failed")
        );
        for width in [80, 20, 5, 4, 2, 1] {
            let spans = h.spans(false, width);
            assert!(
                display_width(&spans) <= width,
                "{width} {:?}",
                joined(&spans)
            );
            assert!(
                has_role(&spans, SpanRole::ToolFailed),
                "{width} {:?}",
                joined(&spans)
            );
        }
    }

    #[test]
    fn activity_header_without_status_keeps_indicator() {
        let h = ActivityHeader {
            buckets: vec![
                (ActivityKind::Read, 2, false),
                (ActivityKind::Search, 1, false),
            ],
            running: 0,
            failed: 0,
        };
        assert_eq!(h.label(), "Read 2 files, Searched 1 pattern");
        assert_eq!(
            joined(&h.spans(false, 80)),
            "▸ Read 2 files, Searched 1 pattern"
        );
        for width in [80, 20, 5, 4, 2, 1, 0] {
            let spans = h.spans(false, width);
            assert!(
                display_width(&spans) <= width,
                "{width} {:?}",
                joined(&spans)
            );
            assert!(!has_role(&spans, SpanRole::ToolFailed));
            assert!(!has_role(&spans, SpanRole::ToolRunning));
            if width >= 1 {
                assert!(
                    has_role(&spans, SpanRole::ToolIndicator),
                    "{width} {:?}",
                    joined(&spans)
                );
            }
        }
        assert_eq!(joined(&h.spans(false, 1)), "▸");
        assert_eq!(joined(&h.spans(true, 1)), "▾");
        assert_eq!(joined(&h.spans(false, 0)), "");
    }

    #[test]
    fn activity_header_single_status_running_or_failed() {
        let running = ActivityHeader {
            buckets: vec![(ActivityKind::Search, 1, true)],
            running: 1,
            failed: 0,
        };
        assert_eq!(running.label(), "Searching 1 pattern · 1 running");
        let spans = running.spans(false, 80);
        assert_eq!(joined(&spans), "▸ Searching 1 pattern · 1 running");
        assert!(has_role(&spans, SpanRole::ToolRunning));
        assert!(!has_role(&spans, SpanRole::ToolFailed));
        assert_eq!(joined(&running.spans(false, 1)), "~");
        for width in [80, 20, 5, 4, 2, 1] {
            let spans = running.spans(false, width);
            assert!(display_width(&spans) <= width);
            assert!(has_role(&spans, SpanRole::ToolRunning));
            assert!(!has_role(&spans, SpanRole::ToolFailed));
        }

        let failed = ActivityHeader {
            buckets: vec![(ActivityKind::Read, 1, false)],
            running: 0,
            failed: 1,
        };
        assert_eq!(failed.label(), "Read 1 file · 1 failed");
        let spans = failed.spans(false, 80);
        assert_eq!(joined(&spans), "▸ Read 1 file · 1 failed");
        assert!(has_role(&spans, SpanRole::ToolFailed));
        assert!(!has_role(&spans, SpanRole::ToolRunning));
        assert_eq!(joined(&failed.spans(false, 1)), "!");
        for width in [80, 20, 5, 4, 2, 1] {
            let spans = failed.spans(false, width);
            assert!(display_width(&spans) <= width);
            assert!(has_role(&spans, SpanRole::ToolFailed));
            assert!(!has_role(&spans, SpanRole::ToolRunning));
        }
    }

    fn now() -> chrono::DateTime<chrono::Local> {
        Local::now()
    }

    fn tick() -> Instant {
        Instant::now()
    }

    fn start_tool(model: &mut TranscriptModel, call_id: &str, name: &str) {
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: name.into(),
                summary: name.into(),
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn finish_tool(model: &mut TranscriptModel, call_id: &str, name: &str, ok: bool) {
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: name.into(),
                ok,
                outcome: if ok {
                    InvocationOutcome::Succeeded
                } else {
                    InvocationOutcome::Failed
                },
                summary: if ok { "ok" } else { "failed" }.into(),
                preview: "body".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn start_thought(model: &mut TranscriptModel, text: &str) {
        model.apply_event(
            &SessionEvent::ReasoningDelta { text: text.into() },
            now(),
            tick(),
        );
    }

    fn members(model: &TranscriptModel) -> Vec<&TranscriptEntry> {
        model.entries().iter().collect()
    }

    #[test]
    fn activity_header_first_list_and_repeated_same_path() {
        let mut listed = TranscriptModel::default();
        start_tool(&mut listed, "a", "list_dir");
        finish_tool(&mut listed, "a", "list_dir", true);
        start_tool(&mut listed, "b", "grep");
        finish_tool(&mut listed, "b", "grep", true);
        start_tool(&mut listed, "c", "read_file");
        finish_tool(&mut listed, "c", "read_file", true);
        let header = ActivityHeader::from_members(&members(&listed));
        assert_eq!(
            header.buckets,
            vec![
                (ActivityKind::List, 1, false),
                (ActivityKind::Search, 1, false),
                (ActivityKind::Read, 1, false),
            ]
        );
        assert_eq!(header.running, 0);
        assert_eq!(header.failed, 0);
        assert_eq!(
            header.label(),
            "Listed 1 dir, Searched 1 pattern, Read 1 file"
        );

        let mut repeated = TranscriptModel::default();
        start_tool(&mut repeated, "a", "read_file");
        finish_tool(&mut repeated, "a", "read_file", true);
        start_tool(&mut repeated, "b", "read_file");
        finish_tool(&mut repeated, "b", "read_file", true);
        let header = ActivityHeader::from_members(&members(&repeated));
        assert_eq!(header.buckets, vec![(ActivityKind::Read, 2, false)]);
        assert_eq!(header.label(), "Read 2 files");
    }

    #[test]
    fn activity_header_ignores_thoughts_and_counts_every_status() {
        let mut model = TranscriptModel::default();
        start_thought(&mut model, "plan");
        start_tool(&mut model, "a", "read_file");
        finish_tool(&mut model, "a", "read_file", false);
        start_thought(&mut model, "mid");
        start_tool(&mut model, "b", "read_file");
        start_tool(&mut model, "c", "grep");
        finish_tool(&mut model, "c", "grep", false);
        let mut entries = model.entries().to_vec();
        for entry in &mut entries {
            if let TranscriptEntry::Thought { live, .. } = entry {
                *live = false;
            }
        }
        let refs: Vec<&TranscriptEntry> = entries.iter().collect();
        let header = ActivityHeader::from_members(&refs);
        assert_eq!(
            header.buckets,
            vec![
                (ActivityKind::Read, 2, true),
                (ActivityKind::Search, 1, false),
            ]
        );
        assert_eq!(header.running, 1);
        assert_eq!(header.failed, 2);
        assert_eq!(
            header.label(),
            "Reading 2 files, Searched 1 pattern · 1 running · 2 failed"
        );
    }

    #[test]
    fn right_truncate_does_not_split_cjk() {
        assert_eq!(truncate_right("文件", 0), "");
        assert_eq!(truncate_right("文件", 1), "…");
        assert_eq!(truncate_right("文件", 3), "文…");
        assert_eq!(truncate_right("文件", 4), "文件");
    }
}
