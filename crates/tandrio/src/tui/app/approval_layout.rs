//! Resolve the approval against the final stack width. Only a successful
//! frame commit publishes these lines to mouse selection.
use super::permission_navigation::{reserve_header, HeaderBudget};
use super::*;
use crate::tui::card::{PermissionMetrics, PermissionOptionRenderRow};
use crate::tui::text_selection::{SelectableLine, SelectionJoiner};
use permission_overlay::{
    anchor_row, approval_content, command_page, command_rows, may_omit_scope, ApprovalAnchor,
    ApprovalContent, ApprovalPart, CommandPage, CommandViewport, PLAIN_COMMAND_LIMIT,
};
use std::ops::Range;

pub(super) struct ApprovalLayout {
    pub(super) layout: CardLayout,
    pub(super) title: String,
    pub(super) page_label: String,
    pub(super) tool_line: Option<String>,
    pub(super) body: ApprovalContent,
    pub(super) selectable: Vec<Option<SelectableLine>>,
    details: bool,
    pub(super) budget: HeaderBudget,
    pub(super) command_page: Option<CommandPage>,
    pub(super) reading_anchor: Option<ApprovalAnchor>,
    pub(super) omissions: Vec<Vec<Range<usize>>>,
    measured: PermissionMetrics,
    body_len: usize,
    pub(super) body_available: bool,
    command: Option<CommandViewport>,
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
        ApprovalPart::Requester,
        ApprovalPart::Reason,
        ApprovalPart::Scope,
        ApprovalPart::Source,
    ] {
        min_body_rows =
            min_body_rows.saturating_add(u16::from(body.rows.iter().any(|row| row.part == part)));
    }
    PermissionMetrics {
        header_rows,
        body_lines: if body.truncated && body.plain_command_rows > 0 {
            body.rows.len() - body.action.len() + PLAIN_COMMAND_LIMIT
        } else {
            body.rows.len()
        },
        min_body_rows,
    }
}

impl ApprovalLayout {
    pub(super) fn pageable(&self) -> bool {
        self.command_page.is_some() || self.body_len > self.layout.visible_body.len()
    }

    pub(super) fn has_details(&self) -> bool {
        self.details
    }

    pub(super) fn metrics(&self) -> PermissionMetrics {
        self.measured
    }

    /// Mouse-down freezes the old rows before selecting the clicked option.
    /// Refresh only equal-width radio marks, then verify the entire copy map.
    pub(super) fn sync_selection_lines(&self, frozen: &mut [Option<SelectableLine>]) -> bool {
        let footer = self.layout.footer;
        for y in footer.y..footer.bottom() {
            let i = usize::from(y - self.layout.outer.y);
            let (Some(Some(old)), Some(Some(new))) = (frozen.get_mut(i), self.selectable.get(i))
            else {
                continue;
            };
            for (from, to) in [("(○) ", "(●) "), ("(●) ", "(○) ")] {
                if old.text.starts_with(from) && new.text.starts_with(to) {
                    old.text.replace_range(..from.len(), to);
                }
            }
        }
        frozen == self.selectable
    }

    pub(super) fn finish_selection(
        &mut self,
        footer: &[PermissionOptionRenderRow],
        painted_title: &str,
    ) {
        let layout = &self.layout;
        let area = layout.outer;
        let mut lines = vec![None; area.height as usize];
        let mut omissions = vec![Vec::new(); lines.len()];
        let mut insert = |rect: Rect,
                          i: usize,
                          text: String,
                          joiner: SelectionJoiner,
                          omit: Vec<Range<usize>>| {
            if i >= rect.height as usize {
                return;
            }
            let index = usize::from(rect.y - area.y) + i;
            omissions[index] = omit;
            lines[index] = Some(SelectableLine {
                text,
                display_start: usize::from(rect.x - area.x),
                joiner,
            });
        };
        let mut omit = Vec::new();
        if self.title.len() < painted_title.len() {
            omit.push(self.title.len()..painted_title.len());
        }
        insert(
            layout.header,
            0,
            painted_title.into(),
            SelectionJoiner::Newline,
            omit,
        );
        if let Some(tool) = &self.tool_line {
            insert(
                layout.header,
                1,
                tool.clone(),
                SelectionJoiner::Newline,
                Vec::new(),
            );
        }
        for (i, row) in self.body.rows[layout.visible_body.clone()]
            .iter()
            .enumerate()
        {
            insert(
                layout.body,
                i,
                row.text.clone(),
                row.joiner,
                row.omit.clone(),
            );
        }
        for (i, index) in layout.visible_footer.clone().enumerate() {
            let row = &footer[index];
            let text = row.line.to_string();
            let mut omit = Vec::new();
            let end = row.text.trim_end().len();
            if end < text.len() {
                omit.push(end..text.len());
            }
            insert(layout.footer, i, text, SelectionJoiner::Newline, omit);
        }
        self.selectable = lines;
        self.omissions = omissions;
    }
}

