use super::*;
use crate::tui::rail::activity::{
    format_compact_elapsed, RailActivityRow, RailFilter, RailGroupKind, RailItemState,
};
use crate::tui::rail::{RailActivityGroupPlan, RailControl};

#[derive(Debug, Clone)]
pub(super) struct RailControlArm {
    pub(super) control: RailControl,
    pub(super) rect: Rect,
    pub(super) geometry_generation: u64,
    pub(super) session_epoch: u64,
}

impl TuiView {
    pub(super) fn cancel_rail_control_arm(&mut self) {
        self.rail_control_arm = None;
    }

    pub(super) fn arm_rail_control(&mut self, position: Position) {
        if !self.rail_frame_valid || self.card_slot_occupied() || self.overlays.queue_focused() {
            return;
        }
        self.rail_control_arm = self
            .geometry
            .rail_controls
            .iter()
            .find(|(_, rect)| rect.contains(position))
            .map(|(control, rect)| RailControlArm {
                control: control.clone(),
                rect: *rect,
                geometry_generation: self.geometry.rail_generation,
                session_epoch: self.session_epoch,
            });
    }

    pub(super) fn handle_rail_control_release(&mut self, position: Position) -> Option<InputEvent> {
        let arm = self.rail_control_arm.take()?;
        if !self.rail_frame_valid
            || !self.ignore_rail_press(position)
            || self.card_slot_occupied()
            || self.overlays.queue_focused()
            || arm.geometry_generation != self.geometry.rail_generation
            || arm.session_epoch != self.session_epoch
            || !arm.rect.contains(position)
            || !self.geometry.rail_controls.iter().any(|(control, rect)| {
                *control == arm.control && *rect == arm.rect && rect.contains(position)
            })
        {
            return None;
        }
        self.activate_rail_control(arm.control)
    }

    pub(super) fn activate_rail_control(&mut self, control: RailControl) -> Option<InputEvent> {
        let kind = match control {
            RailControl::OpenChanges => {
                self.cancel_esc_arm();
                return Some(InputEvent::OpenChanges);
            }
            RailControl::OpenSubagent(canonical_path) => {
                self.cancel_esc_arm();
                self.subagent_open_from_list = false;
                self.subagent_open_request = Some(canonical_path);
                self.dirty = true;
                return None;
            }
            RailControl::ToggleGroup(k) | RailControl::ToggleFilter(k) => k,
        };
        let plan = self.plan_rail_at(self.geometry.rail_area.height);
        let group = plan.activity_groups().find(|group| group.kind == kind)?;
        let active = group.total.is_none() || group.active_count > 0;
        self.invalidate_rail_frame();
        let state = match kind {
            RailGroupKind::Subagents => &mut self.rail_subagent_group,
            RailGroupKind::BackgroundTasks => &mut self.rail_task_group,
        };
        match control {
            RailControl::ToggleGroup(_) => state.toggle_expanded(active),
            RailControl::ToggleFilter(_) => {
                state.toggle_filter(active);
                if kind == RailGroupKind::BackgroundTasks && state.filter == RailFilter::All {
                    self.rail_task_refresh_requested = true;
                }
            }
            RailControl::OpenChanges | RailControl::OpenSubagent(_) => unreachable!(),
        }
        self.dirty = true;
        None
    }

    pub(super) fn scroll_activity_group_at(&mut self, position: Position, delta: i32) -> bool {
        if !self.rail_frame_valid
            || !self.ignore_rail_press(position)
            || self.card_slot_occupied()
            || self.overlays.queue_focused()
        {
            return false;
        }
        let Some((kind, rect)) = self
            .geometry
            .rail_lists
            .iter()
            .find(|(_, rect)| rect.contains(position))
            .copied()
        else {
            return false;
        };
        let plan = self.plan_rail_at(self.geometry.rail_area.height);
        let Some(group) = plan.activity_groups().find(|group| group.kind == kind) else {
            return false;
        };
        let state = match kind {
            RailGroupKind::Subagents => &mut self.rail_subagent_group,
            RailGroupKind::BackgroundTasks => &mut self.rail_task_group,
        };
        let before = state.scroll;
        state.scroll_by(delta, group.rows.len(), rect.height as usize);
        if state.scroll != before {
            self.dirty = true;
        }
        true
    }
}

#[derive(Default)]
pub(super) struct RailActivityPaint {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) controls: Vec<(RailControl, Rect)>,
    pub(super) lists: Vec<(RailGroupKind, Rect)>,
    pub(super) running_cells: Vec<Position>,
    pub(super) has_elapsed_rows: bool,
}

/// Translate content-relative planned geometry into the final rail content area.
pub(super) fn placed(rect: Rect, area: Rect) -> Rect {
    if rect.width == 0 || rect.height == 0 {
        return Rect::default();
    }
    Rect::new(
        area.x.saturating_add(rect.x),
        area.y.saturating_add(rect.y),
        rect.width,
        rect.height,
    )
    .intersection(area)
}

