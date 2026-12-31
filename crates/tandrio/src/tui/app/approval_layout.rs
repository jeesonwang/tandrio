//! Resolve the approval against the final stack width. Only a successful
//! frame commit publishes these lines to mouse selection.
use super::*;
use crate::tui::card::{PermissionMetrics, PermissionOptionRenderRow};
use crate::tui::text_selection::{SelectableLine, SelectionJoiner};
use permission_overlay::{
    approval_content, may_omit_scope, ApprovalContent, ApprovalPart, ApprovalRow,
};

pub(super) struct ApprovalLayout {
    pub(super) layout: CardLayout,
    pub(super) title: String,
    pub(super) tool_line: Option<String>,
    pub(super) body: ApprovalContent,
    pub(super) selectable: Vec<Option<SelectableLine>>,
    details: bool,
    // A folded first screen reserves space for the grant. Later pages use
    // the complete collapsed text, without enabling classifier details.
    hidden_command_rows: usize,
    first_command_rows: Option<usize>,
}

fn metrics(header_rows: u16, body: &ApprovalContent) -> PermissionMetrics {
    // A removed grant must never let borders reclaim a previously
    // visible portion of its operation.
    let mut min_body_rows = if body.scope_omitted
        && body.action.len() > 1
        && body
            .rows
            .first()
            .is_some_and(|r| matches!(r.part, ApprovalPart::Command | ApprovalPart::Path))
    {
        u16::try_from(body.action.len()).unwrap_or(u16::MAX)
    } else {
        u16::from(!body.rows.is_empty())
    };
    for part in [
        ApprovalPart::Reason,
        ApprovalPart::Scope,
        ApprovalPart::Source,
    ] {
        min_body_rows =
            min_body_rows.saturating_add(u16::from(body.rows.iter().any(|row| row.part == part)));
    }
    PermissionMetrics {
        header_rows,
        body_lines: body.rows.len(),
        min_body_rows,
    }
}

impl ApprovalLayout {
    fn body_len(&self) -> usize {
        self.body.rows.len() + self.hidden_command_rows
    }

    pub(super) fn pageable(&self) -> bool {
        // Plain asks fold before layout. Their first PgDn opens the full command,
        // so count those rows for the hint without changing the scroll step.
        self.body_len().max(self.body.plain_command_rows) > self.layout.visible_body.len()
    }

    pub(super) fn has_details(&self) -> bool {
        self.details
    }

    pub(super) fn reflow(&mut self, area: Rect, view: &TuiView) {
        if let Some(state) = &view.permission {
            let owners =
                state.footer_row_owners(view.theme, permission_content_width(area.width as usize));
            self.layout = layout_permission_card(
                area,
                self.metrics(),
                &owners,
                state.body_scroll,
                if state.guidance_active {
                    1
                } else {
                    state.selected
                },
                !state.guidance_active,
            );
        }
    }
    pub(super) fn metrics(&self) -> PermissionMetrics {
        metrics(if self.tool_line.is_some() { 2 } else { 1 }, &self.body)
    }

    pub(super) fn finish_selection(&mut self, footer: &[PermissionOptionRenderRow]) {
        let layout = &self.layout;
        let area = layout.outer;
        let mut lines = vec![None; area.height as usize];
        let mut insert =
            |rect: Rect, i: usize, text: String, joiner: SelectionJoiner, prefix: usize| {
                if i >= rect.height as usize {
                    return;
                }
                let index = usize::from(rect.y - area.y) + i;
                lines[index] = Some(SelectableLine {
                    text,
                    display_start: usize::from(rect.x - area.x) + prefix,
                    joiner,
                });
            };
        insert(
            layout.header,
            0,
            self.title.clone(),
            SelectionJoiner::Newline,
            0,
        );
        if let Some(tool) = &self.tool_line {
            insert(layout.header, 1, tool.clone(), SelectionJoiner::Newline, 0);
        }
        for (i, row) in self.body.rows[layout.visible_body.clone()]
            .iter()
            .enumerate()
        {
            let (text, prefix) = selectable_text(row);
            insert(layout.body, i, text, row.joiner, prefix);
        }
        for (i, index) in layout.visible_footer.clone().enumerate() {
            insert(
                layout.footer,
                i,
                footer[index].text.trim_end().into(),
                SelectionJoiner::Newline,
                0,
            );
        }
        self.selectable = lines;
    }
}

fn selectable_text(row: &ApprovalRow) -> (String, usize) {
    let prefix = row
        .omit
        .first()
        .filter(|range| range.start == 0)
        .map_or(0, |range| range.end);
    let end = row
        .source
        .as_ref()
        .map_or(row.text.len(), |range| prefix + range.len());
    (row.text[prefix..end].to_owned(), row.text[..prefix].width())
}

