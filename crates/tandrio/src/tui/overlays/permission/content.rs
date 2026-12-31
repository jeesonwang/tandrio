//! Approval text in display order. Byte ranges refer to the visible, sanitized
//! logical segment, never terminal columns or the full request.
use super::*;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalPart {
    Source,
    Command,
    Path,
    Reason,
    Scope,
    Diff,
    Summary,
    Other,
}

pub(crate) struct ApprovalRow {
    pub(crate) line: Line<'static>,
    pub(crate) text: String,
    pub(crate) joiner: SelectionJoiner,
    pub(crate) part: ApprovalPart,
    pub(crate) source: Option<Range<usize>>,
    pub(crate) omit: Vec<Range<usize>>,
}

#[derive(Default)]
pub(crate) struct ApprovalContent {
    pub(crate) rows: Vec<ApprovalRow>,
    pub(crate) action: Range<usize>,
    pub(crate) scope: Range<usize>,
    pub(crate) truncated: bool,
    pub(crate) scope_omitted: bool,
    pub(crate) plain_command_rows: usize,
    pub(crate) expandable: bool,
}

impl ApprovalRow {
    fn new((line, joiner): (Line<'static>, SelectionJoiner), part: ApprovalPart) -> Self {
        Self {
            text: line.to_string(),
            line,
            joiner,
            part,
            source: None,
            omit: Vec::new(),
        }
    }

    // Keep the real spaces for copying. Only the painted path uses markers.
    fn mark_spaces(&mut self) {
        if let Some(span) = self.line.spans.first_mut() {
            let text = span.content.as_ref();
            let leading = text.len() - text.trim_start_matches(' ').len();
            let inner = text.trim_matches(' ');
            let trailing = text.len() - leading - inner.len();
            if leading + trailing > 0 {
                span.content =
                    format!("{}{}{}", "␠".repeat(leading), inner, "␠".repeat(trailing)).into();
            }
        }
    }
}

fn approval_reason(state: &PermissionCardState) -> Option<String> {
    if let Some(reason) = state
        .classifier_reason
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        return Some(review_banner(reason, state.expanded));
    }
    (!state.requirement.allows_reusable()).then(|| "This action only".into())
}

pub(crate) fn may_omit_scope(
    state: &PermissionCardState,
    trial: &ApprovalContent,
    visible: Range<usize>,
    width: usize,
) -> bool {
    if !state.can_allow_session
        || !state.requirement.allows_reusable()
        || state.mcp_display.is_some()
        || state.approval_source().is_some()
        || state.expanded
        || trial.truncated
        || trial.scope.is_empty()
        || trial.action.is_empty()
        || visible.start > trial.action.start
        || visible.end < trial.action.end
        || state.header_tool_line().width() > width
    {
        return false;
    }
    let Some(label) = state
        .grant_label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return false;
    };
    non_mcp_scope_clearly_shown(state, label, trial.truncated, width)
        && match state.tool_name.as_str() {
            "bash" => state.command.as_deref() == Some(label),
            "edit_file" if state.edit_preview => {
                label.split_once(' ') == Some((&state.tool_name, &state.summary))
            }
            _ => false,
        }
}

impl ApprovalContent {
    fn append_text(&mut self, part: ApprovalPart, text: &str, width: usize, color: Color) {
        let mut offset = 0;
        for pair in edit_text_rows(text.into(), width, true, color) {
            let mut row = ApprovalRow::new(pair, part);
            offset += usize::from(row.joiner == SelectionJoiner::Newline);
            row.source = Some(offset..offset + row.text.len());
            offset += row.text.len();
            self.rows.push(row);
        }
    }

    fn path(&mut self, path: &str, width: usize, theme: ThemePreference) {
        let fg = rgb(theme.colors().fg);
        // A synthetic break before the basename must not enter the selection.
        let split = path
            .rfind('/')
            .filter(|&i| path.width() > width && i + 1 < path.len());
        if let Some(i) = split {
            self.append_text(ApprovalPart::Path, &path[..=i], width, fg);
            let start = self.rows.len();
            self.append_text(ApprovalPart::Path, &path[i + 1..], width, fg);
            self.rows[start].joiner = SelectionJoiner::Empty;
            for row in &mut self.rows[start..] {
                if let Some(range) = &mut row.source {
                    range.start += i + 1;
                    range.end += i + 1;
                }
            }
        } else {
            self.append_text(ApprovalPart::Path, path, width, fg);
        }
        for row in &mut self.rows {
            row.mark_spaces();
        }
        if !path.trim().is_empty() {
            self.action = 0..self.rows.len();
        }
        let color = rgb(theme.colors().dim);
        let suffix = "  ·  Not applied";
        if self.rows.len() == 1 && path.width() + suffix.width() <= width {
            let row = &mut self.rows[0];
            row.line
                .push_span(Span::styled(suffix, Style::default().fg(color)));
            row.omit.push(row.text.len()..row.text.len() + suffix.len());
            row.text.push_str(suffix);
        } else {
            self.append_text(ApprovalPart::Other, "Not applied", width, color);
        }
    }