pub(super) fn paint_activity_group(
    plan: &RailActivityGroupPlan,
    area: Rect,
    tick: u64,
    now_ms: i64,
    theme: ThemePreference,
) -> RailActivityPaint {
    let mut paint = RailActivityPaint::default();
    let title = placed(plan.title, area);
    if title.width == 0 || title.height == 0 {
        return paint;
    }
    let width = title.width as usize;
    let label = match plan.kind {
        RailGroupKind::Subagents => "Subagents",
        RailGroupKind::BackgroundTasks => "Background Tasks",
    };
    let mut count = plan.total.map(|n| format!(" {n}")).unwrap_or_default();
    let mut tail = if plan.expanded { "▾" } else { "▸" }.to_owned();
    if plan.kind == RailGroupKind::Subagents && plan.total.is_some() {
        let summary = match (plan.approval_count, plan.running_count, plan.active_count) {
            (1, _, _) => format!("1 approval {tail}"),
            (n, _, _) if n > 1 => format!("{n} approvals {tail}"),
            (_, n, _) if n > 0 => format!("{n} running {tail}"),
            (_, _, n) if n > 0 => format!("{n} starting {tail}"),
            _ => tail.clone(),
        };
        if label.width() + count.width() + 1 + summary.width() <= width {
            tail = summary;
        } else if count.width() + 2 > width {
            count.clear();
        }
    }
    let name = truncate_ellipsis(
        label,
        width.saturating_sub(UnicodeWidthStr::width(count.as_str()) + 2),
    );
    let used = UnicodeWidthStr::width(name.as_str()) + UnicodeWidthStr::width(count.as_str());
    let colors = palette(theme);
    let fg = colors.fg;
    paint.lines.push(Line::from(vec![
        Span::styled(name, Style::default().fg(rgb(fg))),
        Span::styled(count, Style::default().fg(rgb(colors.muted))),
        Span::raw(" ".repeat(width.saturating_sub(used + tail.width()))),
        Span::styled(tail, Style::default().fg(rgb(colors.muted))),
    ]));
    paint
        .controls
        .push((RailControl::ToggleGroup(plan.kind), title));
    let status_area = placed(plan.status_area, area);
    if let Some(status) = plan.status.filter(|_| status_area.height > 0) {
        paint.lines.push(Line::from(Span::styled(
            status,
            Style::default().fg(rgb(colors.muted)),
        )));
    }
    let list = placed(plan.list, area);
    if list.width > 0 && list.height > 0 {
        paint.lists.push((plan.kind, list));
        for (offset, index) in plan.visible.clone().take(list.height as usize).enumerate() {
            let Some(row) = plan.rows.get(index) else {
                paint.lines.push(Line::from(Span::styled(
                    match plan.kind {
                        RailGroupKind::Subagents => "No active subagents",
                        RailGroupKind::BackgroundTasks => "No active tasks",
                    },
                    Style::default().fg(rgb(colors.muted)),
                )));
                continue;
            };
            let (icon, color) = match row.state {
                RailItemState::Pending => ("◌", colors.muted),
                RailItemState::Running | RailItemState::Draining => {
                    const FRAMES: [&str; 12] =
                        ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", "⠋", "⠙"];
                    paint
                        .running_cells
                        .push(Position::new(list.x, list.y + offset as u16));
                    (FRAMES[tick as usize % FRAMES.len()], colors.running)
                }
                RailItemState::WaitingApproval => ("◆", colors.writing),
                RailItemState::Completed => ("✓", colors.accent_success),
                RailItemState::Errored => ("!", colors.accent_error),
                RailItemState::Interrupted if plan.kind == RailGroupKind::Subagents => {
                    ("■", colors.muted)
                }
                RailItemState::Interrupted => ("∥", colors.muted),
                RailItemState::Shutdown if plan.kind == RailGroupKind::Subagents => {
                    ("○", colors.muted)
                }
                RailItemState::Shutdown => ("×", colors.muted),
                RailItemState::Unknown => ("?", colors.muted),
            };
            let elapsed = row
                .started_at_ms
                .filter(|_| row.is_active())
                .map(|started| format_compact_elapsed(started, now_ms));
            paint.has_elapsed_rows |= elapsed.is_some();
            if plan.kind == RailGroupKind::Subagents {
                paint
                    .lines
                    .push(subagent_line(row, width, icon, elapsed.as_deref(), theme));
                paint.controls.push((
                    RailControl::OpenSubagent(row.key.clone()),
                    Rect::new(list.x, list.y + offset as u16, list.width, 1),
                ));
                continue;
            }
            let elapsed_suffix = elapsed.map(|text| format!(" {text}"));
            let disambiguator_suffix = row.disambiguator.as_deref().map(|d| format!(" ({d})"));
            let body_width = width.saturating_sub(2);
            let e_cols = elapsed_suffix.as_deref().map_or(0, UnicodeWidthStr::width);
            let e_str = if e_cols < body_width {
                elapsed_suffix.unwrap_or_default()
            } else {
                String::new()
            };
            let e_used = UnicodeWidthStr::width(e_str.as_str());
            let d_str = match disambiguator_suffix {
                Some(d) if body_width > e_used + UnicodeWidthStr::width(d.as_str()) + 1 => d,
                _ => String::new(),
            };
            let d_used = UnicodeWidthStr::width(d_str.as_str());
            let label_budget = body_width.saturating_sub(e_used + d_used);
            let label = truncate_ellipsis(&row.label, label_budget);
            let mut spans = vec![
                Span::styled(icon, Style::default().fg(rgb(color))),
                Span::styled(format!(" {label}"), Style::default().fg(rgb(fg))),
            ];
            if !d_str.is_empty() {
                spans.push(Span::styled(d_str, Style::default().fg(rgb(colors.muted))));
            }
            if !e_str.is_empty() {
                spans.push(Span::styled(e_str, Style::default().fg(rgb(colors.muted))));
            }
            paint.lines.push(Line::from(spans));
        }
    }
    let link = placed(plan.link, area);
    if link.width > 0 && link.height > 0 {
        let label = if plan.filter == RailFilter::All {
            "See less"
        } else {
            "See all"
        };
        paint.lines.push(Line::from(Span::styled(
            label,
            Style::default().fg(rgb(colors.muted)),
        )));
        paint.controls.push((
            RailControl::ToggleFilter(plan.kind),
            Rect::new(
                link.x,
                link.y,
                label.len().min(link.width as usize) as u16,
                1,
            ),
        ));
    }
    paint
}

