use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
use super::activity::scan_activity;
use super::activity::{
    visible_group_members, ActivityRun, ActivityState, ActivityUnit, InteractionTarget,
};
use super::activity_header::ActivityHeader;
#[cfg(test)]
use super::text_selection::point_for_column;
use super::text_selection::{
    selected_segments, selected_text_with_omissions, Edge, SelectableLine, TextHit, TextPoint,
    TextSelection,
};
use super::{
    render_activity_group, render_entry_painted_with_timestamps, EntryId, LineStyle, PaintedLine,
    SubagentWaitPhase, ToolFrame, ToolStatus, TranscriptEntry, TranscriptModel,
};

const RENDERER_STYLE_GENERATION: u64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Input,
    Scrollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRegion {
    Body,
    ToolOutput,
    ToolDisplay,
    ToolCommand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorPoint {
    Header,
    BeforeOutput,
    After,
    Content {
        region: ContentRegion,
        source_offset: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub target: InteractionTarget,
    pub point: AnchorPoint,
    // Exact screen row is authoritative until the cached layout changes.
    pub(crate) visual: Option<(u64, usize)>,
}

impl ScrollAnchor {
    pub(crate) fn entry_id(self) -> EntryId {
        self.target.entry_id()
    }
}

struct CachedLine {
    painted: PaintedLine,
    interactive_header: bool,
    anchor_entry_id: EntryId,
}

/// First cell whose content or identity might have changed. A stream append
/// often re-renders a whole assistant message, including earlier code blocks.
fn unchanged_prefix(start: usize, old: &[CachedLine], new: &[CachedLine]) -> TextPoint {
    let mut point = TextPoint {
        line: start,
        column: 0,
    };
    for (before, after) in old.iter().zip(new) {
        // Folding can change which header cells copy without changing any glyph.
        if before.anchor_entry_id != after.anchor_entry_id
            || before.painted.copy_omit != after.painted.copy_omit
        {
            break;
        }
        let a = &before.painted.selectable;
        let b = &after.painted.selectable;
        if a == b {
            point.line += 1;
            continue;
        }
        if let (Some(a), Some(b)) = (a, b) {
            if a.display_start == b.display_start && a.joiner == b.joiner {
                point.column = a.display_start;
                for (left, right) in a.text.graphemes(true).zip(b.text.graphemes(true)) {
                    if left != right {
                        break;
                    }
                    point.column += UnicodeWidthStr::width(left);
                }
            }
        }
        break;
    }
    point
}

struct CachedEntry {
    id: EntryId,
    member_ids: Vec<EntryId>,
    entry_index: usize,
    start_line: usize,
    lines: Vec<CachedLine>,
    targets: Vec<InteractionTarget>,
    gap_after: usize,
    snapshot: TranscriptEntry,
    member_keys: Vec<MemberCacheKey>,
    style_generation: u64,
    group_expanded: Option<bool>,
}

struct DisplayEntry<'a> {
    entry_index: usize,
    member_ids: Vec<EntryId>,
    snapshot: Cow<'a, TranscriptEntry>,
    members: Vec<&'a TranscriptEntry>,
    gap_after: usize,
    group: Option<DisplayGroup>,
}

struct DisplayGroup {
    expanded: bool,
    header: ActivityHeader,
}

#[cfg(test)]
impl DisplayEntry<'_> {
    fn snapshot_name(&self) -> &str {
        match self.snapshot.as_ref() {
            TranscriptEntry::Tool { name, .. } => name,
            _ => "",
        }
    }

    fn member_names(&self) -> Vec<&str> {
        self.members
            .iter()
            .map(|member| match member {
                TranscriptEntry::Tool { name, .. } => name.as_str(),
                _ => "",
            })
            .collect()
    }

    fn members_are_original_tools(&self) -> bool {
        !self.members.is_empty()
            && self.members.iter().all(|member| {
                matches!(
                    member,
                    TranscriptEntry::Tool { name, .. }
                        if name.as_str() != "activity_group"
                ) && !std::ptr::eq(*member, self.snapshot.as_ref())
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MemberCacheKey {
    entry: TranscriptEntry,
}

pub(crate) struct LineHit {
    pub target: InteractionTarget,
    pub interactive: bool,
    pub interactive_header: bool,
}

pub(crate) struct ScrollbackCache {
    width: usize,
    cwd: Option<PathBuf>,
    entries: Vec<CachedEntry>,
    gap_line: PaintedLine,
    last_index: HashMap<EntryId, usize>,
    total_lines: usize,
    generation: u64,
    unchanged_until: TextPoint,
    render_revision: Option<u64>,
    activity_revision: Option<u64>,
    session_epoch: Option<u64>,
    style_generation: u64,
    show_timestamps: bool,
    #[cfg(test)]
    display_builds: usize,
}

impl Default for ScrollbackCache {
    fn default() -> Self {
        Self {
            width: 0,
            cwd: None,
            entries: Vec::new(),
            gap_line: PaintedLine {
                spans: Vec::new(),
                timestamp: None,
                style: LineStyle::Plain,
                anchor: AnchorPoint::Header,
                anchor_entry_id: None,
                selectable: None,
                copy_omit: Vec::new(),
                frame: ToolFrame::None,
                background: None,
                target: None,
                header: None,
            },
            last_index: HashMap::new(),
            total_lines: 0,
            generation: 0,
            unchanged_until: TextPoint { line: 0, column: 0 },
            render_revision: None,
            activity_revision: None,
            session_epoch: None,
            style_generation: RENDERER_STYLE_GENERATION,
            show_timestamps: true,
            #[cfg(test)]
            display_builds: 0,
        }
    }
}

impl ScrollbackCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn sync(&mut self, model: &TranscriptModel, width: usize) {
        self.sync_with_cwd(model, width, None);
    }

    #[cfg(test)]
    pub(crate) fn sync_with_cwd(
        &mut self,
        model: &TranscriptModel,
        width: usize,
        cwd: Option<&Path>,
    ) {
        let units = scan_activity(model.entries());
        self.sync_activity(model, width, cwd, &units, empty_activity_state(), 0);
    }

    pub(crate) fn sync_activity(
        &mut self,
        model: &TranscriptModel,
        width: usize,
        cwd: Option<&Path>,
        units: &[ActivityUnit],
        state: &ActivityState,
        session_epoch: u64,
    ) {
        let width = width.max(1);
        let cwd_changed = self.cwd.as_deref() != cwd;
        let style_changed = self.style_generation != RENDERER_STYLE_GENERATION;
        let width_changed = self.width != width || cwd_changed || style_changed;
        let epoch_changed = self.session_epoch != Some(session_epoch);
        let show_timestamps = model.show_timestamps();
        let timestamps_changed = self.show_timestamps != show_timestamps;
        if !width_changed
            && !epoch_changed
            && !timestamps_changed
            && self.render_revision == Some(model.render_revision())
            && self.activity_revision == Some(state.revision())
        {
            return;
        }
        let model_entries = model.entries();
        #[cfg(test)]
        {
            self.display_builds = self.display_builds.saturating_add(1);
        }
        let entries = display_entries(model_entries, units, state);
        let cached_len = self.entries.len();
        if width_changed || epoch_changed || timestamps_changed {
            self.entries.clear();
            if width_changed || epoch_changed {
                self.width = width;
                self.cwd = cwd.map(Path::to_path_buf);
                self.style_generation = RENDERER_STYLE_GENERATION;
            }
        }
        self.show_timestamps = show_timestamps;

        let common = self
            .entries
            .iter()
            .zip(&entries)
            .take_while(|(cached, entry)| {
                cached.id == entry.snapshot.id()
                    && cached.member_ids == entry.member_ids
                    && cached.group_expanded == entry.group.as_ref().map(|group| group.expanded)
                    && cached.snapshot == *entry.snapshot.as_ref()
                    && cached.member_keys.len() == entry.members.len()
                    && cached
                        .member_keys
                        .iter()
                        .zip(&entry.members)
                        .all(|(key, member)| key.matches(member))
                    && cached.gap_after == entry.gap_after
                    && cached.style_generation == RENDERER_STYLE_GENERATION
            })
            .count();
        let changed = width_changed
            || epoch_changed
            || timestamps_changed
            || common != cached_len
            || common != entries.len();
        let mut old = self
            .entries
            .get_mut(common)
            .map(|entry| std::mem::take(&mut entry.lines));
        self.entries.truncate(common);

        let mut start_line = self.entries.last().map(cached_entry_end).unwrap_or(0);
        if changed {
            self.unchanged_until = TextPoint {
                line: start_line,
                column: 0,
            };
        }
        for cached in &self.entries {
            for (offset, id) in cached.member_ids.iter().copied().enumerate() {
                self.last_index
                    .insert(id, cached.entry_index.saturating_add(offset));
            }
        }
        for entry in entries.iter().skip(common) {
            let lines = cached_lines(entry, width, cwd, show_timestamps);
            if let Some(previous) = old.take() {
                self.unchanged_until = unchanged_prefix(start_line, &previous, &lines);
            }
            let len = lines.len();
            let targets = if entry.group.is_some() {
                let mut targets = lines
                    .iter()
                    .filter(|line| line.interactive_header)
                    .filter_map(|line| line.painted.target)
                    .collect::<Vec<_>>();
                targets.dedup();
                targets
            } else if entry.snapshot.is_interactive() {
                vec![InteractionTarget::Member(entry.snapshot.id())]
            } else {
                Vec::new()
            };
            for (offset, id) in entry.member_ids.iter().copied().enumerate() {
                self.last_index
                    .insert(id, entry.entry_index.saturating_add(offset));
            }
            self.entries.push(CachedEntry {
                id: entry.snapshot.id(),
                member_ids: entry.member_ids.clone(),
                entry_index: entry.entry_index,
                start_line,
                lines,
                targets,
                gap_after: entry.gap_after,
                snapshot: entry.snapshot.as_ref().clone(),
                member_keys: member_cache_keys(entry),
                style_generation: RENDERER_STYLE_GENERATION,
                group_expanded: entry.group.as_ref().map(|group| group.expanded),
            });
            start_line += len + entry.gap_after;
        }
        self.total_lines = start_line;
        self.render_revision = Some(model.render_revision());
        self.activity_revision = Some(state.revision());
        self.session_epoch = Some(session_epoch);
        if changed {
            self.generation = self.generation.saturating_add(1);
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn session_epoch(&self) -> Option<u64> {
        self.session_epoch
    }

    #[cfg(test)]
    fn display_builds(&self) -> usize {
        self.display_builds
    }

    pub(crate) fn total_lines(&self) -> usize {
        self.total_lines
    }

    fn last_content_line(&self) -> Option<usize> {
        self.entries.iter().rev().find_map(|entry| {
            entry
                .lines
                .len()
                .checked_sub(1)
                .map(|line| entry.start_line + line)
        })
    }

    pub(crate) fn last_content_end(&self) -> usize {
        self.last_content_line()
            .map_or(0, |line| line.saturating_add(1))
    }

    pub(crate) fn follow_offset(&self, height: usize) -> usize {
        let max_offset = self.total_lines.saturating_sub(height);
        self.last_content_line()
            .map_or(0, |line| max_offset.min(line))
    }

    /// Refresh only the single-line headers currently on screen. Their ids,
    /// hit targets, anchors and line counts stay fixed as the clock advances.
    pub(crate) fn refresh_running_agents(
        &mut self,
        offset: usize,
        height: usize,
        frame: u64,
        now: chrono::DateTime<chrono::Local>,
    ) -> bool {
        let first = self
            .entries
            .partition_point(|e| cached_entry_end(e) <= offset);
        let mut active = false;
        for entry in self.entries[first..]
            .iter_mut()
            .take_while(|e| e.start_line < offset.saturating_add(height))
        {
            let TranscriptEntry::SubagentRow {
                status: tools::AgentStatus::Running,
                waiting_for_approval,
                ..
            } = entry.snapshot
            else {
                continue;
            };
            let Some(line) = entry.lines.first_mut() else {
                continue;
            };
            active = true;
            let Some(mut fresh) =
                super::render::painted_subagent_row(&entry.snapshot, self.width, now).pop()
            else {
                continue;
            };
            if let Some(icon) = fresh.spans.first_mut().filter(|_| !waiting_for_approval) {
                let frames = super::turn_status::STATUS_SPINNER_FRAMES;
                icon.text = frames
                    [(frame as usize).wrapping_add(entry.id.spinner_phase()) % frames.len()]
                .to_string();
            }
            line.painted.spans = fresh.spans;
            line.painted.selectable = fresh.selectable;
        }
        active
    }

    pub(crate) fn visible_painted(&self, offset: usize, height: usize) -> Vec<&PaintedLine> {
        if height == 0 || offset >= self.total_lines {
            return Vec::new();
        }
        let first = self
            .entries
            .partition_point(|entry| cached_entry_end(entry) <= offset);
        let mut out = Vec::with_capacity(height);
        for entry in self.entries.iter().skip(first) {
            let start = offset.saturating_sub(entry.start_line);
            if start < entry.lines.len() {
                for line in entry.lines.iter().skip(start) {
                    out.push(&line.painted);
                    if out.len() == height {
                        return out;
                    }
                }
            }
            if entry.gap_after > 0 && start <= entry.lines.len() {
                out.push(&self.gap_line);
                if out.len() == height {
                    return out;
                }
            }
        }
        out
    }

    pub(crate) fn anchor_at(&self, offset: usize) -> Option<ScrollAnchor> {
        let (entry, relative) = self.entry_at(offset)?;
        let line = entry.lines.get(relative);
        let target = if let Some(line) = line {
            line.painted
                .target
                .unwrap_or(InteractionTarget::Member(line.anchor_entry_id))
        } else {
            entry
                .targets
                .last()
                .copied()
                .unwrap_or(InteractionTarget::Member(entry.id))
        };
        Some(ScrollAnchor {
            target,
            point: line.map_or(AnchorPoint::After, |line| line.painted.anchor),
            visual: Some((self.generation, offset)),
        })
    }

    pub(crate) fn resolve(&self, model: &TranscriptModel, anchor: &ScrollAnchor) -> usize {
        if let Some((generation, offset)) = anchor.visual {
            if generation == self.generation {
                return offset;
            }
        }
        if model.entry(anchor.entry_id()).is_some() {
            return self.resolve_existing(model, anchor);
        }
        let lost = self
            .last_index
            .get(&anchor.entry_id())
            .copied()
            .unwrap_or(0);
        match nearest_surviving(model.entries(), lost) {
            Some(id) => self
                .target_span(InteractionTarget::Member(id))
                .or_else(|| self.entry_span(id))
                .map(|(start, _)| start)
                .unwrap_or(0),
            None => 0,
        }
    }

    pub(crate) fn entry_span(&self, id: EntryId) -> Option<(usize, usize)> {
        self.entries
            .iter()
            .find(|entry| entry.member_ids.contains(&id))
            .map(|entry| (entry.start_line, entry.lines.len()))
    }

    pub(crate) fn line_hit(&self, offset: usize) -> Option<LineHit> {
        let (entry, line) = self.line_at(offset)?;
        if line.painted.anchor == AnchorPoint::After {
            return None;
        }
        let target = line
            .painted
            .target
            .unwrap_or(InteractionTarget::Member(entry.id));
        Some(LineHit {
            target,
            interactive: entry.snapshot.is_interactive(),
            interactive_header: line.interactive_header,
        })
    }

    pub(crate) fn interactive_targets(&self) -> Vec<InteractionTarget> {
        self.entries
            .iter()
            .flat_map(|entry| entry.targets.iter().copied())
            .collect()
    }

    pub(crate) fn target_span(&self, target: InteractionTarget) -> Option<(usize, usize)> {
        let mut start = None;
        let mut end = None;
        for entry in &self.entries {
            for (i, line) in entry.lines.iter().enumerate() {
                if line.painted.target != Some(target) || line.painted.anchor == AnchorPoint::After
                {
                    continue;
                }
                let offset = entry.start_line + i;
                if start.is_none() {
                    start = Some(offset);
                }
                end = Some(offset + 1);
            }
            if let (Some(start), Some(end)) = (start, end) {
                return Some((start, end - start));
            }
        }
        None
    }

    pub(crate) fn keep_visible_members(
        &self,
        selection: Option<InteractionTarget>,
        anchor: Option<&ScrollAnchor>,
    ) -> HashSet<EntryId> {
        let focus = match selection {
            Some(InteractionTarget::Member(id)) => Some(id),
            _ => None,
        };
        let pinned = match anchor.map(|anchor| anchor.target) {
            Some(InteractionTarget::Member(id)) => Some(id),
            _ => None,
        };
        let mut keep = HashSet::new();
        for entry in &self.entries {
            for key in &entry.member_keys {
                let id = key.entry.id();
                if key.entry.activity_collapsed() == Some(false)
                    || (entry.group_expanded != Some(false)
                        && (focus == Some(id) || pinned == Some(id)))
                {
                    keep.insert(id);
                }
            }
        }
        keep
    }

    pub(crate) fn unchanged(&self, point: TextPoint) -> bool {
        (point.line, point.column) < (self.unchanged_until.line, self.unchanged_until.column)
    }

    pub(crate) fn unchanged_hit(&self, hit: TextHit) -> bool {
        if hit.edge == Edge::After {
            hit.point.line < self.unchanged_until.line
        } else {
            self.unchanged(hit.point)
        }
    }

    #[cfg(test)]
    pub(crate) fn text_point(
        &self,
        offset: usize,
        column: usize,
        exact: bool,
    ) -> Option<TextPoint> {
        let selectable = self.selectable_line(offset)?;
        point_for_column(selectable, offset, column, exact)
    }

    pub(crate) fn selected_text(&self, selection: TextSelection) -> Option<String> {
        selected_text_with_omissions(
            selection,
            |line| self.selectable_line(line).cloned(),
            |line| {
                self.line_at(line)
                    .map(|(_, row)| row.painted.copy_omit.clone())
                    .unwrap_or_default()
            },
        )
    }

    pub(crate) fn selected_cells(
        &self,
        selection: TextSelection,
        offset: usize,
    ) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        self.line_at(offset)
            .and_then(|(_, row)| {
                let line = &row.painted;
                Some((line.selectable.as_ref()?, &line.copy_omit))
            })
            .into_iter()
            .flat_map(move |(line, omitted)| selected_segments(selection, offset, line, omitted))
            .map(|(_, cells)| cells)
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

    /// Check every wrapped display row of this tool, including rows outside the viewport.
    pub(crate) fn tool_display_fully_visible(
        &self,
        id: EntryId,
        visible: std::ops::Range<usize>,
    ) -> bool {
        let Some(entry) = self
            .entries_in_view(visible.start, visible.len())
            .iter()
            .find(|entry| entry.member_ids.contains(&id))
        else {
            return false;
        };
        let mut found = false;
        for (index, line) in entry.lines.iter().enumerate() {
            if line.anchor_entry_id == id
                && anchor_region_matches(line.painted.anchor, ContentRegion::ToolDisplay)
            {
                if !visible.contains(&(entry.start_line + index)) {
                    return false;
                }
                found = true;
            }
        }
        found
    }

    pub(crate) fn running_tool_in_view(&self, offset: usize, height: usize) -> bool {
        self.entries_in_view(offset, height).iter().any(|entry| {
            tool_is_running(&entry.snapshot)
                || entry
                    .member_keys
                    .iter()
                    .any(|key| tool_is_running(&key.entry))
        })
    }

    pub(crate) fn live_thought_in_view(&self, offset: usize, height: usize) -> bool {
        self.entries_in_view(offset, height).iter().any(|entry| {
            thought_is_live(&entry.snapshot)
                || entry
                    .member_keys
                    .iter()
                    .any(|key| thought_is_live(&key.entry))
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

    /// `(first virtual line, wrapped line count)` for each user message.
    pub(crate) fn user_prompt_spans(&self) -> Vec<(usize, usize)> {
        self.entries
            .iter()
            .filter_map(|entry| match entry.snapshot {
                TranscriptEntry::User { .. } if !entry.lines.is_empty() => {
                    Some((entry.start_line, entry.lines.len()))
                }
                _ => None,
            })
            .collect()
    }

    pub(crate) fn painted_line(&self, offset: usize) -> Option<&PaintedLine> {
        self.line_at(offset).map(|(_, line)| &line.painted)
    }

    pub(crate) fn target_visible(
        &self,
        target: InteractionTarget,
        start: usize,
        end: usize,
    ) -> bool {
        (start..end).any(|index| self.line_hit(index).is_some_and(|hit| hit.target == target))
    }

    pub(crate) fn interactive_in_view(
        &self,
        offset: usize,
        height: usize,
    ) -> Vec<InteractionTarget> {
        let visible_end = offset.saturating_add(height);
        self.interactive_targets()
            .into_iter()
            .filter(|target| {
                self.target_span(*target).is_some_and(|(start, len)| {
                    let end = start.saturating_add(len);
                    end > offset && start < visible_end
                })
            })
            .collect()
    }

    fn resolve_existing(&self, model: &TranscriptModel, anchor: &ScrollAnchor) -> usize {
        match anchor.point {
            AnchorPoint::Header => self
                .header_line(anchor.target)
                .or_else(|| self.target_span(anchor.target).map(|(start, _)| start))
                .unwrap_or_else(|| self.hidden_member_header(anchor.target)),
            AnchorPoint::BeforeOutput => self
                .find_target_line(anchor.target, |line| {
                    line.painted.anchor == AnchorPoint::BeforeOutput
                })
                .or_else(|| self.header_line(anchor.target))
                .unwrap_or_else(|| self.hidden_member_header(anchor.target)),
            AnchorPoint::After => self
                .after_line(anchor.target)
                .or_else(|| self.header_line(anchor.target))
                .unwrap_or(0),
            AnchorPoint::Content {
                region,
                source_offset,
            } => {
                let mut offset = source_offset;
                if region == ContentRegion::ToolOutput {
                    if let Some(TranscriptEntry::Tool {
                        output_base_offset,
                        output,
                        ..
                    }) = model.entry(anchor.entry_id())
                    {
                        if output.is_empty() {
                            return self
                                .header_line(anchor.target)
                                .unwrap_or_else(|| self.hidden_member_header(anchor.target));
                        }
                        if offset < *output_base_offset {
                            offset = *output_base_offset;
                        }
                    }
                }
                self.resolve_content(anchor.target, region, offset)
                    .or_else(|| self.header_line(anchor.target))
                    .unwrap_or_else(|| self.hidden_member_header(anchor.target))
            }
        }
    }

    fn find_target_line(
        &self,
        target: InteractionTarget,
        pred: impl Fn(&CachedLine) -> bool,
    ) -> Option<usize> {
        for entry in &self.entries {
            for (i, line) in entry.lines.iter().enumerate() {
                if line.painted.target == Some(target) && pred(line) {
                    return Some(entry.start_line + i);
                }
            }
        }
        None
    }

    fn header_line(&self, target: InteractionTarget) -> Option<usize> {
        self.find_target_line(target, |line| line.painted.anchor == AnchorPoint::Header)
    }

    fn hidden_member_header(&self, target: InteractionTarget) -> usize {
        let InteractionTarget::Member(id) = target else {
            return self
                .entries
                .iter()
                .find(|entry| entry.id == target.entry_id() && entry.group_expanded.is_some())
                .map(|entry| entry.start_line)
                .unwrap_or(0);
        };
        self.entries
            .iter()
            .find(|entry| entry.member_ids.contains(&id) && entry.group_expanded == Some(false))
            .and_then(|entry| self.header_line(InteractionTarget::GroupHeader(entry.id)))
            .unwrap_or(0)
    }

    fn after_line(&self, target: InteractionTarget) -> Option<usize> {
        if let Some(offset) =
            self.find_target_line(target, |line| line.painted.anchor == AnchorPoint::After)
        {
            return Some(offset);
        }
        let cached = self.cached_for_target(target)?;
        if cached.group_expanded.is_some() && cached.targets.last() != Some(&target) {
            let last_row = cached
                .lines
                .iter()
                .rposition(|line| line.painted.target == Some(target))
                .unwrap_or(0);
            return Some(cached.start_line + last_row);
        }
        Some(
            cached.start_line
                + if cached.gap_after > 0 {
                    cached.lines.len()
                } else {
                    cached.lines.len().saturating_sub(1)
                },
        )
    }

    fn cached_for_target(&self, target: InteractionTarget) -> Option<&CachedEntry> {
        let id = target.entry_id();
        self.entries.iter().find(|entry| match target {
            InteractionTarget::GroupHeader(_) => entry.id == id && entry.group_expanded.is_some(),
            InteractionTarget::Member(_) => entry.member_ids.contains(&id),
        })
    }

    fn resolve_content(
        &self,
        target: InteractionTarget,
        region: ContentRegion,
        offset: u64,
    ) -> Option<usize> {
        let cached = self.cached_for_target(target)?;
        let mut last = None;
        for (i, line) in cached.lines.iter().enumerate() {
            if line.painted.target != Some(target) {
                continue;
            }
            if !anchor_region_matches(line.painted.anchor, region) {
                continue;
            }
            let start = content_start(&line.painted).unwrap_or(0);
            let end = content_end(&line.painted).unwrap_or(start);
            if start <= offset && offset < end {
                return Some(cached.start_line + i);
            }
            if start == end && start == offset {
                return Some(cached.start_line + i);
            }
            if start > offset {
                return Some(cached.start_line + i);
            }
            last = Some(i);
        }
        last.map(|i| cached.start_line + i)
    }

    fn line_at(&self, offset: usize) -> Option<(&CachedEntry, &CachedLine)> {
        let (entry, relative) = self.entry_at(offset)?;
        entry.lines.get(relative).map(|line| (entry, line))
    }

    fn entry_at(&self, offset: usize) -> Option<(&CachedEntry, usize)> {
        if offset >= self.total_lines {
            return None;
        }
        let idx = self
            .entries
            .partition_point(|entry| cached_entry_end(entry) <= offset);
        let entry = self.entries.get(idx)?;
        Some((entry, offset - entry.start_line))
    }

    pub(crate) fn selectable_line(&self, offset: usize) -> Option<&SelectableLine> {
        let (_, line) = self.line_at(offset)?;
        line.painted.selectable.as_ref()
    }
}

#[cfg(test)]
fn empty_activity_state() -> &'static ActivityState {
    static STATE: std::sync::OnceLock<ActivityState> = std::sync::OnceLock::new();
    STATE.get_or_init(ActivityState::default)
}

fn compact_header(entry: &TranscriptEntry) -> bool {
    entry.activity_collapsed() == Some(true)
        || matches!(
            entry,
            TranscriptEntry::SubagentRow { .. } | TranscriptEntry::SubagentWait { .. }
        )
        || matches!(
            entry,
            TranscriptEntry::SubagentFailure { collapsed, .. } if *collapsed
        )
}

fn display_entries<'a>(
    entries: &'a [TranscriptEntry],
    units: &[ActivityUnit],
    state: &ActivityState,
) -> Vec<DisplayEntry<'a>> {
    let mut display = Vec::with_capacity(units.len());
    for unit in units {
        match unit {
            ActivityUnit::Single(index) => {
                if matches!(entries[*index], TranscriptEntry::SubagentSlot { .. }) {
                    continue;
                }
                display.push(single_display_entry(*index, &entries[*index]));
            }
            ActivityUnit::Group(run) => {
                display.push(activity_group_entry(entries, run, state));
            }
        }
    }
    for index in 0..display.len() {
        let gap_after = display.get(index + 1).map_or(1, |next| {
            let left = &display[index];
            let left_compact = if let Some(group) = &left.group {
                visible_group_members(&left.members, group.expanded)
                    .next_back()
                    .is_none_or(|member| member.activity_collapsed() == Some(true))
            } else {
                compact_header(&left.snapshot)
            };
            let right_compact = next.group.is_some() || compact_header(&next.snapshot);
            usize::from(!left_compact || !right_compact)
        });
        display[index].gap_after = gap_after;
    }
    display
}

fn single_display_entry<'a>(entry_index: usize, entry: &'a TranscriptEntry) -> DisplayEntry<'a> {
    DisplayEntry {
        entry_index,
        member_ids: vec![entry.id()],
        snapshot: Cow::Borrowed(entry),
        members: vec![entry],
        gap_after: 0,
        group: None,
    }
}

fn activity_group_entry<'a>(
    entries: &'a [TranscriptEntry],
    run: &ActivityRun,
    state: &ActivityState,
) -> DisplayEntry<'a> {
    let members: Vec<&'a TranscriptEntry> = run
        .entry_range
        .clone()
        .map(|index| &entries[index])
        .collect();
    let expanded = state.expanded(run.group_id);
    let header = ActivityHeader::from_members(&members);
    DisplayEntry {
        entry_index: run.entry_range.start,
        member_ids: run.members.clone(),
        snapshot: Cow::Owned(TranscriptEntry::Tool {
            id: run.group_id,
            call_id: None,
            name: "activity_group".to_string(),
            summary: header.label(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: !expanded,
            status: header.status(),
            display: None,
        }),
        members,
        gap_after: 0,
        group: Some(DisplayGroup { expanded, header }),
    }
}

fn tool_is_running(entry: &TranscriptEntry) -> bool {
    match entry {
        TranscriptEntry::Tool {
            status: ToolStatus::Running,
            ..
        } => true,
        TranscriptEntry::SubagentRow { status, .. } => matches!(
            status,
            tools::AgentStatus::PendingInit | tools::AgentStatus::Running
        ),
        TranscriptEntry::SubagentWait {
            phase: SubagentWaitPhase::Waiting,
            ..
        } => true,
        _ => false,
    }
}

fn thought_is_live(entry: &TranscriptEntry) -> bool {
    matches!(entry, TranscriptEntry::Thought { live: true, .. })
}

fn member_cache_keys(entry: &DisplayEntry<'_>) -> Vec<MemberCacheKey> {
    entry
        .members
        .iter()
        .map(|member| member_cache_key(member))
        .collect()
}

fn member_cache_key(entry: &TranscriptEntry) -> MemberCacheKey {
    MemberCacheKey {
        entry: entry.clone(),
    }
}

impl MemberCacheKey {
    fn matches(&self, entry: &TranscriptEntry) -> bool {
        &self.entry == entry
    }
}

fn cached_entry_end(entry: &CachedEntry) -> usize {
    entry.start_line + entry.lines.len() + entry.gap_after
}

fn cached_lines(
    entry: &DisplayEntry<'_>,
    width: usize,
    cwd: Option<&Path>,
    show_timestamps: bool,
) -> Vec<CachedLine> {
    let snapshot = entry.snapshot.as_ref();
    let painted = if let Some(group) = &entry.group {
        render_activity_group(
            snapshot.id(),
            &entry.members,
            &group.header,
            group.expanded,
            width,
            cwd,
        )
    } else {
        render_entry_painted_with_timestamps(snapshot, width, cwd, show_timestamps)
    };
    painted
        .into_iter()
        .map(|mut painted| {
            let anchor_entry_id = painted.anchor_entry_id.unwrap_or(snapshot.id());
            if painted.target.is_none() {
                painted.target = Some(InteractionTarget::Member(anchor_entry_id));
            }
            CachedLine {
                interactive_header: painted.header.is_some(),
                anchor_entry_id,
                painted,
            }
        })
        .collect()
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

    use protocol::InvocationOutcome;
    use shell::{SessionEvent, TurnOutcome};
    use tools::{
        ListDisplay, ListRow, ReadDisplay, TaskDisplay, TaskItem, ToolDisplayData,
        ToolDisplayStatus,
    };

    use super::*;
    use crate::tui::{SystemKind, TranscriptModel};

    fn now() -> chrono::DateTime<chrono::Local> {
        chrono::Local::now()
    }

    fn tick() -> Instant {
        Instant::now()
    }

    #[test]
    fn user_and_assistant_are_interactive_system_and_worked_are_not() {
        let mut model = TranscriptModel::default();
        model.echo_user("hello-user", now());
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "hello-asst".into(),
            },
            now(),
            tick(),
        );
        finish_tool(&mut model, "c1", "bash", "ls");
        model.system("sys-note", SystemKind::Info);
        model.begin_turn(tick());
        model.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "p1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: String::new(),
                },
            },
            now(),
            tick(),
        );

        assert!(
            model
                .entries()
                .iter()
                .any(|e| matches!(e, TranscriptEntry::System { text, .. } if text == "sys-note")),
            "fixture must actually contain System"
        );
        assert!(
            model
                .entries()
                .iter()
                .any(|e| matches!(e, TranscriptEntry::Worked { .. })),
            "fixture must actually contain Worked"
        );

        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let kinds: Vec<&str> = cache
            .interactive_targets()
            .into_iter()
            .map(|target| match model.entry(target.entry_id()) {
                Some(TranscriptEntry::User { .. }) => "user",
                Some(TranscriptEntry::Assistant { .. }) => "assistant",
                Some(TranscriptEntry::Tool { .. }) => "tool",
                Some(TranscriptEntry::Thought { .. }) => "thought",
                Some(TranscriptEntry::System { .. }) => "system",
                Some(TranscriptEntry::Worked { .. }) => "worked",
                Some(TranscriptEntry::BackgroundTaskNotice { .. }) => "bg_notice",
                Some(TranscriptEntry::AgentMessage { .. }) => "agent_message",
                Some(TranscriptEntry::SubagentRow { .. }) => "subagent",
                Some(TranscriptEntry::SubagentWait { .. }) => "wait",
                Some(TranscriptEntry::SubagentSlot { .. }) => "slot",
                Some(TranscriptEntry::SubagentFailure { .. }) => "subagent_failure",
                None => "missing",
            })
            .collect();
        assert_eq!(kinds, ["user", "assistant", "tool"]);
        assert_eq!(model.interactive_ids().len(), 3);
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
        let thought = model
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Thought { id, .. } => Some(*id),
                _ => None,
            })
            .expect("thought");
        model.set_collapsed(thought, false);
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "ls".into(),
                display: None,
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
        line.visual_text()
    }

    fn finish_tool_with_status(
        model: &mut TranscriptModel,
        call_id: &str,
        name: &str,
        summary: &str,
        ok: bool,
    ) {
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: name.into(),
                summary: summary.into(),
                display: None,
            },
            now(),
            tick(),
        );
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
                summary: summary.into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn finish_tool(model: &mut TranscriptModel, call_id: &str, name: &str, summary: &str) {
        finish_tool_with_status(model, call_id, name, summary, true);
    }

    fn finish_list_with_display(
        model: &mut TranscriptModel,
        call_id: &str,
        root: &str,
        rows: Vec<ListRow>,
    ) {
        let display = Some(ToolDisplayData::List(ListDisplay {
            root: root.into(),
            rows,
            entry_count: 1,
            truncated: false,
        }));
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: "list_dir".into(),
                summary: root.into(),
                display: display.clone(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: "list_dir".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: root.into(),
                preview: root.into(),
                preview_truncated: false,
                display,
            },
            now(),
            tick(),
        );
    }

    fn finish_read_with_display(
        model: &mut TranscriptModel,
        call_id: &str,
        path: &str,
        content: &str,
    ) {
        let display = Some(ToolDisplayData::Read(ReadDisplay {
            path: path.into(),
            start_line: 1,
            total_lines: content.lines().count().max(1),
            content: content.into(),
            truncated: false,
        }));
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: "read_file".into(),
                summary: path.into(),
                display: display.clone(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: "read_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: path.into(),
                preview: content.into(),
                preview_truncated: false,
                display,
            },
            now(),
            tick(),
        );
    }

    fn tool_entry(name: &str, summary: &str, output: &str) -> TranscriptEntry {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: name.into(),
                name: name.into(),
                summary: summary.into(),
                display: None,
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: name.into(),
                name: name.into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: summary.into(),
                preview: output.into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        model.entries()[0].clone()
    }

    fn display_entries_for_test(entries: &[TranscriptEntry]) -> Vec<DisplayEntry<'_>> {
        let units = scan_activity(entries);
        display_entries(entries, &units, &ActivityState::default())
    }

    fn sync_groups(
        cache: &mut ScrollbackCache,
        model: &TranscriptModel,
        width: usize,
        expand: bool,
    ) {
        let units = scan_activity(model.entries());
        let mut state = ActivityState::default();
        if expand {
            for unit in &units {
                if let ActivityUnit::Group(run) = unit {
                    state.set_expanded(run.group_id, true);
                }
            }
        }
        cache.sync_activity(model, width, None, &units, &state, 1);
    }

    #[test]
    fn activity_toggle_invalidates_without_model_change() {
        use crate::tui::activity::{scan_activity, ActivityState, ActivityUnit};
        let mut model = TranscriptModel::default();
        finish_tool(&mut model, "a", "read_file", "a.rs");
        finish_tool(&mut model, "b", "grep", "needle");
        let units = scan_activity(model.entries());
        let ActivityUnit::Group(run) = &units[0] else {
            panic!("group")
        };
        let mut state = ActivityState::default();
        let mut cache = ScrollbackCache::new();
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        let before = cache.total_lines();
        let revision = model.render_revision();
        state.set_expanded(run.group_id, true);
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        assert_eq!(revision, model.render_revision());
        assert!(cache.total_lines() > before);
        // 置于 Task 4 的组创建和展开测试中，展开同步完成后：
        let expected: Vec<_> = std::iter::once(InteractionTarget::GroupHeader(run.group_id))
            .chain(run.members.iter().copied().map(InteractionTarget::Member))
            .collect();
        assert_eq!(cache.interactive_targets(), expected);
        assert_ne!(
            cache.target_span(expected[0]),
            cache.target_span(expected[1])
        );
        let (head, _) = cache.target_span(expected[0]).unwrap();
        let (member, _) = cache.target_span(expected[1]).unwrap();
        assert_eq!(cache.line_hit(head).unwrap().target, expected[0]);
        assert_eq!(cache.line_hit(member).unwrap().target, expected[1]);
        state.set_expanded(run.group_id, false);
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        assert_eq!(cache.total_lines(), before);
    }

    fn finish_search_with_hits(
        model: &mut TranscriptModel,
        call_id: &str,
        truncated: bool,
        hits: usize,
    ) {
        use tools::{SearchDisplay, SearchGroup, SearchLine, SearchLineKind};
        let lines = (1..=hits)
            .map(|n| SearchLine {
                line_number: n,
                kind: SearchLineKind::Match,
                text: format!("hit-{n}"),
                matched_ranges: Vec::new(),
            })
            .collect();
        let display = Some(ToolDisplayData::Search(SearchDisplay {
            pattern: "needle".into(),
            scope: ".".into(),
            truncated,
            groups: vec![SearchGroup {
                path: "a.rs".into(),
                lines,
            }],
        }));
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: "grep".into(),
                summary: "needle".into(),
                display: display.clone(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: "grep".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "needle".into(),
                preview: String::new(),
                preview_truncated: false,
                display,
            },
            now(),
            tick(),
        );
    }

    #[test]
    fn search_full_results_match_in_group_and_single_card() {
        let mut single = TranscriptModel::default();
        finish_search_with_hits(&mut single, "s1", true, 24);
        single.set_collapsed(single.entries()[0].id(), false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&single, 80);
        let single_lines: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            single_lines.iter().any(|line| line.contains("hit-1")),
            "{single_lines:?}"
        );
        assert!(
            single_lines.iter().any(|line| line.contains("hit-24")),
            "{single_lines:?}"
        );
        assert!(
            !single_lines.iter().any(|line| line.contains("… +")),
            "search must not clip returned hits: {single_lines:?}"
        );
        assert!(
            single_lines.iter().any(|line| line.contains("… truncated")),
            "structured truncated marker must remain: {single_lines:?}"
        );

        let mut grouped = TranscriptModel::default();
        finish_tool(&mut grouped, "r1", "read_file", "b.rs");
        finish_search_with_hits(&mut grouped, "s1", true, 24);
        grouped.set_collapsed(grouped.entries()[1].id(), false);
        sync_groups(&mut cache, &grouped, 80, true);
        let group_lines: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            group_lines.iter().any(|line| line.contains("hit-1")),
            "{group_lines:?}"
        );
        assert!(
            group_lines.iter().any(|line| line.contains("hit-24")),
            "{group_lines:?}"
        );
        assert!(
            !group_lines.iter().any(|line| line.contains("… +")),
            "in-group search must not clip returned hits: {group_lines:?}"
        );
        assert!(
            group_lines.iter().any(|line| line.contains("… truncated")),
            "in-group truncated marker must remain: {group_lines:?}"
        );
        assert!(
            group_lines
                .iter()
                .filter(|line| line.contains("hit-") || line.contains("… truncated"))
                .all(|line| line.starts_with('│')),
            "expanded in-group search uses the tool rail: {group_lines:?}"
        );
        assert!(
            group_lines
                .iter()
                .filter(|line| line.contains("Read") || line.contains("b.rs"))
                .all(|line| !line.contains('│')),
            "group header and collapsed members stay rail-less: {group_lines:?}"
        );
    }

    #[test]
    fn opened_grouped_searches_share_one_gap() {
        let mut model = TranscriptModel::default();
        finish_search_with_hits(&mut model, "s1", false, 1);
        finish_search_with_hits(&mut model, "s2", false, 1);
        finish_tool(&mut model, "r1", "read_file", "remaining.rs");
        let ids = model
            .entries()
            .iter()
            .map(TranscriptEntry::id)
            .collect::<Vec<_>>();
        for id in ids[..2].iter().copied() {
            model.set_collapsed(id, false);
        }
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        let headers = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.contains("Search  needle").then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(headers.len(), 2, "{lines:?}");
        assert_eq!(lines[headers[0] + 1], "│", "blank before hits: {lines:?}");
        let first_hit = lines
            .iter()
            .position(|line| line.contains("hit-1"))
            .unwrap();
        assert_eq!(headers[1], first_hit + 2, "{lines:?}");
        assert!(lines[first_hit + 1].is_empty());
        assert!(cache.line_hit(first_hit + 1).is_none());
        assert_eq!(
            cache.line_hit(headers[1]).unwrap().target,
            InteractionTarget::Member(ids[1])
        );
    }

    #[test]
    fn opening_tools_keeps_summary_totals_and_category_order() {
        let mut model = TranscriptModel::default();
        finish_search_with_hits(&mut model, "s1", false, 1);
        finish_read_with_display(&mut model, "r1", "example.rs", "fn example() {}");
        finish_search_with_hits(&mut model, "s2", false, 1);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        assert_eq!(
            flatten(cache.visible_painted(0, 1)[0]),
            "▾ Searched 2 patterns, Read 1 file"
        );

        for id in model.interactive_ids() {
            model.set_collapsed(id, false);
            sync_groups(&mut cache, &model, 80, true);
            assert_eq!(
                flatten(cache.visible_painted(0, 1)[0]),
                "▾ Searched 2 patterns, Read 1 file"
            );
        }
    }

    #[test]
    fn expanded_group_keeps_two_read_bodies_and_restores_after_collapse() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "a", "src/a.rs", "fn a() {}");
        finish_read_with_display(&mut model, "b", "src/b.rs", "fn b() {}");
        finish_tool(&mut model, "c", "read_file", "src/remaining.rs");
        let first = model.entries()[0].id();
        let second = model.entries()[1].id();
        model.set_collapsed(first, false);
        model.set_collapsed(second, false);
        let units = scan_activity(model.entries());
        let ActivityUnit::Group(run) = &units[0] else {
            panic!("group")
        };
        let mut state = ActivityState::default();
        state.set_expanded(run.group_id, true);
        let mut cache = ScrollbackCache::new();
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        let expanded: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        let path_hits = expanded.iter().filter(|line| line.contains("a.rs")).count();
        assert_eq!(
            path_hits, 1,
            "single Read path must appear once: {expanded:?}"
        );
        assert!(expanded.iter().any(|line| line.contains("fn a()")));
        assert!(expanded.iter().any(|line| line.contains("fn b()")));

        state.set_expanded(run.group_id, false);
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        let collapsed: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(collapsed.iter().any(|line| line.contains("fn a()")));
        assert!(collapsed.iter().any(|line| line.contains("fn b()")));
        assert!(collapsed.iter().any(|line| line.contains("Read 3 files")));
        assert!(collapsed.iter().all(|line| !line.contains("remaining.rs")));

        state.set_expanded(run.group_id, true);
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        let restored: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(restored.iter().any(|line| line.contains("fn a()")));
        assert!(restored.iter().any(|line| line.contains("fn b()")));
        assert_eq!(expanded, restored);
    }

    #[test]
    fn grouped_read_display_entry_keeps_member_tools() {
        let first = tool_entry("read_file", "a.rs", "1|one");
        let second = tool_entry("read_file", "b.rs", "1|two");
        let grouped = [first.clone(), second.clone()];
        let entries = display_entries_for_test(&grouped);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].snapshot_name(), "activity_group");
        assert_eq!(entries[0].member_names(), ["read_file", "read_file"]);
        assert!(entries[0].members_are_original_tools());
    }

    #[test]
    fn consecutive_successful_reads_render_as_one_collapsed_group() {
        let mut model = TranscriptModel::default();
        finish_tool(&mut model, "c1", "read_file", "src/app.rs");
        finish_tool(&mut model, "c2", "read_file", "src/render.rs");
        finish_tool(&mut model, "c3", "read_file", "src/theme.rs");
        let mut cache = ScrollbackCache::new();

        cache.sync(&model, 80);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(lines, ["▸ Read 3 files", ""]);
    }

    #[test]
    fn expanded_read_group_lists_each_member_summary() {
        let mut model = TranscriptModel::default();
        finish_tool(&mut model, "c1", "read_file", "src/app.rs");
        finish_tool(&mut model, "c2", "read_file", "src/render.rs");
        finish_tool(&mut model, "c3", "read_file", "src/theme.rs");
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                "▾ Read 3 files",
                "◆ Read  app.rs",
                "◆ Read  render.rs",
                "◆ Read  theme.rs",
                "",
            ]
        );
        assert!(
            lines.iter().all(|line| !line.contains('│')),
            "activity groups must not use the tool rail: {lines:?}"
        );
    }

    #[test]
    fn expanded_single_read_uses_path_header_without_group_chrome() {
        let mut model = TranscriptModel::default();
        finish_tool(
            &mut model,
            "c1",
            "read_file",
            "src/tui/render.rs (1-1000 of 1422)",
        );
        let id = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let collapsed = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(collapsed, ["◆ Read  render.rs (1-1000 of 1422)", ""]);

        model.set_collapsed(id, false);
        cache.sync(&model, 80);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(lines, ["◆ Read  src/tui/render.rs (1-1000 of 1422)", ""]);
        assert!(
            lines.iter().all(|line| !line.starts_with('│')),
            "an expanded read title stays in the collapsed column: {lines:?}"
        );
    }

    #[test]
    fn expanded_grouped_read_member_shows_workspace_path() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "a", "src/one/mod.rs", "fn one() {}");
        finish_read_with_display(&mut model, "b", "src/two/mod.rs", "fn two() {}");
        let first = model.entries()[0].id();
        let second = model.entries()[1].id();
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        let collapsed: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            collapsed.iter().any(|line| line.contains("mod.rs")),
            "collapsed members keep basename: {collapsed:?}"
        );
        assert!(
            collapsed
                .iter()
                .all(|line| !line.contains("src/one/mod.rs") && !line.contains("src/two/mod.rs")),
            "collapsed members must not show workspace paths: {collapsed:?}"
        );

        model.set_collapsed(first, false);
        model.set_collapsed(second, false);
        sync_groups(&mut cache, &model, 80, true);
        let expanded: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            expanded.iter().any(|line| line.contains("src/one/mod.rs")),
            "expanded member restores workspace path: {expanded:?}"
        );
        assert!(
            expanded.iter().any(|line| line.contains("src/two/mod.rs")),
            "same-named files must stay distinguishable: {expanded:?}"
        );
        assert!(expanded.iter().any(|line| line.contains("fn one()")));
        assert!(expanded.iter().any(|line| line.contains("fn two()")));
    }

    #[test]
    fn expanded_single_read_shows_guttered_code_without_path_row() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(
            &mut model,
            "c1",
            "src/tui/input_box.rs",
            "use std::collections::VecDeque;\n\nuse unicode_width::UnicodeWidthChar;",
        );
        let id = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let collapsed = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(collapsed, ["◆ Read  input_box.rs (1-3 of 3)", ""]);

        model.set_collapsed(id, false);
        cache.sync(&model, 80);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                "◆ Read  src/tui/input_box.rs (1-3 of 3)",
                "│",
                "│ 1  use std::collections::VecDeque;",
                "│ 2  ",
                "│ 3  use unicode_width::UnicodeWidthChar;",
                "",
            ]
        );
        assert!(
            lines
                .iter()
                .filter(|line| line.starts_with('│') || line.contains("use "))
                .all(|line| line.starts_with('│')),
            "read body keeps the rail under the diamond: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("src/tui/input_box.rs") && !line.contains("◆ Read")),
            "path must not repeat in the body: {lines:?}"
        );
    }

    #[test]
    fn expanded_single_read_keeps_every_line() {
        let content = (1..=12)
            .map(|index| format!("line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "c1", "src/long.rs", &content);
        model.set_collapsed(model.entries()[0].id(), false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert!(
            lines.iter().any(|line| line.contains("line-1")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("line-12")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("… +")),
            "single-file reads must not clip body lines: {lines:?}"
        );
    }

    #[test]
    fn grouped_read_expanded_height_includes_each_member_display() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "c1", "a.rs", "fn a() {}");
        finish_read_with_display(&mut model, "c2", "b.rs", "fn b() {}");
        finish_tool(&mut model, "c3", "read_file", "remaining.rs");
        let first = model.entries()[0].id();
        let second = model.entries()[1].id();
        model.set_collapsed(first, false);
        model.set_collapsed(second, false);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, false);
        let collapsed_height = cache.total_lines();

        sync_groups(&mut cache, &model, 80, true);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert!(
            cache.total_lines() > collapsed_height,
            "expanded grouped reads must grow with member content: {lines:?}"
        );
        assert!(lines.iter().any(|line| line.contains("a.rs")));
        assert!(lines.iter().any(|line| line.contains("b.rs")));
        assert!(lines.iter().any(|line| line.contains("fn a")));
        assert!(lines.iter().any(|line| line.contains("fn b")));
        let first_header = lines
            .iter()
            .position(|line| line.contains("Read  a.rs"))
            .unwrap();
        let first_body = lines.iter().position(|line| line.contains("fn a")).unwrap();
        let second_header = lines
            .iter()
            .position(|line| line.contains("Read  b.rs"))
            .unwrap();
        assert_eq!(first_body, first_header + 2, "blank before body: {lines:?}");
        assert_eq!(lines[first_header + 1], "│");
        assert_eq!(second_header, first_body + 2, "{lines:?}");
        assert!(
            lines
                .iter()
                .filter(|line| line.contains("fn a") || line.contains("fn b"))
                .all(|line| line.starts_with('│')),
            "expanded grouped read bodies keep the rail: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .filter(|line| line.contains('◆'))
                .all(|line| line.starts_with('◆')),
            "expanded member titles stay in the collapsed column: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Read 3 files") && !line.contains('│')),
            "group header stays rail-less: {lines:?}"
        );
    }

    #[test]
    fn grouped_list_expanded_height_includes_each_member_display() {
        let mut model = TranscriptModel::default();
        finish_list_with_display(
            &mut model,
            "l1",
            "src",
            vec![ListRow::File {
                path: "a.rs".into(),
                depth: 1,
            }],
        );
        finish_list_with_display(
            &mut model,
            "l2",
            "tests",
            vec![ListRow::File {
                path: "b.rs".into(),
                depth: 1,
            }],
        );
        finish_tool(&mut model, "l3", "list_dir", "remaining");
        let first = model.entries()[0].id();
        let second = model.entries()[1].id();
        model.set_collapsed(first, false);
        model.set_collapsed(second, false);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, false);
        let collapsed_height = cache.total_lines();

        sync_groups(&mut cache, &model, 80, true);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert!(
            cache.total_lines() > collapsed_height,
            "expanded grouped lists must grow with member content: {lines:?}"
        );
        assert!(lines.iter().any(|line| line.contains("- src/")));
        assert!(lines.iter().any(|line| line.contains("- tests/")));
        assert!(lines.iter().any(|line| line.contains("a.rs")));
        assert!(lines.iter().any(|line| line.contains("b.rs")));
        let first_file = lines.iter().position(|line| line.contains("a.rs")).unwrap();
        let next_header = lines
            .iter()
            .position(|line| line.contains("List  tests"))
            .unwrap();
        assert_eq!(next_header, first_file + 2, "{lines:?}");
        assert_eq!(
            cache.anchor_at(next_header).map(|anchor| anchor.target),
            Some(InteractionTarget::Member(second))
        );
        let last_file = lines.iter().position(|line| line.contains("b.rs")).unwrap();
        assert!(lines[last_file + 1].is_empty(), "{lines:?}");
        assert!(lines[0].contains("Listed 3 dirs"), "{lines:?}");
        assert!(
            lines[last_file + 2].contains("List  remaining"),
            "{lines:?}"
        );
        assert!(lines.last().is_some_and(String::is_empty), "{lines:?}");
        assert!(
            lines
                .iter()
                .filter(|line| line.contains("a.rs") || line.contains("b.rs"))
                .all(|line| line.starts_with("│ ") || line.starts_with('◆')),
            "list bodies keep the rail and titles stay put: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .filter(|line| line.contains('◆'))
                .all(|line| line.starts_with('◆')),
            "expanded member titles stay in the collapsed column: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Listed") && !line.contains('│')),
            "group header stays rail-less: {lines:?}"
        );
    }

    #[test]
    fn opened_list_has_one_gap_before_following_thought() {
        let mut model = TranscriptModel::default();
        finish_list_with_display(
            &mut model,
            "l1",
            "src",
            vec![ListRow::File {
                path: "a.rs".into(),
                depth: 1,
            }],
        );
        finish_list_with_display(
            &mut model,
            "l2",
            "tests",
            vec![ListRow::Notice {
                text: "Note: listing truncated".into(),
            }],
        );
        model.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "considering the list".into(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "answer".into(),
            },
            now(),
            tick(),
        );
        let list_ids = model
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Tool { name, .. } if name == "list_dir" => Some(entry.id()),
                _ => None,
            })
            .collect::<Vec<_>>();
        for id in list_ids {
            model.set_collapsed(id, false);
        }

        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        let notice = lines
            .iter()
            .position(|line| line.contains("Note: listing truncated"))
            .expect("list notice");
        let thought = lines
            .iter()
            .position(|line| line.contains("Thought"))
            .expect("following thought");
        assert_eq!(thought, notice + 2, "{lines:?}");
        assert!(lines[notice + 1].is_empty());
        assert!(cache.line_hit(notice + 1).is_none());
    }

    #[test]
    fn expanded_long_read_group_keeps_every_member() {
        let mut model = TranscriptModel::default();
        for index in 0..12 {
            finish_tool(
                &mut model,
                &format!("r{index}"),
                "read_file",
                &format!("src/file-{index}.rs"),
            );
        }
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 14, "header, members, and tail gap: {lines:?}");
        assert!(lines.iter().any(|line| line.contains("file-0.rs")));
        assert!(lines.iter().any(|line| line.contains("file-11.rs")));
        assert!(!lines.iter().any(|line| line.contains("… +")));
        assert!(
            lines.iter().all(|line| !line.contains('│')),
            "long read groups must not use the tool rail: {lines:?}"
        );
    }

    #[test]
    fn expanded_long_list_group_keeps_every_member() {
        let mut model = TranscriptModel::default();
        for index in 0..12 {
            finish_tool(
                &mut model,
                &format!("l{index}"),
                "list_dir",
                &format!("dir-{index}"),
            );
        }
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 14, "header, members, and tail gap: {lines:?}");
        assert!(lines.iter().any(|line| line.contains("dir-0")));
        assert!(lines.iter().any(|line| line.contains("dir-11")));
        assert!(!lines.iter().any(|line| line.contains("… +")));
        assert!(
            lines.iter().all(|line| !line.contains('│')),
            "long list groups must not use the tool rail: {lines:?}"
        );
    }

    #[test]
    fn mixed_read_and_list_form_one_activity_group() {
        let mut model = TranscriptModel::default();
        finish_tool(&mut model, "r1", "read_file", "src/app.rs");
        finish_tool(&mut model, "r2", "read_file", "src/render.rs");
        finish_tool(&mut model, "l1", "list_dir", "src");
        finish_tool(&mut model, "l2", "list_dir", "tests");
        let mut cache = ScrollbackCache::new();

        cache.sync(&model, 80);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(lines, ["▸ Read 2 files, Listed 2 dirs", ""]);
    }

    #[test]
    fn semantic_gaps_separate_dialogue_and_turn_marker_while_packing_collapsed_activity() {
        let mut model = TranscriptModel::default();
        model.begin_turn(tick());
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "first reply".into(),
            },
            now(),
            tick(),
        );
        finish_tool(&mut model, "r1", "read_file", "src/app.rs");
        model.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "checking the next step".into(),
            },
            now(),
            tick(),
        );
        finish_tool(&mut model, "l1", "list_dir", "src");
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "second reply".into(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "p1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: String::new(),
                },
            },
            now(),
            tick(),
        );
        let mut cache = ScrollbackCache::new();

        cache.sync(&model, 80);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(|line| flatten(line).trim_end().to_string())
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 8, "semantic gaps missing: {lines:?}");
        assert_eq!(lines[0], "first reply");
        assert_eq!(lines[1], "");
        assert!(
            lines[2].starts_with("▸ Read 1 file, Listed 1 dir"),
            "{lines:?}"
        );
        assert_eq!(lines[3], "");
        assert_eq!(lines[4], "second reply");
        assert_eq!(lines[5], "");
        assert!(lines[6].starts_with("Worked "), "{lines:?}");
        assert_eq!(lines[7], "");
    }

    #[test]
    fn semantic_gap_is_not_hittable_selectable_or_a_new_anchor() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::TextDelta {
                text: "reply".into(),
            },
            now(),
            tick(),
        );
        finish_tool(&mut model, "r1", "read_file", "src/app.rs");
        let assistant_id = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();

        cache.sync(&model, 80);

        assert_eq!(flatten(cache.visible_painted(1, 1)[0]).trim(), "");
        assert!(cache.line_hit(1).is_none(), "gap must not be clickable");
        assert_eq!(
            cache.text_point(1, 0, true),
            None,
            "gap must not select text"
        );
        assert_eq!(
            cache.anchor_at(1).map(|anchor| anchor.target),
            Some(InteractionTarget::Member(assistant_id)),
            "a gap belongs to the preceding block for scroll anchoring"
        );
    }

    #[test]
    fn failed_read_stays_in_activity_group() {
        let mut model = TranscriptModel::default();
        finish_tool(&mut model, "c1", "read_file", "src/a.rs");
        finish_tool(&mut model, "c2", "read_file", "src/b.rs");
        finish_tool_with_status(&mut model, "c3", "read_file", "src/secret.rs", false);
        finish_tool(&mut model, "c4", "read_file", "src/c.rs");
        finish_tool(&mut model, "c5", "read_file", "src/d.rs");
        let mut cache = ScrollbackCache::new();

        cache.sync(&model, 80);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert_eq!(lines, ["▸ Read 5 files · 1 failed", ""]);
    }

    #[test]
    fn mixed_running_and_failed_group_still_runs_in_view() {
        let mut model = TranscriptModel::default();
        finish_tool_with_status(&mut model, "r1", "read_file", "src/secret.rs", false);
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "s1".into(),
                name: "grep".into(),
                summary: "needle".into(),
                display: None,
            },
            now(),
            tick(),
        );
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);

        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("running") && line.contains("failed")),
            "header must show both statuses: {lines:?}"
        );
        assert!(
            cache.running_tool_in_view(0, cache.total_lines()),
            "a Running member must keep the group in the running tick path: {lines:?}"
        );
    }

    #[test]
    fn selection_preserves_semantic_wrap_boundaries() {
        let mut model = TranscriptModel::default();
        model.echo_user("hello world", now());
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 5);

        let selection = TextSelection {
            anchor: cache.text_point(0, 2, true).expect("first character"),
            head: cache
                .text_point(cache.total_lines().saturating_sub(2), 3, true)
                .expect("last character"),
        };

        assert_eq!(
            cache.selected_text(selection).as_deref(),
            Some("hello world")
        );

        let mut model = TranscriptModel::default();
        model.echo_user("abcdefgh", now());
        cache.sync(&model, 4);
        let last = cache.total_lines().saturating_sub(2);
        let selection = TextSelection {
            anchor: cache.text_point(0, 2, true).expect("first character"),
            head: cache.text_point(last, 3, true).expect("last character"),
        };
        assert_eq!(cache.selected_text(selection).as_deref(), Some("abcdefgh"));

        let mut model = TranscriptModel::default();
        model.echo_user("hello\nworld", now());
        cache.sync(&model, 20);
        let selection = TextSelection {
            anchor: cache.text_point(0, 2, true).expect("first character"),
            head: cache.text_point(1, 6, true).expect("last character"),
        };
        assert_eq!(
            cache.selected_text(selection).as_deref(),
            Some("hello\nworld")
        );

        let mut model = TranscriptModel::default();
        model.echo_user("hello\n\nworld", now());
        cache.sync(&model, 20);
        let last = cache.total_lines().saturating_sub(2);
        let selection = TextSelection {
            anchor: cache.text_point(0, 2, true).expect("first character"),
            head: cache.text_point(last, 6, true).expect("last character"),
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
                display: None,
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
        let tool_start = cache
            .entry_span(model.entries()[1].id())
            .expect("tool cache entry")
            .0;

        assert_eq!(
            cache.text_point(tool_start, 0, true),
            None,
            "tool indicator remains chrome"
        );
        let header_label = cache
            .text_point(tool_start, 2, true)
            .expect("header label is copyable");
        assert_eq!(
            cache
                .selected_text(TextSelection {
                    anchor: header_label,
                    head: cache
                        .text_point(tool_start, 4, true)
                        .expect("header label end"),
                })
                .as_deref(),
            Some("Run"),
            "header copy omits the indicator"
        );
        assert_eq!(
            cache.text_point(tool_start + 1, 0, true),
            None,
            "tool tree prefix is chrome"
        );
        let start = cache
            .text_point(tool_start + 1, 2, true)
            .expect("tool output body");
        let end = cache
            .text_point(tool_start + 1, 12, true)
            .expect("tool output end");
        assert_eq!(
            cache
                .selected_text(TextSelection {
                    anchor: start,
                    head: end,
                })
                .as_deref(),
            Some("tool output")
        );
        let copied = cache
            .selected_text(TextSelection {
                anchor: cache.text_point(0, 2, true).expect("user body"),
                head: end,
            })
            .expect("cross-card copy");
        assert!(copied.contains("prompt"), "{copied:?}");
        assert!(copied.contains("Run"), "{copied:?}");
        assert!(copied.contains("tool output"), "{copied:?}");
        assert!(
            !copied.contains('◆') && !copied.contains('│'),
            "copy must omit indicator and rail: {copied:?}"
        );
    }

    #[test]
    fn activity_cross_member_copy_keeps_body_joiners() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "r1", "a.rs", "alpha-one\nalpha-two");
        finish_read_with_display(&mut model, "r2", "b.rs", "beta-one\nbeta-two");
        model.set_collapsed(model.entries()[0].id(), false);
        model.set_collapsed(model.entries()[1].id(), false);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        let painted = cache.visible_painted(0, cache.total_lines());
        let alpha = painted
            .iter()
            .position(|line| flatten(line).contains("alpha-one"))
            .expect("first member body");
        let beta = painted
            .iter()
            .position(|line| flatten(line).contains("beta-two"))
            .expect("second member body");
        let start_col = painted[alpha]
            .selectable
            .as_ref()
            .expect("alpha selectable")
            .display_start;
        let end_col = painted[beta]
            .selectable
            .as_ref()
            .expect("beta selectable")
            .display_start
            .saturating_add(
                unicode_width::UnicodeWidthStr::width(
                    painted[beta].selectable.as_ref().unwrap().text.as_str(),
                )
                .saturating_sub(1),
            );
        let start = cache
            .text_point(alpha, start_col, true)
            .expect("alpha body start");
        let end = cache
            .text_point(beta, end_col, true)
            .expect("beta body end");
        let copied = cache
            .selected_text(TextSelection {
                anchor: start,
                head: end,
            })
            .expect("cross-member copy");
        assert!(
            copied.contains("alpha-one")
                && copied.contains("alpha-two")
                && copied.contains("beta-one")
                && copied.contains("beta-two"),
            "{copied:?}"
        );
        assert!(
            copied.contains('\n'),
            "member bodies keep newline joiners: {copied:?}"
        );
        assert!(
            copied.contains("Read  b.rs"),
            "crossing members includes the next header label: {copied:?}"
        );
        assert!(
            !copied.contains('◆') && !copied.contains('▸') && !copied.contains('▾'),
            "copy must omit indicators: {copied:?}"
        );
        assert!(
            !copied.contains('│'),
            "copy must omit the member rail: {copied:?}"
        );
        assert!(
            !copied.chars().next().is_some_and(|ch| ch.is_ascii_digit()),
            "read copy must not start at the gutter: {copied:?}"
        );
    }

    fn copy_line_containing(cache: &ScrollbackCache, needle: &str) -> String {
        let painted = cache.visible_painted(0, cache.total_lines());
        let index = painted
            .iter()
            .position(|line| flatten(line).contains(needle))
            .unwrap_or_else(|| {
                let lines: Vec<_> = painted.iter().map(|line| flatten(line)).collect();
                panic!("missing {needle:?} in {lines:?}")
            });
        let selectable = painted[index].selectable.as_ref().unwrap_or_else(|| {
            let lines: Vec<_> = painted
                .iter()
                .enumerate()
                .map(|(i, line)| {
                    format!(
                        "{i}: selectable={} {:?}",
                        line.selectable.is_some(),
                        flatten(line)
                    )
                })
                .collect();
            panic!("line {index} is not copyable for {needle:?}: {lines:?}")
        });
        let start = cache
            .text_point(index, selectable.display_start, true)
            .expect("copy start");
        let end_col = selectable.display_start.saturating_add(
            unicode_width::UnicodeWidthStr::width(selectable.text.as_str()).saturating_sub(1),
        );
        let end = cache.text_point(index, end_col, true).expect("copy end");
        cache
            .selected_text(TextSelection {
                anchor: start,
                head: end,
            })
            .expect("selected text")
    }

    #[test]
    fn interactive_in_view_keeps_middle_search_when_header_is_offscreen() {
        let mut model = TranscriptModel::default();
        let long = (1..=30)
            .map(|n| format!("body-line-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        finish_read_with_display(&mut model, "r1", "src/long.rs", &long);
        finish_search_with_hits(&mut model, "s1", false, 3);
        finish_read_with_display(&mut model, "r2", "src/tail.rs", "tail");
        let first = model.entries()[0].id();
        let search = model.entries()[1].id();
        model.set_collapsed(first, false);
        let units = scan_activity(model.entries());
        let ActivityUnit::Group(run) = &units[0] else {
            panic!("group")
        };
        let mut state = ActivityState::default();
        state.set_expanded(run.group_id, true);
        let mut cache = ScrollbackCache::new();
        cache.sync_activity(&model, 80, None, &units, &state, 1);
        let (header_start, _) = cache
            .target_span(InteractionTarget::GroupHeader(run.group_id))
            .expect("header");
        let (search_start, search_len) = cache
            .target_span(InteractionTarget::Member(search))
            .expect("search");
        assert!(search_start > header_start);
        let in_view = cache.interactive_in_view(search_start, search_len.max(1));
        assert!(
            in_view.contains(&InteractionTarget::Member(search)),
            "{in_view:?}"
        );
        assert!(
            !in_view.contains(&InteractionTarget::GroupHeader(run.group_id)),
            "header must not be treated as visible: {in_view:?}"
        );
        assert_eq!(
            cache.line_hit(search_start).map(|hit| hit.target),
            Some(InteractionTarget::Member(search))
        );
    }

    #[test]
    fn activity_copy_omits_read_gutter_and_keeps_error_and_cancel_text() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "r1", "src/copy.rs", "fn unique_copy_body() {}");
        finish_read_with_display(&mut model, "r2", "src/other.rs", "fn other() {}");
        model.set_collapsed(model.entries()[0].id(), false);
        model.system("unique-e2e-error: boom", crate::tui::SystemKind::Error);
        model.set_permission_preview(
            "edit_file",
            &tools::PermissionPreview {
                requirement: Default::default(),
                source_agent_id: None,
                execution_owner: None,
                source_agent_path: None,
                source_session_id: None,
                classifier_reason: None,
                call_id: "edit-1".into(),
                summary: "docs/CHANGELOG.md".into(),
                display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                    path: "docs/CHANGELOG.md".into(),
                    kind: tools::EditKind::Update,
                    prior_existence_unknown: false,
                    hunks: vec![tools::DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![tools::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: tools::DiffLineKind::Insert,
                            text: "unused-preview".into(),
                        }],
                    }],
                    additions: 1,
                    deletions: 0,
                    line_count: None,
                    preview: None,
                })),
            },
        );
        model.cancel_pending_permission();
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);

        let header = copy_line_containing(&cache, "Read 2 files");
        assert!(header.contains("Read 2 files"), "{header:?}");
        assert!(
            !header.contains('▸') && !header.contains('▾') && !header.contains('◆'),
            "{header:?}"
        );

        let member_header = copy_line_containing(&cache, "src/copy.rs");
        assert!(member_header.contains("Read"), "{member_header:?}");
        assert!(
            !member_header.contains('│') && !member_header.contains('◆'),
            "member header copy skips the rail and diamond: {member_header:?}"
        );

        let body = copy_line_containing(&cache, "unique_copy_body");
        assert_eq!(body, "fn unique_copy_body() {}");
        assert!(!body.contains("1  "));

        let lines: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("unique-e2e-error: boom")),
            "system error must stay readable: {lines:?}"
        );

        let cancel = copy_line_containing(&cache, "cancelled");
        assert!(cancel.contains("cancelled"), "{cancel:?}");
        assert!(
            !cancel.contains('│'),
            "cancel copy must omit the rail: {cancel:?}"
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

    fn live_retry(path: &str) -> TranscriptModel {
        let mut edit = crate::tui::render::retry_edit_display();
        edit.path = path.into();
        live_edit(edit)
    }

    fn live_edit(edit: tools::EditDisplay) -> TranscriptModel {
        let path = edit.path.as_str();
        let mut model = TranscriptModel::default();
        for event in [
            SessionEvent::ToolStarted {
                call_id: "retry".into(),
                name: "edit_file".into(),
                summary: path.into(),
                display: None,
            },
            SessionEvent::ToolFinished {
                call_id: "retry".into(),
                name: "edit_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: path.into(),
                preview: format!("updated {path}"),
                preview_truncated: false,
                display: Some(ToolDisplayData::Edit(edit)),
            },
        ] {
            model.apply_event(&event, now(), tick());
        }
        model
    }

    fn retry_selection(cache: &ScrollbackCache) -> TextSelection {
        let rows = cache.visible_painted(0, cache.total_lines());
        let first = rows
            .iter()
            .position(|l| flatten(l).contains("c >= 400"))
            .unwrap();
        let last = rows
            .iter()
            .rposition(|l| flatten(l).ends_with('}'))
            .unwrap();
        TextSelection {
            anchor: cache.text_point(first, 0, false).unwrap(),
            head: cache.text_point(last, usize::MAX, false).unwrap(),
        }
    }

    #[test]
    fn records_5b_copy_trailing_spaces_across_gutter_transition() {
        let source = format!("{}  ", "a".repeat(55));
        let mut edit = crate::tui::render::retry_edit_display();
        edit.path = "notes.md".into();
        edit.additions = 1;
        edit.deletions = 0;
        edit.hunks = vec![tools::DiffHunk {
            header: "@@ -0,0 +1 @@".into(),
            lines: vec![tools::DiffLine {
                kind: tools::DiffLineKind::Insert,
                old_line: None,
                new_line: Some(1),
                text: source.clone(),
            }],
        }];
        let mut model = live_edit(edit);
        model.set_collapsed(model.entries()[0].id(), false);
        let mut cache = ScrollbackCache::new();
        for width in [63, 64, 65] {
            cache.sync(&model, width);
            let rows = cache.visible_painted(0, cache.total_lines());
            let first = rows
                .iter()
                .position(|r| flatten(r).contains("aaaa"))
                .unwrap();
            let row = cache.selectable_line(first).unwrap();
            let start = cache
                .text_point(
                    first,
                    row.display_start + row.text.find("aaaa").unwrap(),
                    true,
                )
                .unwrap();
            let end = (first..rows.len())
                .rev()
                .find_map(|line| cache.text_point(line, usize::MAX, false))
                .unwrap();
            for (anchor, head) in [(start, end), (end, start)] {
                assert_eq!(
                    cache
                        .selected_text(TextSelection { anchor, head })
                        .as_deref(),
                    Some(source.as_str()),
                    "width {width}, {anchor:?} to {head:?}"
                );
            }
        }
    }

    #[test]
    fn records_5b_fold_invalidates_header_drag_when_copy_changes() {
        let mut model = live_retry("src/http/retry.rs");
        let id = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();
        model.set_collapsed(id, false);
        cache.sync(&model, 76);
        let header = cache.selectable_line(0).unwrap().clone();
        let anchor = cache.text_point(0, 0, false).unwrap();
        let head = cache.text_point(0, usize::MAX, false).unwrap();
        let selection = TextSelection { anchor, head };
        assert_eq!(
            cache.selected_text(selection).unwrap(),
            "Edit  src/http/retry.rs"
        );

        model.set_collapsed(id, true);
        cache.sync(&model, 76);
        assert_eq!(cache.selectable_line(0), Some(&header));
        assert_eq!(
            cache.selected_text(selection).unwrap(),
            "Edit  src/http/retry.rs  +2/-1"
        );
        assert!(!cache.unchanged(head));
    }

    #[test]
    fn records_5b_copy_and_anchor() {
        use protocol::ConversationItem;
        let mut model = live_retry("src/http/retry.rs");
        let original_entry = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();
        model.set_collapsed(original_entry, true);
        cache.sync(&model, 36);
        let collapsed_copy = copy_line_containing(&cache, "retry.rs");
        assert_eq!(collapsed_copy, "Edit  src/http/retry.rs  +2/-1");
        model.set_collapsed(original_entry, false);
        cache.sync(&model, 76);
        let expanded_copy = copy_line_containing(&cache, "retry.rs");
        let deleted_copy = copy_line_containing(&cache, "c >= 400");
        let last_copy = copy_line_containing(&cache, "106   }");
        assert_eq!(expanded_copy, "Edit  src/http/retry.rs");
        assert_eq!(deleted_copy, "19 -     c >= 400");
        assert_eq!(last_copy, "106   }");

        let selection = retry_selection(&cache);
        let forward_copy = cache.selected_text(selection).unwrap();
        let reverse_copy = cache
            .selected_text(TextSelection {
                anchor: selection.head,
                head: selection.anchor,
            })
            .unwrap();
        assert_eq!(forward_copy, "19 -     c >= 400\n19 +     c >= 500\n20   }\n… 83 unchanged lines\n104   fn check_retry() {\n105 +     assert!(!retry(404));\n106   }");
        assert_eq!(reverse_copy, forward_copy);
        let inserted = selection.anchor.line + 1;
        let row = cache.selectable_line(inserted).unwrap();
        let select = |needle: &str| {
            let column = row.display_start + row.text.find(needle).unwrap();
            cache
                .selected_text(TextSelection {
                    anchor: TextPoint {
                        line: inserted,
                        column,
                    },
                    head: TextPoint {
                        line: inserted,
                        column: column + needle.len() - 1,
                    },
                })
                .unwrap()
        };
        let code_only = select("c >= 500");
        assert_eq!(code_only, "c >= 500");
        assert_eq!(select("19"), "19");
        let anchor = cache.anchor_at(inserted).unwrap();
        cache.sync(&model, 36);
        let resolved = cache.resolve(&model, &anchor);
        let restored = cache.anchor_at(resolved).unwrap();
        let resolved_entry = restored.entry_id();
        assert_eq!(resolved_entry, original_entry);
        assert_eq!(restored.point, anchor.point);
        assert_eq!(
            cache.selected_text(retry_selection(&cache)).unwrap(),
            forward_copy
        );

        let display = ToolDisplayData::Edit(crate::tui::render::retry_edit_display());
        let mut replay = TranscriptModel::default();
        let call = protocol::ToolCall {
            id: "retry".into(),
            name: "edit_file".into(),
            arguments: r#"{"file_path":"src/http/retry.rs","old_string":"400","new_string":"500"}"#
                .into(),
        };
        let result = serde_json::from_value(serde_json::json!({
            "type": "tool_result",
            "tool_call_id": "retry",
            "content": "updated src/http/retry.rs",
            "ok": true,
            "display": display,
        }))
        .unwrap();
        replay.replace_items(&[ConversationItem::assistant("", vec![call]), result]);
        replay.set_collapsed(replay.entries()[0].id(), false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&replay, 76);
        let replayed_copy = cache.selected_text(retry_selection(&cache)).unwrap();
        assert_eq!(replayed_copy, forward_copy);
    }

    #[test]
    fn records_5b_omit_only_visual_padding_and_extra_numbers() {
        let mut model = live_retry("路径  名/e\u{301}  retry.rs");
        let id = model.entries()[0].id();
        let mut cache = ScrollbackCache::new();
        model.set_collapsed(id, true);
        cache.sync(&model, 76);
        assert_eq!(
            copy_line_containing(&cache, "retry.rs"),
            "Edit  路径  名/e\u{301}  retry.rs  +2/-1"
        );
        model.set_collapsed(id, false);
        cache.sync(&model, 76);
        assert_eq!(
            copy_line_containing(&cache, "retry.rs"),
            "Edit  路径  名/e\u{301}  retry.rs"
        );
        let selection = retry_selection(&cache);
        let last = selection.head.line;
        let point = |column| TextPoint { line: last, column };
        assert_eq!(
            cache.selected_text(TextSelection {
                anchor: point(2),
                head: point(4)
            }),
            None
        );
        assert_eq!(
            cache
                .selected_text(TextSelection {
                    anchor: point(5),
                    head: point(8)
                })
                .as_deref(),
            Some("106")
        );
        let previous = cache.text_point(last - 1, 0, false).unwrap();
        assert_eq!(
            cache
                .selected_text(TextSelection {
                    anchor: previous,
                    head: point(4)
                })
                .as_deref(),
            Some("105 +     assert!(!retry(404));")
        );
    }

    #[test]
    fn cancelled_edit_cache_hides_and_restores_structured_body() {
        let mut model = TranscriptModel::default();
        model.set_permission_preview(
            "edit_file",
            &tools::PermissionPreview {
                requirement: Default::default(),
                source_agent_id: None,
                execution_owner: None,
                source_agent_path: None,
                source_session_id: None,
                classifier_reason: None,
                call_id: "edit-1".into(),
                summary: "docs/CHANGELOG.md".into(),
                display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                    path: "docs/CHANGELOG.md".into(),
                    kind: tools::EditKind::Update,
                    prior_existence_unknown: false,
                    hunks: vec![tools::DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![
                            tools::DiffLine {
                                old_line: Some(1),
                                new_line: None,
                                kind: tools::DiffLineKind::Delete,
                                text: "old_value".into(),
                            },
                            tools::DiffLine {
                                old_line: None,
                                new_line: Some(1),
                                kind: tools::DiffLineKind::Insert,
                                text: "new_value".into(),
                            },
                        ],
                    }],
                    additions: 1,
                    deletions: 1,
                    line_count: None,
                    preview: None,
                })),
            },
        );
        model.cancel_pending_permission();
        let id = model.entries()[0].id();
        model.set_collapsed(id, true);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let collapsed_height = cache.total_lines();
        let collapsed: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            collapsed.iter().any(|line| line.contains("CHANGELOG.md")),
            "{collapsed:?}"
        );
        assert!(
            collapsed.iter().all(|line| !line.contains("new_value")),
            "cache must hide hunks while collapsed: {collapsed:?}"
        );

        model.set_collapsed(id, false);
        cache.sync(&model, 80);
        let expanded: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert!(
            cache.total_lines() > collapsed_height,
            "expand must grow the cached layout: {expanded:?}"
        );
        assert!(
            expanded.iter().any(|line| line.contains("new_value")),
            "{expanded:?}"
        );
        assert!(
            expanded.iter().any(|line| line.contains("cancelled")),
            "{expanded:?}"
        );

        model.set_collapsed(id, true);
        cache.sync(&model, 80);
        let folded: Vec<_> = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect();
        assert_eq!(cache.total_lines(), collapsed_height);
        assert!(
            folded.iter().all(|line| !line.contains("new_value")),
            "cache must drop hunks after folding: {folded:?}"
        );
    }

    #[test]
    fn cached_tool_rows_follow_width_and_render_revision() {
        use tools::ExecuteDisplay;

        let output = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "run\n$ echo".into(),
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "echo".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "run\n$ echo".into(),
                preview: output.into(),
                preview_truncated: false,
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "echo".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );

        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let wide_height = cache.total_lines();
        let wide_generation = cache.generation();
        let first_revision = model.render_revision();

        cache.sync(&model, 24);
        let narrow_height = cache.total_lines();
        assert_ne!(
            wide_height, narrow_height,
            "cached height must change with width"
        );
        assert!(
            cache.generation() > wide_generation,
            "width change must rebuild cached rows"
        );

        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "run\n$ echo".into(),
                preview: output.into(),
                preview_truncated: false,
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "echo replaced-display".into(),
                    task_id: Some("task-9".into()),
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        assert_ne!(
            model.render_revision(),
            first_revision,
            "replacing display data must bump render_revision"
        );

        let before_rebuild = cache.generation();
        let before_builds = cache.display_builds();
        cache.sync(&model, 24);
        assert!(
            cache.generation() > before_rebuild,
            "display replacement must not return stale cached rows"
        );
        assert!(
            cache.display_builds() > before_builds,
            "render_revision change must rebuild the painted cache"
        );
    }

    #[test]
    fn unchanged_sync_reuses_grouped_display_entries() {
        let mut model = TranscriptModel::default();
        finish_tool(&mut model, "r1", "read_file", "src/app.rs");
        finish_tool(&mut model, "r2", "read_file", "src/render.rs");
        let mut cache = ScrollbackCache::new();

        cache.sync(&model, 80);
        assert_eq!(cache.display_builds(), 1);

        cache.sync(&model, 80);
        assert_eq!(cache.display_builds(), 1);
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
    fn expanded_member_output_separator_anchor_survives_relayout() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "a", "src/a.rs", "fn a() {}");
        finish_read_with_display(&mut model, "b", "src/b.rs", "fn b() {}");
        let first = model.entries()[0].id();
        model.set_collapsed(first, false);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);

        let (header, _) = cache.target_span(InteractionTarget::Member(first)).unwrap();
        let anchor = cache
            .anchor_at(header + 1)
            .expect("output separator anchor");
        assert_eq!(anchor.target, InteractionTarget::Member(first));
        assert_eq!(anchor.point, AnchorPoint::BeforeOutput);
        let heading_gap = cache.anchor_at(1).unwrap();
        assert_eq!(heading_gap.target, InteractionTarget::GroupHeader(first));
        assert_eq!(heading_gap.point, AnchorPoint::After);
        let tail_anchor = cache.anchor_at(cache.total_lines() - 1).unwrap();
        assert_eq!(
            tail_anchor.target,
            InteractionTarget::Member(model.entries()[1].id())
        );
        assert_eq!(tail_anchor.point, AnchorPoint::After);

        for append in [false, true] {
            if append {
                model.echo_user("after the group", now());
            }
            sync_groups(&mut cache, &model, 36, true);
            let resolved = cache.resolve(&model, &anchor);
            let resolved_anchor = cache
                .anchor_at(resolved)
                .expect("resolved output separator");
            assert_eq!(resolved_anchor.target, anchor.target);
            assert_eq!(resolved_anchor.point, anchor.point);
            assert_eq!(flatten(cache.visible_painted(resolved, 1)[0]), "│");

            assert_eq!(cache.resolve(&model, &heading_gap), 1);
            let resolved_tail = cache.resolve(&model, &tail_anchor);
            assert!(resolved_tail > resolved);
            let resolved_tail_anchor = cache.anchor_at(resolved_tail).unwrap();
            assert_eq!(resolved_tail_anchor.target, tail_anchor.target);
            assert_eq!(resolved_tail_anchor.point, tail_anchor.point);
        }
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
                        .entry_span(anchor.entry_id())
                        .expect("header entry must remain in cache");
                    assert_eq!(resolved, start, "header roundtrip at {offset}");
                }
                AnchorPoint::Content { .. } | AnchorPoint::BeforeOutput | AnchorPoint::After => {
                    assert_eq!(resolved, offset, "content roundtrip at {offset}");
                }
            }
        }
    }

    #[test]
    fn grouped_member_anchor_survives_earlier_tool_completion() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r1".into(),
                name: "read_file".into(),
                summary: "a.rs".into(),
                display: None,
            },
            now(),
            tick(),
        );
        finish_read_with_display(&mut model, "r2", "b.rs", "alpha\nbeta\ngamma");
        finish_tool(&mut model, "r3", "read_file", "c.rs");
        let second = model.entries()[1].id();
        model.set_collapsed(second, false);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        let second_line = (0..cache.total_lines())
            .find(|&offset| {
                cache.anchor_at(offset).is_some_and(|anchor| {
                    anchor.target == InteractionTarget::Member(second)
                        && flatten(cache.visible_painted(offset, 1)[0]).contains("beta")
                })
            })
            .expect("second read body");
        let anchor = cache.anchor_at(second_line).expect("second read anchor");
        assert_eq!(
            anchor.target,
            InteractionTarget::Member(second),
            "member row must own its anchor"
        );

        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r1".into(),
                name: "read_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "a.rs".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        sync_groups(&mut cache, &model, 80, true);
        let resolved = cache.resolve(&model, &anchor);

        assert_eq!(
            cache.anchor_at(resolved).unwrap().target,
            InteractionTarget::Member(second)
        );
        assert!(flatten(cache.visible_painted(resolved, 1)[0]).contains("beta"));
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
                    a.entry_id() == id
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
    fn bash_rows_keep_position_after_new_output_and_resize() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "bash-anchor".into(),
                name: "bash".into(),
                summary: "count".into(),
                display: Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: "git log --oneline HEAD~20..HEAD | wc -l".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "bash-anchor".into(),
                name: "bash".into(),
                text: "20\n".into(),
            },
            now(),
            tick(),
        );
        model.echo_user("message below", now());
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 100);
        // Header, command, pre-output blank, first output, inter-block gap.
        let anchors: Vec<_> = (0..5)
            .map(|row| (row, cache.anchor_at(row).unwrap()))
            .collect();
        for (row, anchor) in &anchors {
            assert_eq!(cache.resolve(&model, anchor), *row, "initial row {row}");
        }
        model.echo_user("new message below", now());
        cache.sync(&model, 100);
        for (row, anchor) in &anchors {
            assert_eq!(
                cache.resolve(&model, anchor),
                *row,
                "new output moved row {row}"
            );
        }
        let first_output = anchors[3].1;
        cache.sync(&model, 24);
        let resolved = cache.resolve(&model, &first_output);
        assert_eq!(
            cache.visible_painted(resolved, 1)[0].visual_text().trim(),
            "│ 20"
        );
        assert_eq!(cache.resolve(&model, &anchors[2].1), resolved - 1);
        assert_eq!(cache.resolve(&model, &anchors[4].1), resolved + 1);
        let command_anchor = cache.anchor_at(2).unwrap();
        assert!(
            matches!(command_anchor.point, AnchorPoint::Content {
            region: ContentRegion::ToolCommand, source_offset,
        } if source_offset > 0),
            "wrapped command must have its own source coordinates"
        );
        model.echo_user("another update", now());
        cache.sync(&model, 24);
        assert_eq!(cache.resolve(&model, &command_anchor), 2);
        model.set_collapsed(anchors[0].1.entry_id(), true);
        cache.sync(&model, 24);
        assert_eq!(cache.resolve(&model, &first_output), 0);
    }

    #[test]
    fn tool_frame_preserves_output_anchors() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "查看差异\n$ git diff".into(),
                display: None,
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "HEAD-MARKER\nSECOND-LINE\n".into(),
            },
            now(),
            tick(),
        );
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let painted = cache.visible_painted(0, cache.total_lines());
        let spacer = painted
            .iter()
            .position(|line| {
                line.style == LineStyle::ToolOutput
                    && flatten(line).trim_end_matches('│').trim().is_empty()
            })
            .expect("framed blank row");
        assert!(
            matches!(
                cache.anchor_at(spacer).unwrap().point,
                AnchorPoint::BeforeOutput
            ),
            "chrome must not be an output content anchor: {:?}",
            cache.anchor_at(spacer)
        );

        let second = painted
            .iter()
            .position(|line| flatten(line).contains("SECOND-LINE"))
            .expect("second output line");
        let anchor = cache.anchor_at(second).unwrap();
        assert!(
            matches!(
                anchor.point,
                AnchorPoint::Content {
                    region: ContentRegion::ToolOutput,
                    source_offset,
                } if source_offset > 0
            ),
            "output anchors should keep their source offsets: {:?}",
            anchor.point
        );
        assert_eq!(cache.resolve(&model, &anchor), second);

        let header = painted
            .iter()
            .position(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .expect("tool header");
        assert!(cache
            .line_hit(header)
            .is_some_and(|hit| hit.interactive_header));
        assert!(!cache
            .line_hit(second)
            .is_some_and(|hit| hit.interactive_header));
    }

    #[test]
    fn tool_prefix_eviction_falls_back_to_output_base_offset() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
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
                target: InteractionTarget::Member(id),
                visual: None,
                point: AnchorPoint::Content {
                    region: ContentRegion::ToolOutput,
                    source_offset: base,
                },
            },
        );
        assert_eq!(via_old, via_base);
        let resolved_anchor = cache.anchor_at(via_old).unwrap();
        assert_eq!(resolved_anchor.entry_id(), id);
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
                display: None,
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
                    .is_some_and(|line| flatten(line).contains("output truncated"))
            })
            .expect("truncation notice");
        let local_notice = (0..cache.total_lines())
            .find(|&i| {
                cache
                    .visible_painted(i, 1)
                    .first()
                    .is_some_and(|line| flatten(line).contains("rows hidden"))
            })
            .expect("local hidden-lines notice");
        let (start, _) = cache.entry_span(id).unwrap();
        assert_ne!(notice, start, "notice sits under the tool header");

        let anchor = cache.anchor_at(notice).unwrap();
        assert_eq!(anchor.entry_id(), id);
        assert_eq!(
            anchor.point,
            AnchorPoint::Content {
                region: ContentRegion::ToolOutput,
                source_offset: base,
            },
            "truncation notice must be ToolOutput at output_base_offset, not Header"
        );
        assert_eq!(cache.resolve(&model, &anchor), notice);
        let local_anchor = cache.anchor_at(local_notice).unwrap();
        assert!(
            matches!(
                local_anchor.point,
                AnchorPoint::Content {
                    region: ContentRegion::ToolOutput,
                    source_offset,
                } if source_offset > base
            ),
            "local hidden-lines notice must anchor at the head/tail boundary"
        );
        assert_eq!(cache.resolve(&model, &local_anchor), local_notice);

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
        model.replace_items(&[protocol::ConversationItem::Reasoning(
            protocol::ReasoningItem {
                scope: protocol::ProviderScope::new(
                    protocol::ApiBackend::Responses,
                    "test",
                    "test-model",
                ),
                text: None,
                encrypted: Some("opaque".into()),
                id: None,
                raw: None,
                duration_ms: None,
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
                // A fenced blank has visible chrome but still anchors an empty source line.
                if !line
                    .selectable
                    .as_ref()
                    .is_some_and(|text| text.text.trim().is_empty())
                {
                    return None;
                }
                let anchor = cache.anchor_at(offset)?;
                matches!(
                    anchor.point,
                    AnchorPoint::Content {
                        region: ContentRegion::Body,
                        ..
                    }
                )
                .then_some((offset, anchor))
            })
            .collect();
        assert!(
            blanks.len() >= 3,
            "user \\n\\n plus markdown paragraph and fenced blanks, got {blanks:?}"
        );

        for (offset, anchor) in &blanks {
            let (start, _) = cache
                .entry_span(anchor.entry_id())
                .expect("blank line entry");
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
        assert!(blanks.iter().any(|(_, a)| a.entry_id() == user_id));
        assert!(blanks.iter().any(|(_, a)| a.entry_id() == assistant_id));

        cache.sync(&model, 20);
        for (offset, anchor) in &blanks {
            let resolved = cache.resolve(&model, anchor);
            let (start, _) = cache.entry_span(anchor.entry_id()).unwrap();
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
            target: InteractionTarget::Member(lost),
            point: AnchorPoint::Header,
            visual: None,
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
        let start = cache
            .entry_span(model.entries()[5].id())
            .expect("row-5 cache entry")
            .0;
        let window = cache.visible_painted(start, 3);
        assert_eq!(window.len(), 3);
        assert!(flatten(window[0]).contains("row-5"));
        assert!(flatten(window[2]).contains("row-6"));
    }

    fn finish_task_with_display(
        model: &mut TranscriptModel,
        call_id: &str,
        name: &str,
        display: TaskDisplay,
    ) {
        let display = Some(ToolDisplayData::Task(display));
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: name.into(),
                summary: name.into(),
                display: display.clone(),
            },
            now(),
            tick(),
        );
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: name.into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: name.into(),
                preview: String::new(),
                preview_truncated: false,
                display,
            },
            now(),
            tick(),
        );
    }

    #[test]
    fn structured_read_anchors_roundtrip_and_survive_resize() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(&mut model, "r1", "a.rs", "first\nsecond\nthird");
        let id = model.entries()[0].id();
        model.set_collapsed(id, false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let row = cache
            .visible_painted(0, 99)
            .iter()
            .position(|line| flatten(line).contains("2  second"))
            .unwrap();
        let anchor = cache.anchor_at(row).unwrap();
        assert_eq!(cache.resolve(&model, &anchor), row);
        cache.sync(&model, 24);
        let resolved = cache.resolve(&model, &anchor);
        assert!(flatten(cache.visible_painted(resolved, 1)[0]).contains("2  second"));
    }

    #[test]
    fn structured_display_anchors_do_not_depend_on_prompt_preview() {
        use tools::{
            DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, SearchDisplay, SearchGroup,
            SearchLine, SearchLineKind,
        };
        let cases = [
            (
                "edit_file",
                ToolDisplayData::Edit(EditDisplay {
                    path: "a.rs".into(),
                    kind: EditKind::Update,
                    prior_existence_unknown: false,
                    additions: 1,
                    deletions: 0,
                    line_count: None,
                    preview: None,
                    hunks: vec![DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: DiffLineKind::Insert,
                            text: "target_word".into(),
                        }],
                    }],
                }),
            ),
            (
                "list_dir",
                ToolDisplayData::List(ListDisplay {
                    root: "src".into(),
                    rows: vec![ListRow::File {
                        path: "target_word".into(),
                        depth: 1,
                    }],
                    entry_count: 1,
                    truncated: false,
                }),
            ),
            (
                "grep",
                ToolDisplayData::Search(SearchDisplay {
                    pattern: "word".into(),
                    scope: ".".into(),
                    truncated: false,
                    groups: vec![SearchGroup {
                        path: "a.rs".into(),
                        lines: vec![SearchLine {
                            line_number: 42,
                            kind: SearchLineKind::Match,
                            text: "target_word".into(),
                            matched_ranges: Vec::new(),
                        }],
                    }],
                }),
            ),
            (
                "get_task_output",
                ToolDisplayData::Task(TaskDisplay {
                    tasks: vec![
                        TaskItem {
                            id: "a".into(),
                            status: ToolDisplayStatus::Running,
                            output: "earlier".into(),
                            output_truncated: false,
                        },
                        TaskItem {
                            id: "b".into(),
                            status: ToolDisplayStatus::Running,
                            output: "target_word".into(),
                            output_truncated: false,
                        },
                    ],
                }),
            ),
        ];
        for (name, display) in cases {
            let mut model = TranscriptModel::default();
            model.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c".into(),
                    name: name.into(),
                    summary: name.into(),
                    display: None,
                },
                now(),
                tick(),
            );
            model.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: "c".into(),
                    name: name.into(),
                    ok: true,
                    outcome: InvocationOutcome::Succeeded,
                    summary: name.into(),
                    preview: String::new(),
                    preview_truncated: false,
                    display: Some(display),
                },
                now(),
                tick(),
            );
            model.set_collapsed(model.entries()[0].id(), false);
            let mut cache = ScrollbackCache::new();
            cache.sync(&model, 80);
            let row = cache
                .visible_painted(0, 99)
                .iter()
                .position(|line| flatten(line).contains("target_word"))
                .unwrap();
            let anchor = cache.anchor_at(row).unwrap();
            assert_eq!(cache.resolve(&model, &anchor), row, "{name}");
            cache.sync(&model, 24);
            let resolved = cache.resolve(&model, &anchor);
            assert!(
                flatten(cache.visible_painted(resolved, 1)[0]).contains("target_word"),
                "{name}"
            );
        }
    }

    #[test]
    fn wrapped_structured_rows_each_have_their_own_anchor() {
        let mut model = TranscriptModel::default();
        finish_read_with_display(
            &mut model,
            "r",
            "a.rs",
            "abcdefghijklmnopqrstuvwxyz0123456789\n\nlast",
        );
        model.set_collapsed(model.entries()[0].id(), false);
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 16);
        for (row, line) in cache.visible_painted(0, 99).iter().enumerate() {
            if line.selectable.is_some() {
                let anchor = cache.anchor_at(row).unwrap();
                assert_eq!(cache.resolve(&model, &anchor), row, "{}", flatten(line));
            }
        }
    }

    #[test]
    fn structured_group_anchor_keeps_member_when_an_earlier_read_finishes() {
        let mut model = TranscriptModel::default();
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r1".into(),
                name: "read_file".into(),
                summary: "a.rs".into(),
                display: None,
            },
            now(),
            tick(),
        );
        finish_read_with_display(&mut model, "r2", "b.rs", "first\nsecond\nthird");
        let second_id = model.entries()[1].id();
        model.set_collapsed(second_id, false);
        let mut cache = ScrollbackCache::new();
        sync_groups(&mut cache, &model, 80, true);
        let row = cache
            .visible_painted(0, 99)
            .iter()
            .position(|line| flatten(line).contains("2  second"))
            .unwrap();
        let anchor = cache.anchor_at(row).unwrap();
        assert_eq!(anchor.target, InteractionTarget::Member(second_id));
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r1".into(),
                name: "read_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "a.rs".into(),
                preview: String::new(),
                preview_truncated: false,
                display: Some(ToolDisplayData::Read(ReadDisplay {
                    path: "a.rs".into(),
                    start_line: 1,
                    total_lines: 1,
                    content: "earlier".into(),
                    truncated: false,
                })),
            },
            now(),
            tick(),
        );
        sync_groups(&mut cache, &model, 80, true);
        let resolved = cache.resolve(&model, &anchor);
        assert!(flatten(cache.visible_painted(resolved, 1)[0]).contains("2  second"));
        assert_eq!(
            cache.anchor_at(resolved).unwrap().target,
            InteractionTarget::Member(second_id)
        );
        sync_groups(&mut cache, &model, 24, true);
        let resolved = cache.resolve(&model, &anchor);
        assert!(flatten(cache.visible_painted(resolved, 1)[0]).contains("2  second"));
    }

    #[test]
    fn expanded_task_display_parses_cr_and_compact_kill_height() {
        let mut model = TranscriptModel::default();
        finish_task_with_display(
            &mut model,
            "w1",
            "get_task_output",
            TaskDisplay {
                tasks: vec![TaskItem {
                    id: "b-a".into(),
                    output_truncated: false,
                    status: ToolDisplayStatus::Completed { exit_code: Some(0) },
                    output: "10%\r20%\n".into(),
                }],
            },
        );
        let mut cache = ScrollbackCache::new();
        cache.sync(&model, 80);
        let lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .collect::<Vec<_>>();
        assert!(lines.iter().any(|line| line.contains("b-a")));
        assert!(lines.iter().any(|line| line.contains("20%")));
        assert!(!lines.iter().any(|line| line.contains("10%")));
        assert!(lines.iter().any(|line| line.contains("completed")));

        let mut kill_model = TranscriptModel::default();
        finish_task_with_display(
            &mut kill_model,
            "k1",
            "kill_task",
            TaskDisplay {
                tasks: vec![TaskItem {
                    id: "b-1".into(),
                    output_truncated: false,
                    status: ToolDisplayStatus::Killed,
                    output: String::new(),
                }],
            },
        );
        cache.sync(&kill_model, 80);
        let kill_lines = cache
            .visible_painted(0, cache.total_lines())
            .into_iter()
            .map(flatten)
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        assert!(
            kill_lines.len() <= 3,
            "kill should stay compact: {kill_lines:?}"
        );
        assert!(kill_lines.iter().any(|line| line.contains("killed")));
    }
}
