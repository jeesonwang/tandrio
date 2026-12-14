use super::*;
use crate::tui::rail::activity::{
    format_compact_elapsed, RailFilter, RailGroupKind, RailItemState,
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
        let active = group.total.is_none() || group.rows.iter().any(|row| row.is_active());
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
    let count = plan.total.map(|n| format!(" {n}")).unwrap_or_default();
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
        Span::raw(" ".repeat(width.saturating_sub(used + 1))),
        Span::styled(
            if plan.expanded { "▾" } else { "▸" },
            Style::default().fg(rgb(colors.muted)),
        ),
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
                RailItemState::Interrupted => ("∥", colors.muted),
                RailItemState::Shutdown => ("×", colors.muted),
                RailItemState::Unknown => ("?", colors.muted),
            };
            let elapsed_suffix = if row.is_active() {
                row.started_at_ms
                    .map(|started| format!(" {}", format_compact_elapsed(started, now_ms)))
            } else {
                None
            };
            if elapsed_suffix.is_some() {
                paint.has_elapsed_rows = true;
            }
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
            if plan.kind == RailGroupKind::Subagents {
                paint.controls.push((
                    RailControl::OpenSubagent(row.key.clone()),
                    Rect::new(list.x, list.y + offset as u16, list.width, 1),
                ));
            }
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