struct Heading {
    subject: String,
    separate: Option<String>,
    budget: HeaderBudget,
    header: u16,
    local: bool,
}

impl TuiView {
    fn approval_subject(&self, state: &PermissionCardState, width: usize) -> Heading {
        let target = self.approval_target();
        let budget = |s: &str| reserve_header(s, width, target.as_ref(), state.pending_count);
        if !state.uses_approval_layout() || state.plain_ask || self.height < 7 || self.width < 20 {
            let mut subject = crate::tui::card::permission_title((width + 4) as u16);
            let mut reserved = budget(subject);
            if reserved.footer_nav || (state.pending_count > 0 && reserved.count.is_empty()) {
                subject = "Permission";
                reserved = budget(subject);
            }
            return Heading {
                budget: reserved,
                subject: subject.to_owned(),
                separate: state
                    .approval_source()
                    .filter(|name| name.width() > width)
                    .map(str::to_owned),
                header: 2,
                local: false,
            };
        }
        let tool = crate::tui::tool_label(&state.tool_name);
        let source = state
            .approval_source()
            .or_else(|| self.active_subagent_view().map(|_| "/root"));
        let mut subject = tool.to_owned();
        let mut separate = None;
        if let Some(who) = source {
            let full = format!("{tool} · {who}");
            let trial = budget(&full);
            if full.width() <= width
                && !trial.footer_nav
                && (state.pending_count == 0 || !trial.count.is_empty())
            {
                subject = full;
            } else {
                separate = Some(who.to_owned());
                if who.width() > width {
                    let tagged = format!("{tool} · {}", crate::tui::card::requester_tag(who));
                    let trial = budget(&tagged);
                    if tagged.width() <= width
                        && !trial.footer_nav
                        && (state.pending_count == 0 || !trial.count.is_empty())
                    {
                        subject = tagged;
                    }
                }
            }
        }
        Heading {
            budget: budget(&subject),
            subject,
            separate,
            header: 1,
            local: source.is_none(),
        }
    }

    fn approval_trial(
        &self,
        state: &PermissionCardState,
        width: usize,
    ) -> (Heading, ApprovalContent) {
        let heading = self.approval_subject(state, width);
        let mut body = approval_content(self.theme, state, width, true);
        if let Some(who) = &heading.separate {
            let tag_in_body = heading.header == 1
                && who.width() > width
                && heading.subject == crate::tui::tool_label(&state.tool_name);
            // For MCP the action range points to the first value only.
            // Keep the complete tool-specific argument block together.
            let insert_at = if state.uses_approval_layout() {
                body.action.end
            } else {
                body.rows.len()
            };
            body.append_requester(who, width, self.theme, tag_in_body, insert_at);
        }
        (heading, body)
    }

    pub(super) fn measure_approval(&self, width: usize) -> PermissionMetrics {
        let Some(state) = &self.permission else {
            return PermissionMetrics::default();
        };
        let (heading, body) = self.approval_trial(state, width);
        metrics(heading.header, &body)
    }

