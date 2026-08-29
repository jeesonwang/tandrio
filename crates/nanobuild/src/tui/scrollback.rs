use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::text_selection::{
    point_for_column, selected_cell_range, selected_text, SelectableLine, TextPoint, TextSelection,
};
use super::{
    render_entry_painted_with_cwd, EntryId, LineStyle, PaintedLine, ToolStatus, TranscriptEntry,
    TranscriptModel,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Input,
    Scrollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRegion {
    Body,
    ToolOutput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorPoint {
    Header,
    Content {
        region: ContentRegion,
        source_offset: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub entry_id: EntryId,
    pub point: AnchorPoint,
}

struct CachedLine {
    painted: PaintedLine,
    interactive_header: bool,
}

struct CachedEntry {
    id: EntryId,
    entry_index: usize,
    start_line: usize,
    lines: Vec<CachedLine>,
    snapshot: TranscriptEntry,
}

pub(crate) struct LineHit {
    pub id: EntryId,
    pub interactive: bool,
    pub interactive_header: bool,
}

#[derive(Default)]
pub(crate) struct ScrollbackCache {
    width: usize,
    cwd: Option<PathBuf>,
    entries: Vec<CachedEntry>,
    last_index: HashMap<EntryId, usize>,
    total_lines: usize,
    generation: u64,
}

impl ScrollbackCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn sync(&mut self, model: &TranscriptModel, width: usize) {
        self.sync_with_cwd(model, width, None);
    }

    pub(crate) fn sync_with_cwd(
        &mut self,
        model: &TranscriptModel,
        width: usize,
        cwd: Option<&Path>,
    ) {
        let width = width.max(1);
        let entries = model.entries();
        let cwd_changed = self.cwd.as_deref() != cwd;
        let width_changed = self.width != width || cwd_changed;
        let cached_len = self.entries.len();
        if width_changed {
            self.entries.clear();
            self.width = width;
            self.cwd = cwd.map(Path::to_path_buf);
        }

        let common = self
            .entries
            .iter()
            .zip(entries)
            .take_while(|(cached, entry)| cached.id == entry.id() && cached.snapshot == **entry)
            .count();
        let changed = width_changed || common != cached_len || common != entries.len();
        self.entries.truncate(common);

        let mut start_line = self
            .entries
            .last()
            .map(|entry| entry.start_line + entry.lines.len())
            .unwrap_or(0);
        for cached in &self.entries {
            self.last_index.insert(cached.id, cached.entry_index);
        }
        for (entry_index, entry) in entries.iter().enumerate().skip(common) {
            let lines = cached_lines(entry, width, cwd);
            let len = lines.len();
            self.last_index.insert(entry.id(), entry_index);
            self.entries.push(CachedEntry {
                id: entry.id(),
                entry_index,
                start_line,
                lines,
                snapshot: entry.clone(),
            });
            start_line += len;
        }
        self.total_lines = start_line;
        if changed {
            self.generation = self.generation.saturating_add(1);
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn total_lines(&self) -> usize {
        self.total_lines
    }

    pub(crate) fn visible_painted(&self, offset: usize, height: usize) -> Vec<&PaintedLine> {
        if height == 0 || offset >= self.total_lines {
            return Vec::new();
        }
        let first = self
            .entries
            .partition_point(|entry| entry.start_line + entry.lines.len() <= offset);
        let mut out = Vec::with_capacity(height);
        for entry in self.entries.iter().skip(first) {
            let start = offset.saturating_sub(entry.start_line);
            for line in entry.lines.iter().skip(start) {
                out.push(&line.painted);
                if out.len() == height {
                    return out;
                }
            }
        }
        out
    }

    pub(crate) fn anchor_at(&self, offset: usize) -> Option<ScrollAnchor> {
        let (entry, line) = self.line_at(offset)?;
        Some(ScrollAnchor {
            entry_id: entry.id,
            point: line.painted.anchor,
        })
    }

    pub(crate) fn resolve(&self, model: &TranscriptModel, anchor: &ScrollAnchor) -> usize {
        if model.entry(anchor.entry_id).is_some() {
            return self.resolve_existing(model, anchor);
        }
        let lost = self.last_index.get(&anchor.entry_id).copied().unwrap_or(0);
        match nearest_surviving(model.entries(), lost) {
            Some(id) => self.entry_span(id).map(|(start, _)| start).unwrap_or(0),
            None => 0,
        }
    }

    pub(crate) fn entry_span(&self, id: EntryId) -> Option<(usize, usize)> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| (entry.start_line, entry.lines.len()))
    }

    pub(crate) fn line_hit(&self, offset: usize) -> Option<LineHit> {
        let (entry, line) = self.line_at(offset)?;
        Some(LineHit {
            id: entry.id,
            interactive: matches!(
                entry.snapshot,
                TranscriptEntry::Thought { .. } | TranscriptEntry::Tool { .. }
            ),
            interactive_header: line.interactive_header,
        })
    }

    pub(crate) fn text_point(
        &self,
        offset: usize,
        column: usize,
        exact: bool,
    ) -> Option<TextPoint> {
        let selectable = self.selectable_line(offset)?;
        point_for_column(selectable, offset, column, exact)
    }

    pub(crate) fn nearest_text_point(
        &self,
        offset: usize,
        column: usize,
        anchor: TextPoint,
    ) -> Option<TextPoint> {
        if let Some(point) = self.text_point(offset, column, false) {
            return Some(point);
        }
        if offset >= anchor.line {
            for line in offset.min(self.total_lines)..self.total_lines {
                if let Some(point) = self.text_point(line, column, false) {
                    return Some(point);
                }
            }
            for line in (0..offset.min(self.total_lines)).rev() {
                if let Some(point) = self.text_point(line, usize::MAX, false) {
                    return Some(point);
                }
            }
        } else {
            for line in (0..=offset.min(self.total_lines.saturating_sub(1))).rev() {
                if let Some(point) = self.text_point(line, column, false) {
                    return Some(point);
                }
            }
            for line in offset.saturating_add(1)..self.total_lines {
                if let Some(point) = self.text_point(line, 0, false) {
                    return Some(point);
                }
            }
        }
        None
    }

    pub(crate) fn selected_text(&self, selection: TextSelection) -> Option<String> {
        selected_text(selection, |line| self.selectable_line(line).cloned())
    }

    pub(crate) fn selected_cells(
        &self,
        selection: TextSelection,
        offset: usize,
    ) -> Option<std::ops::Range<usize>> {
        let selectable = self.selectable_line(offset)?;
        selected_cell_range(selection, offset, selectable)
    }

    fn entries_in_view(&self, offset: usize, height: usize) -> &[CachedEntry] {
        if height == 0 || offset >= self.total_lines {
            return &[];
        }
        let visible_end = offset.saturating_add(height);
        let first = self
            .entries
            .partition_point(|entry| entry.start_line + entry.lines.len() <= offset);
        let len = self.entries[first..].partition_point(|entry| entry.start_line < visible_end);
        &self.entries[first..first + len]
    }

    pub(crate) fn running_tool_in_view(&self, offset: usize, height: usize) -> bool {
        self.entries_in_view(offset, height).iter().any(|entry| {
            matches!(
                entry.snapshot,
                TranscriptEntry::Tool {
                    status: ToolStatus::Running,
                    ..
                }
            )
        })
    }

    pub(crate) fn user_line_starts(&self) -> Vec<(EntryId, usize)> {
        self.entries
            .iter()
            .filter_map(|entry| match entry.snapshot {
                TranscriptEntry::User { .. } => Some((entry.id, entry.start_line)),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn interactive_in_view(&self, offset: usize, height: usize) -> Vec<EntryId> {
        let visible_end = offset.saturating_add(height);
        let mut ids = Vec::new();
        for entry in &self.entries {
            let end = entry.start_line + entry.lines.len();
            if end <= offset || entry.start_line >= visible_end {
                continue;
            }
            if matches!(
                entry.snapshot,
                TranscriptEntry::Thought { .. } | TranscriptEntry::Tool { .. }
            ) {
                ids.push(entry.id);
            }
        }
        ids
    }

    fn resolve_existing(&self, model: &TranscriptModel, anchor: &ScrollAnchor) -> usize {
        let Some(entry) = model.entry(anchor.entry_id) else {
            return 0;
        };
        let Some(cached) = self.entries.iter().find(|item| item.id == anchor.entry_id) else {
            return 0;
        };
        match anchor.point {
            AnchorPoint::Header => cached.start_line,
            AnchorPoint::Content {
                region,
                source_offset,
            } => {
                let mut offset = source_offset;
                if region == ContentRegion::ToolOutput {
                    if let TranscriptEntry::Tool {
                        output_base_offset,
                        output,
                        ..
                    } = entry
                    {
                        if output.is_empty() {
                            return cached.start_line;
                        }
                        if offset < *output_base_offset {
                            offset = *output_base_offset;
                        }
                    }
                }
                resolve_content_line(cached, region, offset)
            }
        }
    }

    fn line_at(&self, offset: usize) -> Option<(&CachedEntry, &CachedLine)> {
        if offset >= self.total_lines {
            return None;
        }
        let idx = self
            .entries
            .partition_point(|entry| entry.start_line + entry.lines.len() <= offset);
        let entry = self.entries.get(idx)?;
        let line = entry.lines.get(offset - entry.start_line)?;
        Some((entry, line))
    }

    fn selectable_line(&self, offset: usize) -> Option<&SelectableLine> {
        let (_, line) = self.line_at(offset)?;
        line.painted.selectable.as_ref()
    }
}

fn cached_lines(entry: &TranscriptEntry, width: usize, cwd: Option<&Path>) -> Vec<CachedLine> {
    render_entry_painted_with_cwd(entry, width, cwd)
        .into_iter()
        .map(|painted| CachedLine {
            interactive_header: is_interactive_header(entry, &painted),
            painted,
        })
        .collect()
}

fn is_interactive_header(entry: &TranscriptEntry, line: &PaintedLine) -> bool {
    match entry {
        TranscriptEntry::Tool { .. } => matches!(line.style, LineStyle::ToolHeader(_)),
        TranscriptEntry::Thought { .. } => {
            matches!(line.anchor, AnchorPoint::Header)
                && !line
                    .spans
                    .iter()
                    .any(|span| span.text.contains("unavailable"))
        }
        _ => false,
    }
}

fn resolve_content_line(cached: &CachedEntry, region: ContentRegion, offset: u64) -> usize {
    let mut last = None;
    for (i, line) in cached.lines.iter().enumerate() {
        if !anchor_region_matches(line.painted.anchor, region) {
            continue;
        }
        let start = content_start(&line.painted).unwrap_or(0);
        let end = content_end(&line.painted).unwrap_or(start);
        if start <= offset && offset < end {
            return cached.start_line + i;
        }
        if start == end && start == offset {
            return cached.start_line + i;
        }
        if start > offset {
            return cached.start_line + i;
        }
        last = Some(i);
    }
    match last {
        Some(i) => cached.start_line + i,
        None => cached.start_line,
    }
}

fn anchor_region_matches(point: AnchorPoint, region: ContentRegion) -> bool {
    matches!(point, AnchorPoint::Content { region: got, .. } if got == region)
}

fn content_start(line: &PaintedLine) -> Option<u64> {
    line.spans
        .iter()
        .filter_map(|span| span.source_range.as_ref().map(|range| range.start))
        .min()
}

fn content_end(line: &PaintedLine) -> Option<u64> {
    line.spans
        .iter()
        .filter_map(|span| span.source_range.as_ref().map(|range| range.end))
        .max()
}

fn nearest_surviving(entries: &[TranscriptEntry], lost_index: usize) -> Option<EntryId> {
    if entries.is_empty() {
        None
    } else {
        Some(entries[lost_index.min(entries.len() - 1)].id())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use nanobuild_shell::SessionEvent;

    use super::*;
    use crate::tui::TranscriptModel;

    fn now() -> chrono::DateTime<chrono::Local> {
        chrono::Local::now()
    }

    fn tick() -> Instant {
        Instant::now()
    }

    fn sample_model() -> TranscriptModel {
        let mut model = TranscriptModel::default();
        let now = now();
        let tick = tick();
        model.echo_user("hello world", now);
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "alpha beta gamma delta epsilon zeta eta theta ".repeat(4),
            },
            now,
            tick,
        );
        model.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "pondering the details of this wrapping body text".into(),
            },
            now,
            tick,
        );
        let thought = model.interactive_ids()[0];
        model.set_collapsed(thought, false);
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "ls".into(),
            },
            now,
            tick,
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "line-one\nline-two\nline-three\n".into(),
            },
            now,
            tick,
        );
        model
    }

    fn flatten(line: &PaintedLine) -> String {
        line.spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn selection_preserves_semantic_wrap_boundaries() {
        let mut model = TranscriptModel::default();
        model.echo_user("hello world", now());
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 5);

        let selection = TextSelection {
            anchor: cache.text_point(0, 0, true).expect("first character"),
            head: cache.text_point(1, 4, true).expect("last character"),
        };

        assert_eq!(
            cache.selected_text(selection).as_deref(),
            Some("hello world")
        );

        let mut model = TranscriptModel::default();
        model.echo_user("abcdefgh", now());
        cache.sync(&model, 4);
        let selection = TextSelection {
            anchor: cache.text_point(0, 0, true).expect("first character"),
            head: cache.text_point(1, 3, true).expect("last character"),
        };
        assert_eq!(cache.selected_text(selection).as_deref(), Some("abcdefgh"));

        let mut model = TranscriptModel::default();
        model.echo_user("hello\nworld", now());
        cache.sync(&model, 20);
        let selection = TextSelection {
            anchor: cache.text_point(0, 0, true).expect("first character"),
            head: cache.text_point(1, 4, true).expect("last character"),
        };
        assert_eq!(
            cache.selected_text(selection).as_deref(),
            Some("hello\nworld")
        );

        let mut model = TranscriptModel::default();
        model.echo_user("hello\n\nworld", now());
        cache.sync(&model, 20);
        let last = cache.total_lines().saturating_sub(1);
        let selection = TextSelection {
            anchor: cache.text_point(0, 0, true).expect("first character"),
            head: cache.text_point(last, 4, true).expect("last character"),
        };
        assert_eq!(
            cache.selected_text(selection).as_deref(),
            Some("hello\n\nworld")
        );
    }

    #[test]
    fn selection_excludes_headers_status_and_tool_prefix() {
        let mut model = TranscriptModel::default();
        model.echo_user("prompt", now());
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "ls".into(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "tool output".into(),
            },
            now(),
            tick(),
        );
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);

        assert_eq!(cache.text_point(1, 0, true), None, "tool header is chrome");
        assert_eq!(
            cache.text_point(2, 0, true),
            None,
            "tool tree prefix is chrome"
        );
        let start = cache.text_point(2, 4, true).expect("tool output body");
        let end = cache.text_point(2, 14, true).expect("tool output end");
        assert_eq!(
            cache
                .selected_text(TextSelection {
                    anchor: start,
                    head: end,
                })
                .as_deref(),
            Some("tool output")
        );
        assert_eq!(
            cache
                .selected_text(TextSelection {
                    anchor: cache.text_point(0, 0, true).expect("user body"),
                    head: end,
                })
                .as_deref(),
            Some("prompt\ntool output"),
            "selection crossing a tool card excludes its header and tree prefix"
        );
    }

    #[test]
    fn layout_generation_changes_for_fold_reflow_only() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "expanded thought body".into(),
            },
            now(),
            tick(),
        );
        let id = model.interactive_ids()[0];
        model.set_collapsed(id, false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 40);
        let generation = cache.generation();

        cache.sync(&model, 40);
        assert_eq!(cache.generation(), generation, "unchanged layout is stable");

        model.set_collapsed(id, true);
        cache.sync(&model, 40);
        assert!(
            cache.generation() > generation,
            "folding changes visual line mapping without changing transcript content"
        );
    }

    #[test]
    fn entries_in_view_partitions_directly_to_the_visible_span() {
        let model = sample_model();
        let tool_id = model.entries().last().expect("tool entry").id();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 32);
        let (tool_start, _) = cache.entry_span(tool_id).expect("cached tool span");

        let visible = cache.entries_in_view(tool_start, 1);

        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, tool_id);
        assert!(cache.entries_in_view(tool_start, 0).is_empty());
    }

    #[test]
    fn offset_anchor_offset_roundtrip() {
        let model = sample_model();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 32);
        assert!(
            cache.total_lines() > 4,
            "fixture should wrap into several lines"
        );
        for offset in 0..cache.total_lines() {
            let anchor = cache
                .anchor_at(offset)
                .unwrap_or_else(|| panic!("missing anchor at {offset}"));
            let resolved = cache.resolve(&model, &anchor);
            match &anchor.point {
                AnchorPoint::Header => {
                    let (start, _) = cache
                        .entry_span(anchor.entry_id)
                        .expect("header entry must remain in cache");
                    assert_eq!(resolved, start, "header roundtrip at {offset}");
                }
                AnchorPoint::Content { .. } => {
                    assert_eq!(resolved, offset, "content roundtrip at {offset}");
                }
            }
        }
    }

    #[test]
    fn resize_keeps_source_position() {
        let model = sample_model();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 36);
        let offset = (0..cache.total_lines())
            .find(|&i| {
                matches!(
                    cache.anchor_at(i).map(|a| a.point),
                    Some(AnchorPoint::Content {
                        region: ContentRegion::Body,
                        source_offset,
                    }) if source_offset > 0
                )
            })
            .expect("body content line");
        let anchor = cache.anchor_at(offset).unwrap();
        let AnchorPoint::Content {
            source_offset,
            region,
        } = anchor.point
        else {
            panic!("expected content anchor");
        };
        cache.sync(&model, 20);
        let resolved = cache.resolve(&model, &anchor);
        let window = cache.visible_painted(resolved, 1);
        let line = window.first().expect("resolved line");
        let contains = line.spans.iter().any(|span| {
            span.source_range
                .as_ref()
                .is_some_and(|range| range.start <= source_offset && source_offset < range.end)
        });
        assert!(
            contains || content_start(line) == Some(source_offset),
            "resize must keep source {source_offset} in view, got {:?}",
            line.spans
        );
        match cache.anchor_at(resolved).unwrap().point {
            AnchorPoint::Content {
                region: got_region, ..
            } => assert_eq!(got_region, region),
            other => panic!("expected content after resize, got {other:?}"),
        }
    }

    #[test]
    fn thought_fold_falls_back_to_header() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "a folded thought body that should disappear".into(),
            },
            now(),
            tick(),
        );
        let id = model.interactive_ids()[0];
        model.set_collapsed(id, false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 40);
        let body_offset = (0..cache.total_lines())
            .find(|&i| {
                cache.anchor_at(i).is_some_and(|a| {
                    a.entry_id == id
                        && matches!(
                            a.point,
                            AnchorPoint::Content {
                                region: ContentRegion::Body,
                                ..
                            }
                        )
                })
            })
            .expect("expanded thought body");
        let anchor = cache.anchor_at(body_offset).unwrap();
        model.set_collapsed(id, true);
        cache.sync(&model, 40);
        let resolved = cache.resolve(&model, &anchor);
        assert_eq!(resolved, cache.entry_span(id).unwrap().0);
        assert_eq!(
            cache.anchor_at(resolved).unwrap().point,
            AnchorPoint::Header
        );
    }

    #[test]
    fn tool_prefix_eviction_falls_back_to_output_base_offset() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "HEAD-MARKER\n".into(),
            },
            now(),
            tick(),
        );
        let id = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let head_offset = (0..cache.total_lines())
            .find(|&i| {
                cache
                    .visible_painted(i, 1)
                    .first()
                    .is_some_and(|line| flatten(line).contains("HEAD-MARKER"))
            })
            .expect("tool output head");
        let anchor = cache.anchor_at(head_offset).unwrap();
        assert!(
            matches!(
                anchor.point,
                AnchorPoint::Content {
                    region: ContentRegion::ToolOutput,
                    source_offset: 0
                }
            ),
            "head marker should sit at output offset 0, got {:?}",
            anchor.point
        );

        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "y".repeat(16 * 1024 + 64),
            },
            now(),
            tick(),
        );
        let base = match &model.entries()[0] {
            TranscriptEntry::Tool {
                output_base_offset,
                output_truncated: true,
                ..
            } => *output_base_offset,
            other => panic!("{other:?}"),
        };
        assert!(base > 0, "prefix must be evicted");
        cache.sync(&model, 80);
        let via_old = cache.resolve(&model, &anchor);
        let via_base = cache.resolve(
            &model,
            &ScrollAnchor {
                entry_id: id,
                point: AnchorPoint::Content {
                    region: ContentRegion::ToolOutput,
                    source_offset: base,
                },
            },
        );
        assert_eq!(via_old, via_base);
        let resolved_anchor = cache.anchor_at(via_old).unwrap();
        assert_eq!(resolved_anchor.entry_id, id);
        match resolved_anchor.point {
            AnchorPoint::Content {
                region: ContentRegion::ToolOutput,
                source_offset,
            } => assert!(
                source_offset >= base,
                "clamped output offset {source_offset} < base {base}"
            ),
            AnchorPoint::Header => {}
            other => panic!("evicted tool should stay on the tool, got {other:?}"),
        }
    }

    #[test]
    fn tool_truncation_notice_roundtrips_to_output_base_offset() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "HEAD-MARKER\n".into(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "y".repeat(16 * 1024 + 64),
            },
            now(),
            tick(),
        );
        let (id, base) = match &model.entries()[0] {
            TranscriptEntry::Tool {
                id,
                output_base_offset,
                output_truncated: true,
                ..
            } => (*id, *output_base_offset),
            other => panic!("{other:?}"),
        };
        assert!(base > 0, "prefix must be evicted");

        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let notice = (0..cache.total_lines())
            .find(|&i| {
                cache
                    .visible_painted(i, 1)
                    .first()
                    .is_some_and(|line| flatten(line).contains("earlier output hidden"))
            })
            .expect("truncation notice");
        let (start, _) = cache.entry_span(id).unwrap();
        assert_ne!(notice, start, "notice sits under the tool header");

        let anchor = cache.anchor_at(notice).unwrap();
        assert_eq!(anchor.entry_id, id);
        assert_eq!(
            anchor.point,
            AnchorPoint::Content {
                region: ContentRegion::ToolOutput,
                source_offset: base,
            },
            "truncation notice must be ToolOutput at output_base_offset, not Header"
        );
        assert_eq!(cache.resolve(&model, &anchor), notice);

        cache.sync(&model, 60);
        let resolved = cache.resolve(&model, &anchor);
        let (start, _) = cache.entry_span(id).unwrap();
        assert_ne!(resolved, start, "rebuild must not jump to the tool header");
        assert_eq!(
            cache.anchor_at(resolved).unwrap().point,
            AnchorPoint::Content {
                region: ContentRegion::ToolOutput,
                source_offset: base,
            }
        );
    }

    #[test]
    fn thought_details_unavailable_is_body_not_header() {
        let mut model = TranscriptModel::default();
        model.replace_items(&[nanobuild_types::ConversationItem::Reasoning(
            nanobuild_types::ReasoningItem {
                scope: nanobuild_types::ProviderScope::new(
                    nanobuild_types::ApiBackend::Responses,
                    "test",
                    "test-model",
                ),
                text: None,
                encrypted: Some("opaque".into()),
                id: None,
                raw: None,
            },
        )]);
        let id = model.interactive_ids()[0];
        model.set_collapsed(id, false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let notice = (0..cache.total_lines())
            .find(|&i| {
                cache
                    .visible_painted(i, 1)
                    .first()
                    .is_some_and(|line| flatten(line).contains("Thought details unavailable"))
            })
            .expect("unavailable line");
        let (start, _) = cache.entry_span(id).unwrap();
        assert_ne!(notice, start);
        let anchor = cache.anchor_at(notice).unwrap();
        assert_eq!(
            anchor.point,
            AnchorPoint::Content {
                region: ContentRegion::Body,
                source_offset: 0,
            },
            "unavailable placeholder must be Body, not Header"
        );
        assert_eq!(cache.resolve(&model, &anchor), notice);
    }

    #[test]
    fn blank_content_line_roundtrips_without_jumping_to_entry_start() {
        let mut model = TranscriptModel::default();
        model.echo_user("hello\n\nworld", now());
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "para\n\n```\nkeep\n\nlater\n```".into(),
            },
            now(),
            tick(),
        );
        let user_id = model.entries()[0].id();
        let assistant_id = model.entries()[1].id();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);

        let blanks: Vec<(usize, ScrollAnchor)> = (0..cache.total_lines())
            .filter_map(|offset| {
                let line = cache.visible_painted(offset, 1).into_iter().next()?;
                if !flatten(line).trim().is_empty() {
                    return None;
                }
                Some((offset, cache.anchor_at(offset)?))
            })
            .collect();
        assert!(
            blanks.len() >= 3,
            "user \\n\\n plus markdown paragraph and fenced blanks, got {blanks:?}"
        );

        for (offset, anchor) in &blanks {
            let (start, _) = cache.entry_span(anchor.entry_id).expect("blank line entry");
            assert_ne!(
                *offset, start,
                "blank line at {offset} must not be the entry start"
            );
            match anchor.point {
                AnchorPoint::Content {
                    region: ContentRegion::Body,
                    source_offset,
                } => assert!(
                    source_offset > 0,
                    "blank at {offset} needs a body offset, not the entry start"
                ),
                other => panic!("blank at {offset} must be Body, not {other:?}"),
            }
            assert_eq!(
                cache.resolve(&model, anchor),
                *offset,
                "blank at {offset} must roundtrip to itself, not the entry first line"
            );
        }
        assert!(blanks.iter().any(|(_, a)| a.entry_id == user_id));
        assert!(blanks.iter().any(|(_, a)| a.entry_id == assistant_id));

        cache.sync(&model, 20);
        for (offset, anchor) in &blanks {
            let resolved = cache.resolve(&model, anchor);
            let (start, _) = cache.entry_span(anchor.entry_id).unwrap();
            assert_ne!(
                resolved, start,
                "resize from blank {offset} must not jump to the entry first line"
            );
            match cache.anchor_at(resolved).unwrap().point {
                AnchorPoint::Content {
                    region: ContentRegion::Body,
                    source_offset,
                } => {
                    let AnchorPoint::Content {
                        source_offset: expected,
                        ..
                    } = anchor.point
                    else {
                        unreachable!();
                    };
                    assert_eq!(source_offset, expected);
                }
                other => panic!("resize must keep body anchor, got {other:?}"),
            }
        }
    }

    #[test]
    fn deleted_entry_selects_nearest_survivor() {
        let mut old = TranscriptModel::default();
        let now = now();
        old.echo_user("a", now);
        old.echo_user("b", now);
        old.echo_user("c", now);
        let lost = old.entries()[1].id();
        let mut cache = ScrollbackCache::new();
        cache.sync(&old, 40);
        let anchor = ScrollAnchor {
            entry_id: lost,
            point: AnchorPoint::Header,
        };

        let mut new = TranscriptModel::default();
        new.echo_user("a", now);
        new.echo_user("c", now);
        cache.sync(&new, 40);
        let resolved = cache.resolve(&new, &anchor);
        let survivor = new.entries()[1].id();
        assert_eq!(resolved, cache.entry_span(survivor).unwrap().0);
    }

    #[test]
    fn visible_lines_extracts_window_without_full_scan_result() {
        let mut model = TranscriptModel::default();
        let now = now();
        for i in 0..12 {
            model.echo_user(&format!("row-{i}"), now);
        }
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 40);
        let window = cache.visible_painted(5, 3);
        assert_eq!(window.len(), 3);
        assert!(flatten(window[0]).contains("row-5"));
        assert!(flatten(window[2]).contains("row-7"));
    }
}