impl TuiView {
    fn approval_header_rows(&self, state: &PermissionCardState) -> u16 {
        // Cross-session requests still use the established navigation row.
        if state.uses_approval_layout()
            && !state.plain_ask
            && self.height >= 7
            && self.width >= 20
            && state.approval_source().is_none()
            && self.active_subagent_view().is_none()
            && state.pending_count == 0
        {
            1
        } else {
            2
        }
    }

    pub(super) fn measure_approval(&self, width: usize) -> PermissionMetrics {
        let Some(state) = &self.permission else {
            return PermissionMetrics::default();
        };
        metrics(
            self.approval_header_rows(state),
            &approval_content(self.theme, state, width, true),
        )
    }

    pub(super) fn plan_approval(&self, area: Rect) -> Option<ApprovalLayout> {
        let state = self.permission.as_ref()?;
        let width = permission_content_width(area.width as usize);
        let header = self.approval_header_rows(state);
        let owners = state.footer_row_owners(self.theme, width);
        let arrange = |body: &ApprovalContent| {
            layout_permission_card(
                area,
                metrics(header, body),
                &owners,
                state.body_scroll,
                if state.guidance_active {
                    1
                } else {
                    state.selected
                },
                !state.guidance_active,
            )
        };
        let mut body = approval_content(self.theme, state, width, true);
        // Capture optional content before compacting the first page.
        let details = permission_overlay::has_approval_details(state, &body);
        let trial = arrange(&body);
        let mut hidden_command_rows = 0;
        let mut first_command_rows = None;
        let tool_line = (header == 2).then(|| self.approval_tool_line(state, width));
        let tool = crate::tui::tool_label(&state.tool_name);
        let mut title = self.approval_heading(&trial, None);
        if state.uses_approval_layout() {
            // Always judge the first screen with the grant still in place.
            if trial.header.height == header
                && tool_line.as_ref().is_none_or(|line| line.starts_with(tool))
                && may_omit_scope(state, &body, 0..trial.visible_body.len(), width)
            {
                body.rows.drain(body.scope.clone());
                body.scope = 0..0;
                body.scope_omitted = true;
            }
            if header == 1 {
                title = [
                    format!("{tool} · Permission required"),
                    format!("{tool} · Permission"),
                ]
                .into_iter()
                .find(|s| s.width() <= width)
                .unwrap_or_else(|| truncate_cols(tool, width));
                if !state.expanded
                    && usize::from(area.height)
                        < 1 + owners.len() + usize::from(metrics(header, &body).min_body_rows)
                {
                    if let Some(i) = body
                        .rows
                        .iter()
                        .position(|r| r.part == ApprovalPart::Reason)
                    {
                        let text = &body.rows[i].text;
                        let combined = format!("{tool} · {text}");
                        if matches!(
                            text.as_str(),
                            "Untrusted workspace · Once only" | "This action only"
                        ) && combined.width() <= width
                            && body
                                .rows
                                .get(i + 1)
                                .is_none_or(|r| r.part != ApprovalPart::Reason)
                        {
                            title = combined;
                            body.rows.remove(i);
                            if !body.scope.is_empty() {
                                body.scope.start -= 1;
                                body.scope.end -= 1;
                            }
                        }
                    }
                }
            }
            if !state.expanded {
                let layout = arrange(&body);
                let visible = layout.visible_body.len();
                let required = usize::from(metrics(header, &body).min_body_rows);
                if state.command.is_some() && !body.scope_omitted && required > 1 {
                    let keep = visible.saturating_sub(required - 1).max(1);
                    if body.action.len() > keep {
                        first_command_rows = Some(keep);
                        if state.body_scroll == 0 {
                            hidden_command_rows = body.action.len() - keep;
                            body.fold_command(keep);
                        }
                    }
                }
                if body.rows.len() > visible {
                    body.rows.retain(|r| r.part != ApprovalPart::Summary);
                }
            }
        }
        let layout = arrange(&body);
        Some(ApprovalLayout {
            layout,
            title,
            tool_line,
            body,
            selectable: Vec::new(),
            details,
            hidden_command_rows,
            first_command_rows,
        })
    }

    pub(crate) fn painted_approval_lines(&self) -> Option<(Rect, Vec<Option<SelectableLine>>)> {
        let painted = self.approval_layout.as_ref()?;
        Some((painted.layout.outer, painted.selectable.clone()))
    }

    pub(crate) fn painted_approval_body_len(&self) -> Option<usize> {
        let plan = self.approval_layout.as_ref()?;
        Some(plan.body_len())
    }

    pub(crate) fn approval_scroll_step(&self, delta: i32) -> i32 {
        let Some(plan) = self.approval_layout.as_ref() else {
            return delta;
        };
        let mut step = delta;
        if let Some(first) = plan.first_command_rows {
            let start = plan.layout.visible_body.start;
            // Do not skip the lines displaced by the grant in either direction.
            if start == 0 && delta > 0 {
                step = delta.min(first as i32);
            } else if delta < 0 && start > first && start <= delta.unsigned_abs() as usize {
                step = -((start - first) as i32);
            }
        }
        step
    }
}