    pub(super) fn plan_approval(&self, area: Rect) -> Option<ApprovalLayout> {
        let state = self.permission.as_ref()?;
        let width = permission_content_width(area.width as usize);
        let (
            Heading {
                subject: mut title,
                mut budget,
                header,
                local,
                ..
            },
            mut body,
        ) = self.approval_trial(state, width);
        let owners = state.footer_row_owners(self.theme, width);
        let arrange = |body: &ApprovalContent, first| {
            layout_permission_card(
                area,
                metrics(header, body),
                &owners,
                first,
                if state.guidance_active {
                    1
                } else {
                    state.selected
                },
                !state.guidance_active,
            )
        };
        let details = permission_overlay::has_approval_details(state, &body);
        let trial = arrange(&body, 0);
        let tool_line = (header == 2).then(|| self.approval_tool_line(state, width));
        let mut remaining = budget.remaining;
        let mut moved = false;
        if state.uses_approval_layout() {
            // Always judge the first screen with the grant still in place.
            if trial.header.height == header
                && may_omit_scope(state, &body, trial.visible_body.clone(), width)
            {
                body.rows.drain(body.scope.clone());
                body.scope = 0..0;
                body.scope_omitted = true;
            }
            if header == 1
                && !state.expanded
                && usize::from(area.height)
                    < 1 + owners.len() + usize::from(metrics(header, &body).min_body_rows)
            {
                if let Some(extra) = body.take_short_notice(remaining) {
                    moved = true;
                    remaining -= extra.width();
                    title.push_str(&extra);
                }
            }
            if !state.expanded
                && metrics(header, &body).body_lines > arrange(&body, 0).visible_body.len()
            {
                body.rows.retain(|r| r.part != ApprovalPart::Summary);
            }
        }
        let measured = metrics(header, &body);
        let visible = arrange(&body, 0).visible_body.len();
        let mut command = None;
        if let Some(cmd) = state.command.as_deref().filter(|_| {
            state.uses_approval_layout()
                && !state.expanded
                && visible > 0
                && !body.scope_omitted
                && self.width >= 20
                && self.height >= 7
        }) {
            let reserved = usize::from(measured.min_body_rows.saturating_sub(1));
            let mut height = visible.saturating_sub(reserved).max(1);
            if body.truncated {
                height = height.min(PLAIN_COMMAND_LIMIT);
            }
            if body.action.len() > height {
                let cmd = crate::tui::transcript::sanitize_user_visible(cmd);
                let rows = command_rows(
                    self.theme,
                    &cmd,
                    width,
                    height,
                    body.command_indent.as_deref().unwrap_or_default(),
                );
                body.replace_command(rows);
                command = Some(CommandViewport {
                    height,
                    lines: body.action.len(),
                    viewport: visible,
                });
            }
        }
        let body_len = body.rows.len();
        let first = state
            .body_anchor
            .and_then(|a| anchor_row(&body.rows, a))
            .unwrap_or(state.body_scroll);
        let mut layout = arrange(&body, first);
        let page = command.as_ref().and_then(|c| {
            let tail = first >= c.lines && body_len > c.lines;
            let start = if tail {
                first.min(body_len.saturating_sub(visible).max(c.lines))
            } else {
                first.min(c.lines - 1)
            };
            let page = if tail {
                None
            } else {
                command_page(c.lines, c.height, start)
            };
            if let Some(p) = page.as_ref().filter(|p| p.more) {
                let row = &mut body.rows[p.visible.end - 1];
                if row.text.width() + 2 <= width {
                    // Keep an empty logical line empty for newline joining.
                    if !row.text.is_empty() {
                        let end = row.text.len();
                        row.text.push_str(" …");
                        row.omit.push(end..row.text.len());
                    }
                    row.line.push_span(Span::styled(
                        " …",
                        Style::default().fg(rgb(self.theme.colors().dim)),
                    ));
                }
                body.fold_command(p.visible.end);
            }
            layout.visible_body = start..(start + visible).min(body.rows.len());
            layout.body.height = layout.visible_body.len() as u16;
            page
        });
        // A wider viewport may show earlier bytes above the reading position.
        // Keep the original byte while visible. A removed segment (e.g. a diff
        // now shown in the transcript) must not leave a stale anchor behind.
        let shown = &body.rows[layout.visible_body.clone()];
        let reading_anchor = state
            .body_anchor
            .filter(|anchor| anchor_row(shown, *anchor).is_some())
            .or_else(|| {
                let row = shown.first()?;
                Some(ApprovalAnchor {
                    part: row.part,
                    byte: row.source.as_ref()?.start,
                })
            });
        let number = page
            .as_ref()
            .map(|p| format!("{}/{}", p.index, p.total))
            .filter(|s| s.width() < remaining);
        if let Some(number) = &number {
            remaining -= number.width() + 1;
        }
        budget.remaining = remaining;
        budget.upgrade(state.pending_count);
        remaining = budget.remaining;
        if local && !moved {
            if let Some(extra) = [" · Permission required", " · Permission"]
                .into_iter()
                .find(|s| s.width() <= remaining)
            {
                remaining -= extra.width();
                title.push_str(extra);
            }
        }
        let page_label = number
            .map(|number| format!("{}{number}", " ".repeat(remaining + 1)))
            .unwrap_or_default();
        Some(ApprovalLayout {
            layout,
            title,
            page_label,
            tool_line,
            body,
            selectable: Vec::new(),
            omissions: Vec::new(),
            details,
            budget,
            command_page: page,
            reading_anchor,
            measured,
            body_len,
            body_available: false,
            command,
        })
    }

