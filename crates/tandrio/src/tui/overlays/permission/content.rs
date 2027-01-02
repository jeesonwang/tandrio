//! Approval text in display order. Byte ranges refer to the visible, sanitized
//! logical segment, never terminal columns or the full request.
use super::*;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

pub(crate) const PLAIN_COMMAND_LIMIT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApprovalAnchor {
    pub(crate) part: ApprovalPart,
    pub(crate) byte: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalPart {
    Requester,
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
    command_changed_by_sanitization: bool,
    /// Exact leading whitespace represented by one selectable cell after the prompt.
    pub(crate) command_indent: Option<String>,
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
        || trial.command_changed_by_sanitization
        || trial.command_indent.is_some()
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

    pub(crate) fn take_short_notice(&mut self, remaining: usize) -> Option<String> {
        let i = self
            .rows
            .iter()
            .position(|r| r.part == ApprovalPart::Reason)?;
        let text = &self.rows[i].text;
        if !matches!(
            text.as_str(),
            "Untrusted workspace · Once only" | "This action only"
        ) || self
            .rows
            .get(i + 1)
            .is_some_and(|r| r.part == ApprovalPart::Reason)
            || " · ".width() + text.width() > remaining
        {
            return None;
        }
        let notice = self.rows.remove(i);
        if !self.scope.is_empty() {
            self.scope.start -= 1;
            self.scope.end -= 1;
        }
        Some(format!(" · {}", notice.text))
    }

    pub(crate) fn append_requester(
        &mut self,
        who: &str,
        width: usize,
        theme: ThemePreference,
        tag_in_body: bool,
        insert_at: usize,
    ) {
        let start = self.rows.len();
        if tag_in_body {
            let tag = crate::tui::card::requester_tag(who);
            let leaf = who.rsplit('/').next().unwrap_or(who);
            let budget = width.saturating_sub(tag.width() + 2);
            let label = format!("{tag} {}", truncate_width(leaf, budget));
            let mut row = ApprovalRow::new(
                (
                    Line::styled(
                        label,
                        Style::default().fg(rgb(theme.colors().accent_primary)),
                    ),
                    SelectionJoiner::Newline,
                ),
                ApprovalPart::Requester,
            );
            row.omit.push(0..row.text.len());
            self.rows.push(row);
        }
        self.append_text(
            ApprovalPart::Requester,
            who,
            width,
            rgb(theme.colors().accent_primary),
        );
        let count = self.rows.len() - start;
        self.rows[insert_at..].rotate_right(count);
        if !self.scope.is_empty() {
            self.scope.start += count;
            self.scope.end += count;
        }
    }

    pub(crate) fn fold_command(&mut self, keep: usize) {
        let removed = self.action.len() - keep;
        self.rows.drain(keep..self.action.end);
        self.action.end = keep;
        if !self.scope.is_empty() {
            self.scope.start -= removed;
            self.scope.end -= removed;
        }
    }

    pub(crate) fn replace_command(&mut self, rows: Vec<ApprovalRow>) {
        let old = self.action.end;
        self.action.end = rows.len();
        self.rows.splice(..old, rows);
        if !self.scope.is_empty() {
            self.scope =
                self.scope.start - old + self.action.end..self.scope.end - old + self.action.end;
        }
    }
}

// Split the sanitized string before slicing syntax spans. Highlighting boundaries
// are not necessarily grapheme boundaries. Spaces at word breaks belong to the
// preceding row, including when it is the last row on a page.
fn command_ranges(
    command: &str,
    width: usize,
    indent: usize,
) -> Vec<(Range<usize>, SelectionJoiner)> {
    let mut rows = Vec::new();
    let mut offset = indent;
    let mut joiner = SelectionJoiner::Boundary;
    for line in command[indent..].split('\n') {
        let mut rest = line;
        loop {
            let marker = usize::from(indent > 0 && offset == indent);
            let budget = width.saturating_sub(2 + marker).max(1);
            let mut used = 0;
            let mut split = 0;
            let mut boundary = 0;
            for (i, g) in rest.grapheme_indices(true) {
                used += g.width();
                if used > budget && i > 0 {
                    // Leading spaces alone aren't a word break. Keep them
                    // with the following graphemes, including at a page edge.
                    if !rest[..boundary].trim().is_empty() {
                        split = boundary;
                    }
                    break;
                }
                split = i + g.len();
                if g == " " {
                    boundary = split;
                }
            }
            rows.push((offset..offset + split, joiner));
            offset += split;
            rest = &rest[split..];
            if rest.is_empty() {
                break;
            }
            joiner = SelectionJoiner::Empty;
        }
        offset += 1;
        joiner = SelectionJoiner::Newline;
    }
    rows
}

// Keep ordinary indentation. Reserve space for the prompt and a possible
// continuation so rewrapping a multi-page command cannot hide its first word.
fn leading_indent(command: &str, width: usize) -> &str {
    let rest = command.trim_start();
    let indent = &command[..command.len() - rest.len()];
    if indent.is_empty() {
        return "";
    }
    let word = rest.split_whitespace().next().unwrap_or_default();
    if indent.contains(['\n', '\t']) || indent.width() + word.width() > width.saturating_sub(4) {
        indent
    } else {
        ""
    }
}

pub(crate) fn command_rows(
    theme: ThemePreference,
    command: &str,
    width: usize,
    height: usize,
    leading: &str,
) -> Vec<ApprovalRow> {
    if width == 0 || command.trim().is_empty() {
        return Vec::new();
    }
    let indent = leading.len();
    let mut ranges = command_ranges(command, width, indent);
    if height > 0 && ranges.len() > height && width >= 6 {
        ranges = command_ranges(command, width - 2, indent);
    }
    let logical = crate::tui::tool_renderers::command_line(command);
    let style = |span: &MdSpan| {
        compose_style_with_theme(theme, LineStyle::ToolOutput, &span.style, None, false)
    };
    let mut spans = logical.spans.iter();
    let prompt = spans.next().expect("command_line starts with a prompt");
    let mut spans = spans.peekable();
    let mut base = 0;
    ranges
        .into_iter()
        .map(|(mut source, joiner)| {
            // A trailing newline has no following character to drag to.
            // Paint one selectable cell and let that cell own the newline.
            if source.is_empty() && source.start == command.len() {
                let mut row = ApprovalRow::new(
                    (Line::styled("↵", style(prompt)), SelectionJoiner::Empty),
                    ApprovalPart::Command,
                );
                row.text = "\n".to_owned();
                // Keep the EOF anchor distinct from any preceding blank line.
                row.source = Some(source);
                return row;
            }
            let mut line = Line::default();
            let prefix = if width < 4 || source.is_empty() {
                ""
            } else if joiner == SelectionJoiner::Boundary {
                "$ "
            } else {
                "  "
            };
            if !prefix.is_empty() {
                line.push_span(Span::styled(prefix, style(prompt)));
            }
            let mut cursor = source.start;
            if indent > 0 && joiner == SelectionJoiner::Boundary {
                let marker = if leading.contains('\n') {
                    "↵"
                } else if leading.contains('\t') {
                    "⇥"
                } else {
                    "␠"
                };
                line.push_span(Span::styled(marker, style(prompt)));
                source.start = 0;
            }
            while cursor < source.end {
                let Some(span) = spans.peek() else {
                    // Even a short highlighter result must not hide any of the command.
                    line.push_span(Span::raw(command[cursor..source.end].to_owned()));
                    break;
                };
                let end = base + span.text.len();
                if end <= cursor {
                    base = end;
                    spans.next();
                    continue;
                }
                // Keep the whole grapheme in the style of its first character.
                let next = command[cursor..source.end]
                    .grapheme_indices(true)
                    .find_map(|(i, _)| (cursor + i >= end).then_some(cursor + i))
                    .unwrap_or(source.end);
                line.push_span(Span::styled(command[cursor..next].to_owned(), style(span)));
                cursor = next;
            }
            let mut row = ApprovalRow::new((line, joiner), ApprovalPart::Command);
            if !prefix.is_empty() {
                row.omit.push(0..prefix.len());
            }
            row.source = Some(source);
            row
        })
        .collect()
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
    } else if let Some(raw) = &state.command {
        let command = crate::tui::transcript::sanitize_user_visible(raw);
        body.command_changed_by_sanitization = command != *raw;
        let leading = leading_indent(&command, width);
        body.expandable = !leading.is_empty();
        if body.expandable && !state.expanded {
            body.command_indent = Some(leading.to_owned());
        }
        body.rows = command_rows(
            theme,
            &command,
            width,
            usize::MAX,
            body.command_indent.as_deref().unwrap_or_default(),
        );
        // An empty first row has no cell to start a drag. Give the first
        // newline a selectable marker and keep the line break on screen.
        // Skip the next joiner to avoid copying the newline twice.
        if state.expanded && command.starts_with('\n') {
            if let [first, next, ..] = body.rows.as_mut_slice() {
                body.command_indent = Some("\n".to_owned());
                first.line = Line::styled("$ ↵", Style::default().fg(accent));
                first.text = first.line.to_string();
                first.omit.push(0.."$ ".len());
                first.source = Some(0..1);
                next.joiner = SelectionJoiner::Empty;
            }
        }
        body.action = 0..body.rows.len();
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
        let mut byte = 0;
        for line in &state.inline_edit {
            let mut offset = byte;
            for (index, pair) in tool_rows(theme, line, width).enumerate() {
                let mut row = ApprovalRow::new(pair, ApprovalPart::Diff);
                let mut indent = 0;
                if index > 0 {
                    offset += usize::from(row.joiner != SelectionJoiner::Empty);
                    if matches!(row.joiner, SelectionJoiner::Empty | SelectionJoiner::Space) {
                        indent = line.hanging_indent.min(width.saturating_sub(1));
                    }
                }
                let end = offset + row.text.len().saturating_sub(indent);
                row.source = Some(offset..end);
                offset = end;
                body.rows.push(row);
            }
            byte += line.spans.iter().map(|span| span.text.len()).sum::<usize>() + 1;
        }
    }

    if state.plain_ask && state.command.is_some() {
        body.plain_command_rows = body.action.len();
        let long = body.plain_command_rows > PLAIN_COMMAND_LIMIT;
        body.expandable |= long;
        body.truncated = !state.expanded && long;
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
    if body.truncated && !body.rows.iter().any(|r| r.part == ApprovalPart::Summary) {
        body.rows.extend(
            expand_hint(theme, width)
                .into_iter()
                .map(|p| ApprovalRow::new(p, ApprovalPart::Summary)),
        );
    }
    body
}