    fn command(&mut self, theme: ThemePreference, command: &str, width: usize) {
        let command = crate::tui::transcript::sanitize_user_visible(command);
        if command.trim().is_empty() {
            return;
        }
        let logical = crate::tui::tool_renderers::command_line(&command);
        let mut offset = 0;
        for wrapped in wrap_spans_with_options(
            &logical.spans,
            WrapOptions {
                width,
                hanging_indent: logical.hanging_indent,
                preserve_whitespace: true,
            },
        ) {
            let spans = wrapped.spans.into_iter().map(|span| {
                Span::styled(
                    span.text,
                    compose_style_with_theme(
                        theme,
                        LineStyle::ToolOutput,
                        &span.style,
                        None,
                        false,
                    ),
                )
            });
            let mut row = ApprovalRow::new(
                (Line::from(spans.collect::<Vec<_>>()), wrapped.joiner),
                ApprovalPart::Command,
            );
            let prefix = match row.joiner {
                SelectionJoiner::Boundary => 2.min(row.text.len()),
                SelectionJoiner::Empty | SelectionJoiner::Space => 2.min(width - 1),
                SelectionJoiner::Newline => {
                    offset += 1;
                    0
                }
            };
            if prefix > 0 {
                row.omit.push(0..prefix);
            }
            row.source = Some(offset..offset + row.text.len() - prefix);
            offset += row.text.len() - prefix;
            self.rows.push(row);
        }
        self.action = 0..self.rows.len();
    }

    pub(crate) fn fold_command(&mut self, keep: usize) {
        if self.action.len() <= keep {
            return;
        }
        let removed = self.action.len() - keep;
        self.rows.drain(self.action.start + keep..self.action.end);
        self.action.end -= removed;
        if !self.scope.is_empty() {
            self.scope.start -= removed;
            self.scope.end -= removed;
        }
        self.truncated = true;
    }
}

pub(crate) fn approval_content(
    theme: ThemePreference,
    state: &PermissionCardState,
    width: usize,
    include_scope: bool,
) -> ApprovalContent {
    let mut body = ApprovalContent::default();
    if width == 0 {
        return body;
    }
    if !state.uses_approval_layout() {
        let other = other_body(theme, state, width);
        body.action = other.action;
        body.expandable = other.expandable;
        for (i, pair) in other.rows.into_iter().enumerate() {
            let mut row = ApprovalRow::new(pair, ApprovalPart::Other);
            if state.edit_preview && (body.action.contains(&i) || other.edit_scope.contains(&i)) {
                row.mark_spaces();
            }
            body.rows.push(row);
        }
        return body;
    }

    let accent = rgb(theme.colors().accent_primary);
    if state.edit_preview {
        body.path(&state.summary, width, theme);
    } else if let Some(command) = &state.command {
        body.command(theme, command, width);
    } else {
        let text = state.details.as_deref().unwrap_or(&state.summary);
        if !text.trim().is_empty() {
            body.append_text(ApprovalPart::Other, text, width, rgb(theme.colors().fg));
            body.action = 0..body.rows.len();
        }
    }

    if let Some(reason) = approval_reason(state) {
        body.append_text(ApprovalPart::Reason, &reason, width, accent);
    }
    if include_scope
        && !state.plain_ask
        && state.can_allow_session
        && state.requirement.allows_reusable()
    {
        let label = state
            .grant_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|label| {
                format!(
                    "Scope: {}",
                    crate::tui::transcript::sanitize_user_visible(label)
                )
            })
            .unwrap_or_else(|| "Scope unavailable".into());
        let start = body.rows.len();
        body.append_text(ApprovalPart::Scope, &label, width, accent);
        body.scope = start..body.rows.len();
        if state.edit_preview {
            for row in &mut body.rows[body.scope.clone()] {
                row.mark_spaces();
            }
        }
        if let Some(agent) = state.approval_source() {
            let long = format!("Session grant · {agent} only");
            let source = if agent == "Subagent" && state.source_agent_id.as_deref() == Some("") {
                "Requesting agent only".to_owned()
            } else if long.width() > width {
                format!("Agent: {agent} only")
            } else {
                long
            };
            body.append_text(ApprovalPart::Source, &source, width, accent);
        }
    }
    if state.root_edit_visible != Some(true) {
        for line in &state.inline_edit {
            body.rows.extend(
                tool_rows(theme, line, width).map(|p| ApprovalRow::new(p, ApprovalPart::Diff)),
            );
        }
    }

    if state.plain_ask && state.command.is_some() {
        const PLAIN_COMMAND_LIMIT: usize = 4;
        body.plain_command_rows = body.action.len();
        body.expandable = body.plain_command_rows > PLAIN_COMMAND_LIMIT;
        if !state.expanded {
            body.fold_command(PLAIN_COMMAND_LIMIT);
        }
    }
    if state
        .command
        .as_ref()
        .is_some_and(|cmd| cmd != &state.summary)
        && !state.summary.is_empty()
    {
        let start = body.rows.len();
        body.append_text(
            ApprovalPart::Summary,
            &state.summary,
            width,
            rgb(theme.colors().dim),
        );
        if !state.expanded && body.rows.len() - start > 3 {
            body.rows.truncate(start);
            body.rows.extend(
                expand_hint(theme, width)
                    .into_iter()
                    .map(|p| ApprovalRow::new(p, ApprovalPart::Summary)),
            );
        }
    }
    if body.truncated {
        body.rows.extend(
            expand_hint(theme, width)
                .into_iter()
                .map(|p| ApprovalRow::new(p, ApprovalPart::Summary)),
        );
    }
    body
}