    pub(crate) fn painted_approval_lines(&self) -> Option<(Rect, Vec<Option<SelectableLine>>)> {
        let painted = self.approval_layout.as_ref()?;
        Some((painted.layout.outer, painted.selectable.clone()))
    }

    // Cell selection skips zero-width graphemes, and a leading combining
    // mark can be grouped with the omitted prompt. Restore only the bytes
    // between the prompt and the first visible command cell.
    pub(crate) fn command_zero_width_prefix(&self, row: usize, start: usize) -> Option<&str> {
        let plan = self.approval_layout.as_ref()?;
        let body = plan.layout.body;
        let offset = row.checked_sub(usize::from(body.y - plan.layout.outer.y))?;
        let index = plan.layout.visible_body.clone().nth(offset)?;
        let line = plan.body.rows.get(index)?;
        if line.part != ApprovalPart::Command {
            return None;
        }
        let prompt_end = line
            .omit
            .first()
            .filter(|r| r.start == 0)
            .map_or(0, |r| r.end);
        let mut prefix = line.text.get(prompt_end..start)?;
        if index == 0 && plan.body.command_indent.is_some() {
            // The marker owns its own cell. Combining characters following
            // it still belong to the word when the marker was not selected.
            let mut chars = prefix.chars();
            chars.next()?;
            prefix = chars.as_str();
        }
        (prefix.width() == 0).then_some(prefix)
    }

    pub(crate) fn painted_command_indent(&self) -> Option<(usize, &str)> {
        let plan = self.approval_layout.as_ref()?;
        if !plan.layout.visible_body.contains(&0) {
            return None;
        }
        let row = usize::from(plan.layout.body.y - plan.layout.outer.y);
        Some((row, plan.body.command_indent.as_deref()?))
    }

    pub(crate) fn painted_approval_omissions(&self) -> Vec<Vec<Range<usize>>> {
        self.approval_layout
            .as_ref()
            .map(|plan| plan.omissions.clone())
            .unwrap_or_default()
    }

    pub(crate) fn painted_approval_body_len(&self) -> Option<usize> {
        let plan = self.approval_layout.as_ref()?;
        plan.body_available.then_some(plan.body_len)
    }

    pub(crate) fn approval_scroll_target(&self, direction: i32, by_page: bool) -> Option<usize> {
        let plan = self.approval_layout.as_ref()?;
        let command = plan.command.as_ref()?;
        Some(command.step(
            self.permission.as_ref()?.body_scroll,
            plan.body_len,
            direction,
            by_page,
        ))
    }
}