fn subagent_line(
    row: &RailActivityRow,
    width: usize,
    icon: &str,
    mut elapsed: Option<&str>,
    theme: ThemePreference,
) -> Line<'static> {
    let c = theme.colors();
    let (icon_fg, name_fg, mut status, status_fg) = match row.state {
        RailItemState::WaitingApproval => {
            let (marker, word) = match theme {
                ThemePreference::Oscura => ((0xFF, 0xDA, 0x45), (0xFF, 0xDA, 0x45)),
                ThemePreference::Paper => ((0xB5, 0x8A, 0x00), (0x80, 0x63, 0x00)),
                _ => (c.writing, c.writing),
            };
            (marker, c.fg, Some("approval"), word)
        }
        RailItemState::Errored => (
            c.accent_error,
            c.accent_error,
            Some("failed"),
            c.accent_error,
        ),
        RailItemState::Interrupted => (c.muted, c.muted, Some("interrupted"), c.muted),
        RailItemState::Shutdown => (c.muted, c.muted, Some("closed"), c.muted),
        RailItemState::Completed => (c.accent_success, c.muted, None, c.muted),
        RailItemState::Running | RailItemState::Draining => (c.running, c.fg, None, c.muted),
        RailItemState::Pending | RailItemState::Unknown => (c.muted, c.fg, None, c.muted),
    };
    let styled = |text: String, color| Span::styled(text, Style::default().fg(rgb(color)));
    let mut spans = vec![styled(icon.to_owned(), icon_fg)];
    let body = width.saturating_sub(icon.width() + 1);
    if body == 0 {
        return Line::from(spans);
    }

    // Keep the first visible grapheme and the disambiguator ahead of optional fields.
    let first = row
        .label
        .grapheme_indices(true)
        .find(|(_, grapheme)| grapheme.width() > 0)
        .map_or(row.label.as_str(), |(start, grapheme)| {
            &row.label[..start + grapheme.len()]
        });
    let mut suffix = row
        .disambiguator
        .as_ref()
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    let min_identity = first.width() + suffix.width();
    let field_width = |field: Option<&str>| field.map_or(0, |s| 1 + s.width());
    if min_identity + field_width(status) + field_width(elapsed) > body {
        elapsed = None;
    }
    if min_identity + field_width(status) > body {
        status = None;
    }
    if min_identity > body {
        suffix.clear();
    }
    let right = field_width(status) + field_width(elapsed);
    let budget = body - suffix.width() - right;
    let label = if budget == first.width() {
        first.to_owned()
    } else {
        truncate_ellipsis(&row.label, budget)
    };
    let padding = body - label.width() - suffix.width() - right;
    spans.push(styled(format!(" {label}"), name_fg));
    if !suffix.is_empty() {
        spans.push(styled(suffix, c.muted));
    }
    // The clock measures the running segment, not time waiting for approval.
    // Keep it beside the identity whenever a separate status occupies the right edge.
    if let Some(time) = elapsed {
        if status.is_none() {
            spans.push(Span::raw(" ".repeat(padding)));
        }
        spans.push(styled(format!(" {time}"), c.muted));
    }
    if let Some(word) = status {
        spans.push(Span::raw(" ".repeat(padding)));
        spans.push(styled(format!(" {word}"), status_fg));
    }
    Line::from(spans)
}
