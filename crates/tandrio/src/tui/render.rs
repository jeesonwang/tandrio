use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;

use protocol::InvocationOutcome;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use tools::{
    skill_status_label, workspace_display_path, EditDisplay, EditKind, ToolDisplayData,
    SKILL_STATUS_LOADING,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
#[cfg(test)]
use crate::tui::{ACCENT_ERROR, ACCENT_PRIMARY, DIM, TOOL_PATH, WRITING};

use super::activity::{visible_group_members, InteractionTarget};
use super::activity_header::ActivityHeader;
use super::markdown::parse_markdown_lines;
use super::text_selection::{SelectableLine, SelectionJoiner};
use super::tool_display::{render_tool_body, RenderToolContext, ToolLogicalLine};
use super::transcript::{
    sanitize_user_visible, status_is_terminal, subagent_action_for, subagent_task_name,
    SubagentToolKind,
};
use super::wrap::{wrap_spans_with_options, WrapOptions};
use super::TranscriptModel;
use super::{
    content_width, format_thought, format_worked, AnchorPoint, BranchSegment, ContentRegion,
    EntryId, MdSpan, SpanRole, SpanStyle, SubagentWaitPhase, SystemKind, ToastKind, ToolStatus,
    TranscriptEntry, WrappedRow, TIMESTAMP_COLS,
};

const TOOL_OUTPUT_VISIBLE_LINES: usize = 8;
/// Body rail sits under the header mark. `◆ ` is two columns, so indent 1
/// paints `│ ` and the body text lines up with the verb. Titles themselves
/// have no rail, so a collapsed header and an expanded header share one column.
const BODY_RAIL_INDENT: u8 = 1;

#[derive(Clone, Copy)]
struct RenderContext<'a> {
    width: usize,
    cwd: Option<&'a Path>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaintedSpan {
    pub text: String,
    pub style: SpanStyle,
    pub source_range: Option<Range<u64>>,
}

impl From<MdSpan> for PaintedSpan {
    fn from(span: MdSpan) -> Self {
        Self {
            text: span.text,
            style: span.style,
            source_range: span.source_range,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineStyle {
    Plain,
    User,
    Heading,
    ToolHeader(ToolStatus),
    ToolOutput,
    System(SystemKind),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ToolFrame {
    #[default]
    None,
    Rail {
        status: ToolStatus,
        indent: u8,
    },
}

impl ToolFrame {
    fn rail(status: ToolStatus, indent: u8) -> Self {
        Self::Rail { status, indent }
    }

    pub(crate) fn cols(self) -> usize {
        match self {
            Self::None => 0,
            Self::Rail { indent, .. } => 1 + indent as usize,
        }
    }

    #[cfg(test)]
    pub(crate) fn prefix(self) -> String {
        match self {
            Self::None => String::new(),
            Self::Rail { indent, .. } => format!("│{}", " ".repeat(indent as usize)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolLineBg {
    DiffInsert,
    DiffDelete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeaderPresentation {
    pub expanded: bool,
    pub group: bool,
    pub status_diamond: bool,
    /// Live thought `◆` uses the same running wave as a bash status diamond.
    pub pulse_diamond: bool,
    pub keep_expanded_bright: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaintedLine {
    pub spans: Vec<PaintedSpan>,
    pub timestamp: Option<String>,
    pub style: LineStyle,
    pub anchor: AnchorPoint,
    pub anchor_entry_id: Option<super::EntryId>,
    pub selectable: Option<SelectableLine>,
    /// Ordered, disjoint byte ranges in selectable.text used only for display.
    pub copy_omit: Vec<Range<usize>>,
    pub frame: ToolFrame,
    pub background: Option<ToolLineBg>,
    pub target: Option<InteractionTarget>,
    pub header: Option<HeaderPresentation>,
}

impl PaintedLine {
    #[cfg(test)]
    pub(crate) fn visual_text(&self) -> String {
        let mut text = self.frame.prefix();
        for span in &self.spans {
            text.push_str(&span.text);
        }
        text
    }
}

pub fn fmt_tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{}K", (n as f64 / 1000.0).round() as u64)
    }
}

pub fn token_usage_style(
    theme: ThemePreference,
    used: u64,
    window: u64,
    threshold: u8,
) -> Option<(u8, u8, u8)> {
    let colors = theme.colors();
    if window == 0 {
        return None;
    }
    let reserve = shell::SUMMARY_BUDGET_RESERVE_TOKENS;
    if used.saturating_mul(100) >= window.saturating_mul(95)
        || (window > reserve && used.saturating_add(reserve) > window)
    {
        return Some(colors.accent_error);
    }
    if used.saturating_mul(100) >= window.saturating_mul(u64::from(threshold)) {
        return Some(colors.writing);
    }
    None
}

pub fn permission_label(bypass: bool, accept_edits: bool, auto_approve: bool) -> &'static str {
    if bypass {
        "always-approve"
    } else if auto_approve {
        "auto"
    } else if accept_edits {
        "accept-edits"
    } else {
        "default"
    }
}

pub fn permission_toggle_notice(always_approve: bool, on: bool) -> &'static str {
    match (always_approve, on) {
        (true, true) => "\u{26A0} Always-approve ON: all tool actions auto-run",
        (true, false) => "\u{2713} Always-approve: off",
        (false, true) => "\u{26A0} Accept-edits ON: file edits auto-run",
        (false, false) => "\u{2713} Accept-edits: off",
    }
}

pub fn permission_auto_notice(on: bool) -> &'static str {
    if on {
        "\u{26A0} Auto ON: safe actions run, others may need review"
    } else {
        "\u{2713} Auto: off"
    }
}

pub fn permission_auto_kind(on: bool) -> ToastKind {
    if on {
        ToastKind::Permission
    } else {
        ToastKind::Info
    }
}

pub fn cycle_permission_mode(
    bypass: bool,
    accept_edits: bool,
    auto_approve: bool,
) -> (bool, bool, bool) {
    if bypass {
        (false, false, false)
    } else if auto_approve {
        (true, false, false)
    } else if accept_edits {
        (false, false, true)
    } else {
        (false, true, false)
    }
}

pub fn permission_cycle_notice(
    bypass: bool,
    accept_edits: bool,
    auto_approve: bool,
) -> &'static str {
    match permission_label(bypass, accept_edits, auto_approve) {
        "always-approve" => permission_toggle_notice(true, true),
        "auto" => permission_auto_notice(true),
        "accept-edits" => permission_toggle_notice(false, true),
        _ => "\u{2713} Permission mode: Default",
    }
}

pub fn permission_toggle_kind(always_approve: bool, on: bool) -> ToastKind {
    match (always_approve, on) {
        (true, true) => ToastKind::Danger,
        (false, true) => ToastKind::Permission,
        (_, false) => ToastKind::Info,
    }
}

pub fn permission_cycle_kind(bypass: bool, accept_edits: bool, auto_approve: bool) -> ToastKind {
    match permission_label(bypass, accept_edits, auto_approve) {
        "always-approve" => permission_toggle_kind(true, true),
        "auto" => permission_auto_kind(true),
        "accept-edits" => permission_toggle_kind(false, true),
        _ => ToastKind::Info,
    }
}

/// `/model` submit token. Bare id only for a catalog that is implicit `default`.
pub(crate) fn model_footer_label(route_name: &str, model_id: &str, implicit_only: bool) -> String {
    if implicit_only {
        model_id.to_string()
    } else {
        format!("{route_name}/{model_id}")
    }
}

/// `/status` model row and the `model {label}` system line, before a narrow row
/// drops the provider. Bare id for one provider; `(provider) id` when several
/// providers have models.
pub(crate) fn model_status_label(
    model_id: &str,
    route_name: &str,
    provider_count: usize,
) -> String {
    footer_model_segment(model_id, route_name, provider_count, usize::MAX)
}

/// Status-bar model segment. Bare id, unless more than one provider has models
/// and `(provider) id` fits in `budget` columns.
pub(crate) fn footer_model_segment(
    model_id: &str,
    provider: &str,
    provider_count: usize,
    budget: usize,
) -> String {
    if provider_count > 1 && !provider.is_empty() && !model_id.is_empty() {
        let qualified = format!("({provider}) {model_id}");
        if display_cols(&qualified) <= budget {
            return qualified;
        }
    }
    model_id.to_string()
}

pub(crate) struct StatusLineInput<'a> {
    pub model_id: &'a str,
    pub provider: &'a str,
    pub provider_count: usize,
    pub effort: Option<&'a str>,
    pub used: Option<u64>,
    pub window: Option<u64>,
    pub threshold: u8,
    pub cwd: &'a str,
    pub branch: Option<&'a BranchSegment>,
}

pub(crate) fn footer_tokens(used: Option<u64>, window: Option<u64>) -> String {
    match (used, window) {
        (Some(n), Some(w)) => format!("{} / {}", fmt_tokens(n), fmt_tokens(w)),
        (Some(n), None) => fmt_tokens(n),
        (None, _) => String::new(),
    }
}

struct StatusPiece {
    text: String,
    color: (u8, u8, u8),
}

fn footer_project_name(cwd: &str) -> Option<&str> {
    let path = Path::new(cwd);
    if path.has_root() && path.parent().is_none() {
        return Some(cwd);
    }
    path.file_name()?.to_str()
}

fn has_visible_project_text(name: &str, shortened: bool) -> bool {
    // A shortened name includes one generated ellipsis. Require a visible
    // grapheme in addition to it, without stripping padding from real names.
    let mut visible = name.graphemes(true).filter(|g| display_cols(g.trim()) > 0);
    if shortened {
        visible.nth(1).is_some()
    } else {
        visible.next().is_some()
    }
}

fn fit_project_status(
    model: &str,
    tokens: &str,
    project: &str,
    width: usize,
) -> Option<[String; 3]> {
    let model_cols = display_cols(model);
    let project_cols = display_cols(project);
    if !has_visible_project_text(project, false) {
        return None;
    }
    // Each nonempty segment before the project needs one separator.
    let gaps = [model, tokens].iter().filter(|s| !s.is_empty()).count();
    let separators = gaps * display_cols(" · ");
    if model_cols + display_cols(tokens) + project_cols + separators <= width {
        return Some([model.to_string(), tokens.to_string(), project.to_string()]);
    }

    let compact = tokens.replace(" / ", "/");
    let budget = width.saturating_sub(display_cols(&compact) + separators);
    let model_min = model_cols.min(12);
    if budget < model_min + project_cols.min(4) {
        return None;
    }
    let name = truncate_middle(project, budget - model_min);
    if name != project && !has_visible_project_text(&name, true) {
        return None;
    }
    let model = truncate_ellipsis(model, budget - display_cols(&name));
    Some([model, compact, name])
}

/// Drop branch, effort and provider prefix before shortening the path to its
/// last component. If it cannot share the row with a recognizable model,
/// drop the directory, restore token spacing and shrink the model to four
/// columns before shortening tokens.
pub(crate) fn compose_status_line(
    theme: ThemePreference,
    input: &StatusLineInput<'_>,
    width: usize,
) -> Line<'static> {
    let colors = theme.colors();
    let bare = input.model_id;
    let qualified = footer_model_segment(bare, input.provider, input.provider_count, usize::MAX);
    let effort = input
        .effort
        .filter(|effort| !effort.is_empty())
        .unwrap_or("")
        .to_string();
    let tokens = footer_tokens(input.used, input.window);
    let token_color = match (input.used, input.window) {
        (Some(used), Some(window)) => {
            token_usage_style(theme, used, window, input.threshold).unwrap_or(colors.dim)
        }
        _ => colors.dim,
    };
    let branch = match input.branch {
        Some(segment) => segment.text(),
        None => String::new(),
    };
    let mut pieces = [
        StatusPiece {
            text: qualified,
            color: colors.accent_primary,
        },
        StatusPiece {
            text: effort,
            color: colors.dim,
        },
        StatusPiece {
            text: tokens.clone(),
            color: token_color,
        },
        StatusPiece {
            text: input.cwd.to_string(),
            color: colors.tool_path,
        },
        StatusPiece {
            text: branch,
            color: colors.accent_primary,
        },
    ];

    if status_fits(&pieces, width) {
        return status_line(theme, &pieces);
    }

    // Whole branch, then whole effort, before any segment is shortened.
    pieces[4].text.clear();
    if status_fits(&pieces, width) {
        return status_line(theme, &pieces);
    }
    pieces[1].text.clear();
    if status_fits(&pieces, width) {
        return status_line(theme, &pieces);
    }

    if pieces[0].text != bare {
        pieces[0].text = bare.to_string();
        if status_fits(&pieces, width) {
            return status_line(theme, &pieces);
        }
    }

    if !input.cwd.is_empty() {
        if let Some([model, usage, name]) = footer_project_name(input.cwd)
            .and_then(|project| fit_project_status(bare, &tokens, project, width))
        {
            pieces[0].text = model;
            pieces[2].text = usage;
            pieces[3].text = name;
            return status_line(theme, &pieces);
        }
        pieces[3].text.clear();
        if status_fits(&pieces, width) {
            return status_line(theme, &pieces);
        }
    }

    let floor = bare.width().min(4);
    let natural = bare.width();
    if natural > floor {
        for budget in (floor..natural).rev() {
            pieces[0].text = truncate_ellipsis(bare, budget);
            if status_fits(&pieces, width) {
                return status_line(theme, &pieces);
            }
        }
    }

    if !tokens.is_empty() {
        for budget in (0..display_cols(&tokens)).rev() {
            let next = truncate_middle(&tokens, budget);
            if next.is_empty() {
                continue;
            }
            pieces[2].text = next;
            if status_fits(&pieces, width) {
                return status_line(theme, &pieces);
            }
        }
        pieces[2].text.clear();
        if status_fits(&pieces, width) {
            return status_line(theme, &pieces);
        }
    }

    // Floor wider than the row: end-ellipsis the bare id and drop every other piece.
    if floor > width || display_cols(&pieces[0].text) > width {
        return clipped_model(theme, bare, width);
    }
    status_line(theme, &pieces)
}

fn status_joined(pieces: &[StatusPiece]) -> String {
    let mut text = String::new();
    for piece in pieces.iter().filter(|piece| !piece.text.is_empty()) {
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(&piece.text);
    }
    text
}

fn status_fits(pieces: &[StatusPiece], width: usize) -> bool {
    display_cols(&status_joined(pieces)) <= width
}

fn status_span(text: impl Into<String>, color: (u8, u8, u8)) -> Span<'static> {
    Span::styled(
        text.into(),
        Style::default().fg(Color::Rgb(color.0, color.1, color.2)),
    )
}

fn status_line(theme: ThemePreference, pieces: &[StatusPiece]) -> Line<'static> {
    let mut spans = Vec::new();
    for piece in pieces.iter().filter(|piece| !piece.text.is_empty()) {
        if !spans.is_empty() {
            spans.push(status_span(" · ", theme.colors().dim));
        }
        spans.push(status_span(piece.text.clone(), piece.color));
    }
    Line::from(spans)
}

fn clipped_model(theme: ThemePreference, model_id: &str, width: usize) -> Line<'static> {
    let text = truncate_ellipsis(model_id, width);
    if text.is_empty() {
        Line::default()
    } else {
        Line::from(status_span(text, theme.colors().accent_primary))
    }
}

#[cfg(test)]
pub fn render_transcript(model: &TranscriptModel, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in model.entries() {
        lines.extend(render_entry(entry, width));
    }
    lines
}

#[cfg(test)]
pub(crate) fn render_entry(entry: &TranscriptEntry, width: usize) -> Vec<String> {
    render_entry_painted(entry, width)
        .into_iter()
        .map(flatten_painted)
        .collect()
}

#[cfg(test)]
pub(crate) fn render_entry_painted(entry: &TranscriptEntry, width: usize) -> Vec<PaintedLine> {
    render_entry_painted_with_cwd(entry, width, None)
}

#[cfg(test)]
pub(crate) fn render_entry_painted_with_cwd(
    entry: &TranscriptEntry,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    render_entry_painted_with_timestamps(entry, width, cwd, true)
}

pub(crate) fn render_entry_painted_with_timestamps(
    snapshot: &TranscriptEntry,
    width: usize,
    cwd: Option<&Path>,
    show_timestamps: bool,
) -> Vec<PaintedLine> {
    let mut lines = match snapshot {
        TranscriptEntry::User { text, time, .. } => {
            let stamp = time.as_deref().filter(|_| show_timestamps);
            painted_user(text, stamp, width)
        }
        TranscriptEntry::Assistant { text, live, .. } => {
            painted_assistant(text, None, width, *live)
        }
        TranscriptEntry::Thought {
            text,
            duration,
            live,
            collapsed,
            ..
        } => painted_thought(text.as_deref(), *duration, *live, *collapsed, width),
        TranscriptEntry::Tool {
            name,
            summary,
            output,
            output_base_offset,
            output_truncated,
            collapsed,
            status,
            display,
            ..
        } => {
            if *collapsed {
                painted_collapsed_tool_header(name, summary, *status, display.as_ref(), width, cwd)
            } else {
                painted_tool(
                    name,
                    summary,
                    output,
                    *output_base_offset,
                    *output_truncated,
                    *status,
                    display.as_ref(),
                    RenderContext { width, cwd },
                )
            }
        }
        TranscriptEntry::Worked { duration, .. } => wrap_plain(
            &format!("Worked {}", format_worked(*duration)),
            width,
            dim_style(),
            LineStyle::Plain,
            None,
            false,
        ),
        TranscriptEntry::System { text, kind, .. } => wrap_plain(
            text,
            width,
            SpanStyle::default(),
            LineStyle::System(*kind),
            Some(0),
            false,
        ),
        TranscriptEntry::BackgroundTaskNotice { summary, .. } => wrap_plain(
            summary,
            width,
            SpanStyle::default(),
            LineStyle::System(SystemKind::Info),
            Some(0),
            false,
        ),
        TranscriptEntry::AgentMessage {
            sender,
            body,
            report_lines,
            collapsed,
            ..
        } => painted_agent_message(sender, body, report_lines, *collapsed, width),
        TranscriptEntry::SubagentRow { .. } => {
            painted_subagent_row(snapshot, width, chrono::Local::now())
        }
        TranscriptEntry::SubagentWait { phase, .. } => painted_subagent_wait(*phase, width),
        TranscriptEntry::SubagentFailure {
            kind,
            task_name,
            reason,
            detail,
            collapsed,
            ..
        } => painted_subagent_failure(
            *kind,
            task_name.as_deref(),
            reason,
            detail,
            *collapsed,
            width,
        ),
        TranscriptEntry::SubagentSlot { .. } => Vec::new(),
    };
    normalize_entry_selection_joiners(&mut lines);
    annotate_card_lines(&mut lines, snapshot);
    lines
}

pub(crate) fn render_activity_member(
    entry: &TranscriptEntry,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    let collapsed = member_collapsed(entry);
    let mut lines = render_member_header(entry, width, cwd);
    if !collapsed {
        lines.extend(render_member_body(entry, width, cwd));
    }
    normalize_entry_selection_joiners(&mut lines);
    annotate_card_lines(&mut lines, entry);
    lines
}

pub(crate) fn render_activity_group(
    group_id: EntryId,
    members: &[&TranscriptEntry],
    header: &ActivityHeader,
    expanded: bool,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    let mut lines = vec![painted_group_header(group_id, header, expanded, width)];
    let mut previous = InteractionTarget::GroupHeader(group_id);
    let mut prev_collapsed = true;
    for member in visible_group_members(members, expanded) {
        let collapsed = member_collapsed(member);
        if !prev_collapsed || !collapsed {
            let mut gap = painted_line(Vec::new(), LineStyle::Plain);
            gap.anchor = AnchorPoint::After;
            gap.target = Some(previous);
            gap.anchor_entry_id = Some(previous.entry_id());
            lines.push(gap);
        }
        lines.extend(render_activity_member(member, width, cwd));
        previous = InteractionTarget::Member(member.id());
        prev_collapsed = collapsed;
    }
    lines
}

fn painted_group_header(
    group_id: EntryId,
    header: &ActivityHeader,
    expanded: bool,
    width: usize,
) -> PaintedLine {
    let mut header_line = painted_activity_header_line(header, expanded, width, header.status());
    header_line.target = Some(InteractionTarget::GroupHeader(group_id));
    header_line.header = Some(HeaderPresentation {
        expanded,
        group: true,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: false,
    });
    header_line.anchor = AnchorPoint::Header;
    header_line.anchor_entry_id = Some(group_id);
    header_line
}

fn painted_activity_header_line(
    header: &ActivityHeader,
    expanded: bool,
    width: usize,
    status: ToolStatus,
) -> PaintedLine {
    let spans: Vec<PaintedSpan> = header
        .spans(expanded, width)
        .into_iter()
        .map(PaintedSpan::from)
        .collect();
    let mut line = painted_line(spans, LineStyle::ToolHeader(status));
    line.selectable = selectable_from_painted(&line.spans, 0, SelectionJoiner::Boundary);
    line.anchor = AnchorPoint::Header;
    line
}

fn member_collapsed(entry: &TranscriptEntry) -> bool {
    entry.activity_collapsed() == Some(true)
}

fn render_member_header(
    entry: &TranscriptEntry,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    match entry {
        TranscriptEntry::Thought { duration, live, .. } => wrap_span_rows(
            &thought_header_spans(*live, *duration),
            width,
            LineStyle::ToolHeader(ToolStatus::Ok),
            true,
        ),
        TranscriptEntry::Tool {
            name,
            summary,
            status,
            display,
            ..
        } => painted_member_tool_header(
            name,
            summary,
            *status,
            display.as_ref(),
            width,
            cwd,
            member_collapsed(entry),
        ),
        _ => Vec::new(),
    }
}

fn render_member_body(
    entry: &TranscriptEntry,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    match entry {
        TranscriptEntry::Thought {
            text,
            duration,
            live,
            ..
        } => framed_thought_body(text.as_deref(), *duration, *live, width),
        TranscriptEntry::Tool {
            name,
            summary,
            output,
            output_base_offset,
            output_truncated,
            status,
            display,
            ..
        } => paint_tool_output(
            name,
            summary,
            output,
            *output_base_offset,
            *output_truncated,
            *status,
            display.as_ref(),
            RenderContext { width, cwd },
            ToolOutputOptions {
                frame: tool_frame(*status, BODY_RAIL_INDENT),
                clip: false,
            },
        ),
        _ => Vec::new(),
    }
}

fn painted_collapsed_tool_header(
    name: &str,
    summary: &str,
    status: ToolStatus,
    display: Option<&ToolDisplayData>,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    if let Some(edit) = edit_header_display(name, display) {
        return painted_edit_header(name, edit, status, true, width, cwd);
    }
    if let Some(header) = mcp_header_text(summary, display, status) {
        return painted_mcp_header(&header, status, width);
    }
    if let Some((skill_name, caption)) = skill_header_parts(summary, display, status) {
        return painted_skill_header(&skill_name, &caption, status, width);
    }
    let header = tool_header_text(name, summary, display, true, cwd);
    if name == "bash" {
        return painted_tool_status_header(name, &header, status, true, width);
    }
    painted_single_header(
        tool_header_spans(name, &header, status, width, true),
        status,
        width,
    )
}

fn painted_member_tool_header(
    name: &str,
    summary: &str,
    status: ToolStatus,
    display: Option<&ToolDisplayData>,
    width: usize,
    cwd: Option<&Path>,
    collapsed: bool,
) -> Vec<PaintedLine> {
    if let Some(edit) = edit_header_display(name, display) {
        return painted_edit_header(name, edit, status, collapsed, width, cwd);
    }
    if let Some(header) = mcp_header_text(summary, display, status) {
        return painted_mcp_header(&header, status, width);
    }
    if let Some((skill_name, caption)) = skill_header_parts(summary, display, status) {
        return painted_skill_header(&skill_name, &caption, status, width);
    }
    let header = tool_header_text(name, summary, display, collapsed, cwd);
    if name == "bash" {
        return painted_tool_status_header(name, &header, status, collapsed, width);
    }
    let spans = tool_header_spans(name, &header, status, width, collapsed);
    if collapsed {
        painted_single_header(spans, status, width)
    } else {
        let (leading, trailing) = split_trailing_status(spans);
        wrap_header_keeping_trailing(leading, trailing, width, status)
    }
}

fn tool_header_text(
    name: &str,
    summary: &str,
    display: Option<&ToolDisplayData>,
    collapsed: bool,
    cwd: Option<&Path>,
) -> String {
    let (header, _) = split_tool_header(name, summary, display);
    if name == "read_file" {
        read_header(header, display, collapsed, cwd)
    } else {
        header.to_string()
    }
}

fn annotate_card_lines(lines: &mut [PaintedLine], entry: &TranscriptEntry) {
    let target = match entry {
        TranscriptEntry::Thought { .. }
        | TranscriptEntry::Tool { .. }
        | TranscriptEntry::AgentMessage { .. }
        | TranscriptEntry::SubagentRow { .. }
        | TranscriptEntry::SubagentWait { .. }
        | TranscriptEntry::SubagentFailure { .. } => Some(InteractionTarget::Member(entry.id())),
        _ => None,
    };
    let header = match entry {
        TranscriptEntry::SubagentRow { status, .. } => Some(subagent_row_header(*status)),
        TranscriptEntry::SubagentWait { phase, .. } => Some(subagent_wait_header(*phase)),
        TranscriptEntry::SubagentFailure {
            detail, collapsed, ..
        } => Some(HeaderPresentation {
            expanded: !detail.is_empty() && !*collapsed,
            group: false,
            status_diamond: true,
            pulse_diamond: false,
            keep_expanded_bright: true,
        }),
        TranscriptEntry::Tool {
            name, collapsed, ..
        } => Some(HeaderPresentation {
            expanded: !*collapsed,
            group: false,
            status_diamond: name == "bash",
            pulse_diamond: false,
            // Expanded tool cards stay bright, including activity-group
            // members. Collapsed unselected titles stay muted.
            keep_expanded_bright: true,
        }),
        TranscriptEntry::AgentMessage { collapsed, .. } => Some(HeaderPresentation {
            expanded: !*collapsed,
            group: false,
            status_diamond: false,
            pulse_diamond: false,
            keep_expanded_bright: true,
        }),
        TranscriptEntry::Thought {
            collapsed, live, ..
        } => Some(HeaderPresentation {
            expanded: !*collapsed,
            group: false,
            status_diamond: false,
            pulse_diamond: *live,
            // Same rule as tool cards: collapsed unselected titles stay muted,
            // expanded titles stay bright.
            keep_expanded_bright: true,
        }),
        _ => None,
    };
    for line in lines {
        if line.target.is_none() {
            match entry {
                TranscriptEntry::User { .. } => {}
                _ => line.target = target,
            }
        }
        if line.anchor_entry_id.is_none() {
            line.anchor_entry_id = Some(entry.id());
        }
        if line.header.is_none() && header.is_some() && is_card_header_line(entry, line) {
            line.header = header;
        }
    }
}

fn is_card_header_line(entry: &TranscriptEntry, line: &PaintedLine) -> bool {
    match entry {
        TranscriptEntry::Tool { .. }
        | TranscriptEntry::AgentMessage { .. }
        | TranscriptEntry::SubagentRow { .. }
        | TranscriptEntry::SubagentWait { .. }
        | TranscriptEntry::SubagentFailure { .. } => matches!(line.style, LineStyle::ToolHeader(_)),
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

#[cfg(test)]
fn flatten_painted(line: PaintedLine) -> String {
    let mut text = line.visual_text();
    if let Some(ts) = line.timestamp {
        text.push_str(&ts);
    }
    text
}

fn dim_style() -> SpanStyle {
    SpanStyle {
        role: SpanRole::ToolAuxiliary,
        ..SpanStyle::default()
    }
}

fn md_role(text: impl Into<String>, role: SpanRole) -> MdSpan {
    MdSpan {
        text: text.into(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn md_plain(text: impl Into<String>) -> MdSpan {
    md_role(text, SpanRole::Plain)
}

fn verb_span(name: &str) -> MdSpan {
    bold_header_span(tool_label(name))
}

fn indicator_span() -> MdSpan {
    md_role("◆", SpanRole::ToolIndicator)
}

fn status_suffix_span(status: ToolStatus) -> Option<MdSpan> {
    match status {
        ToolStatus::AwaitingApproval => {
            Some(md_role(" awaiting approval", SpanRole::ToolAuxiliary))
        }
        ToolStatus::Denied => Some(md_role(" denied", SpanRole::ToolAuxiliary)),
        ToolStatus::Running => Some(md_role(" running", SpanRole::ToolRunning)),
        ToolStatus::Failed => Some(md_role(" failed", SpanRole::ToolFailed)),
        ToolStatus::Ok => None,
    }
}

fn is_continuation_joiner(joiner: SelectionJoiner) -> bool {
    matches!(joiner, SelectionJoiner::Space | SelectionJoiner::Empty)
}

fn selectable_from_painted(
    spans: &[PaintedSpan],
    frame_cols: usize,
    joiner: SelectionJoiner,
) -> Option<SelectableLine> {
    selectable_from_roles(
        spans
            .iter()
            .map(|span| (span.text.as_str(), span.style.role)),
        frame_cols,
        joiner,
    )
}

fn selectable_from_md_spans(
    spans: &[MdSpan],
    frame_cols: usize,
    joiner: SelectionJoiner,
) -> Option<SelectableLine> {
    selectable_from_roles(
        spans
            .iter()
            .map(|span| (span.text.as_str(), span.style.role)),
        frame_cols,
        joiner,
    )
}

fn selectable_from_roles<'a>(
    spans: impl IntoIterator<Item = (&'a str, SpanRole)>,
    frame_cols: usize,
    joiner: SelectionJoiner,
) -> Option<SelectableLine> {
    let spans: Vec<_> = spans.into_iter().collect();
    let continuation = is_continuation_joiner(joiner);
    let mut skip = 0;
    let mut skip_cols = 0;
    let mut prev_chrome = false;
    for (index, (text, role)) in spans.iter().enumerate() {
        let is_space = !text.is_empty() && text.chars().all(|ch| ch == ' ');
        let skip_this = matches!(
            *role,
            SpanRole::ToolIndicator | SpanRole::AgentIndicator | SpanRole::AgentReplyIndicator
        ) || *role == SpanRole::ToolNumber
            || (is_space && (prev_chrome || (index == 0 && continuation)));
        if !skip_this {
            break;
        }
        skip = index + 1;
        skip_cols += display_cols(text);
        prev_chrome = matches!(
            *role,
            SpanRole::ToolIndicator
                | SpanRole::AgentIndicator
                | SpanRole::AgentReplyIndicator
                | SpanRole::ToolNumber
        );
    }
    let text: String = spans[skip..].iter().map(|(text, _)| *text).collect();
    Some(SelectableLine {
        text,
        display_start: frame_cols.saturating_add(skip_cols),
        joiner,
    })
}

fn take_prefix_span_cols(spans: Vec<MdSpan>, width: usize) -> Vec<MdSpan> {
    let mut remaining = width;
    let mut out = Vec::new();
    for mut span in spans {
        if remaining == 0 {
            break;
        }
        let cols = display_cols(&span.text);
        if cols <= remaining {
            remaining -= cols;
            if !span.text.is_empty() {
                out.push(span);
            }
            continue;
        }
        span.text = take_prefix_cols(&span.text, remaining).to_string();
        if !span.text.is_empty() {
            out.push(span);
        }
        break;
    }
    out
}

fn take_header_spans_to_width(mut spans: Vec<MdSpan>, width: usize) -> Vec<MdSpan> {
    if width == 0 {
        return Vec::new();
    }
    let full_width: usize = spans.iter().map(|span| display_cols(&span.text)).sum();
    if full_width <= width {
        return spans;
    }
    let mut status = Vec::new();
    while spans.last().is_some_and(|span| {
        matches!(
            span.style.role,
            SpanRole::ToolRunning | SpanRole::ToolFailed
        )
    }) {
        status.insert(0, spans.pop().unwrap());
    }
    let status_width: usize = status.iter().map(|span| display_cols(&span.text)).sum();
    if status_width > width {
        let compact = status
            .into_iter()
            .filter_map(|span| match span.style.role {
                SpanRole::ToolFailed => Some(md_role("!", SpanRole::ToolFailed)),
                SpanRole::ToolRunning => Some(md_role("~", SpanRole::ToolRunning)),
                _ => None,
            })
            .collect();
        return take_prefix_span_cols(compact, width);
    }
    let mut body = take_prefix_span_cols(spans, width.saturating_sub(status_width));
    body.extend(status);
    body
}

fn painted_single_header(spans: Vec<MdSpan>, status: ToolStatus, width: usize) -> Vec<PaintedLine> {
    let spans = take_header_spans_to_width(spans, width);
    header_line_from_spans(spans, status, SelectionJoiner::Boundary)
}

fn header_line_from_spans(
    spans: Vec<MdSpan>,
    status: ToolStatus,
    joiner: SelectionJoiner,
) -> Vec<PaintedLine> {
    let painted: Vec<PaintedSpan> = spans.into_iter().map(PaintedSpan::from).collect();
    let mut line = painted_line(painted, LineStyle::ToolHeader(status));
    line.selectable = selectable_from_painted(&line.spans, 0, joiner);
    vec![line]
}

fn tool_header_spans(
    name: &str,
    header: &str,
    status: ToolStatus,
    width: usize,
    collapsed: bool,
) -> Vec<MdSpan> {
    if status == ToolStatus::Failed && TranscriptModel::is_subagent_tool_name(name) {
        let mut spans = vec![
            md_role("◈", SpanRole::AgentIndicator),
            md_plain(" "),
            bold_header_span("Agent"),
            md_role(" failed", SpanRole::ToolFailed),
        ];
        if !header.is_empty() {
            spans.push(md_plain(format!("  {header}")));
        }
        return spans;
    }
    // Generic prepared calls may use the tool id itself as their summary.
    let header = if header == name && (tool_label(name) == name || name == "ask_user") {
        ""
    } else {
        header
    };
    let suffix = if name == "ask_user" && status == ToolStatus::Running {
        None
    } else {
        status_suffix_span(status)
    };
    let suffix_cols = suffix
        .as_ref()
        .map(|span| display_cols(&span.text))
        .unwrap_or(0);
    let mut header = header.to_string();
    if name == "grep" && collapsed && !header.is_empty() {
        let prefix = format!("◆ {}", tool_label(name));
        let summary_budget = width.saturating_sub(
            display_cols(&prefix)
                .saturating_add(2)
                .saturating_add(suffix_cols),
        );
        header = compact_search_summary(&header, summary_budget, status == ToolStatus::Failed);
    }
    let mut spans = vec![indicator_span(), md_plain(" "), verb_span(name)];
    if !header.is_empty() {
        spans.push(md_plain("  "));
        spans.extend(header_detail_spans(name, &header, status));
    }
    if let Some(suffix) = suffix {
        spans.push(suffix);
    }
    spans
}

fn header_detail_spans(name: &str, header: &str, status: ToolStatus) -> Vec<MdSpan> {
    match name {
        "read_file" | "list_dir" | "write_file" => split_path_and_detail(header),
        "grep" => split_search_summary(header, status == ToolStatus::Failed),
        _ => vec![md_plain(header)],
    }
}

fn split_path_and_detail(header: &str) -> Vec<MdSpan> {
    if let Some((path, suffix)) = header.rsplit_once(" (") {
        vec![
            md_role(path, SpanRole::ToolPath),
            md_role(format!(" ({suffix}"), SpanRole::ToolAuxiliary),
        ]
    } else if header.is_empty() {
        Vec::new()
    } else {
        vec![md_role(header, SpanRole::ToolPath)]
    }
}

fn split_search_summary(header: &str, failed: bool) -> Vec<MdSpan> {
    let (body, result_suffix) = split_search_suffix(header, failed);
    let mut spans = Vec::new();
    if let Some((pattern, location)) = body.rsplit_once(" in ") {
        spans.push(md_role(pattern, SpanRole::ToolString));
        spans.push(md_plain(" in "));
        spans.push(md_role(location, SpanRole::ToolPath));
    } else if !body.is_empty() {
        spans.push(md_role(body, SpanRole::ToolString));
    }
    if !result_suffix.is_empty() {
        spans.push(md_role(result_suffix, SpanRole::ToolAuxiliary));
    }
    spans
}

fn bold_header_span(text: &str) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle {
            role: SpanRole::Plain,
            bold: true,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn thought_header_spans(live: bool, duration: Option<std::time::Duration>) -> Vec<MdSpan> {
    let mut spans = vec![indicator_span(), md_plain(" ")];
    if live {
        spans.push(bold_header_span("Thinking…"));
    } else if let Some(d) = duration {
        spans.push(bold_header_span("Thought"));
        spans.push(md_role(
            format!(" for {}", format_thought(d)),
            SpanRole::ToolAuxiliary,
        ));
    } else {
        spans.push(bold_header_span("Thought"));
    }
    spans
}

fn thought_rail(indent: u8) -> ToolFrame {
    tool_frame(ToolStatus::Ok, indent)
}

fn painted_thought(
    text: Option<&str>,
    duration: Option<std::time::Duration>,
    live: bool,
    collapsed: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let mut lines = wrap_span_rows(
        &thought_header_spans(live, duration),
        width,
        LineStyle::ToolHeader(ToolStatus::Ok),
        true,
    );
    if collapsed {
        return lines;
    }
    lines.extend(framed_thought_body(text, duration, live, width));
    lines
}

fn framed_thought_body(
    text: Option<&str>,
    duration: Option<std::time::Duration>,
    live: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let frame = thought_rail(BODY_RAIL_INDENT);
    let body_width = width.saturating_sub(frame.cols()).max(1);
    let mut lines = painted_thought_body(text, duration, live, body_width);
    apply_frame_to_lines(&mut lines, frame);
    lines.insert(0, tool_output_spacer(thought_rail(0)));
    lines
}

fn painted_thought_body(
    text: Option<&str>,
    _duration: Option<std::time::Duration>,
    _live: bool,
    width: usize,
) -> Vec<PaintedLine> {
    match text {
        Some(body) if !body.is_empty() => {
            wrap_plain(body, width, dim_style(), LineStyle::Plain, Some(0), true)
        }
        _ => wrap_plain(
            "Thought details unavailable",
            width,
            dim_style(),
            LineStyle::Plain,
            Some(0),
            false,
        ),
    }
}

fn subagent_row_header(status: tools::AgentStatus) -> HeaderPresentation {
    let running = matches!(
        status,
        tools::AgentStatus::PendingInit | tools::AgentStatus::Running
    );
    let colored = running
        || matches!(
            status,
            tools::AgentStatus::Completed
                | tools::AgentStatus::Errored
                | tools::AgentStatus::Shutdown
        );
    HeaderPresentation {
        expanded: false,
        group: false,
        status_diamond: colored,
        pulse_diamond: running,
        keep_expanded_bright: false,
    }
}

fn subagent_wait_header(phase: SubagentWaitPhase) -> HeaderPresentation {
    let waiting = phase == SubagentWaitPhase::Waiting;
    HeaderPresentation {
        expanded: false,
        group: false,
        status_diamond: waiting,
        pulse_diamond: waiting,
        keep_expanded_bright: false,
    }
}

fn painted_agent_message(
    sender: &str,
    body: &str,
    report_lines: &[String],
    collapsed: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let marker = if collapsed { "›" } else { "⌄" };
    let prefix = "Message from @";
    let budget = width.saturating_sub(2 + display_cols(prefix));
    let spans = vec![
        md_role(marker, SpanRole::AgentReplyIndicator),
        md_plain(" "),
        md_plain(prefix),
        md_role(truncate_middle(sender, budget), SpanRole::AgentLabel),
    ];
    let mut lines = painted_single_header(spans, ToolStatus::Ok, width);
    // The reply can be folded or contain arbitrary Markdown. Keep host facts
    // visible and outside its Markdown parser in either state.
    let frame = tool_frame(ToolStatus::Ok, BODY_RAIL_INDENT);
    let body_width = width.saturating_sub(frame.cols()).max(1);
    let mut rows = Vec::new();
    for line in report_lines {
        rows.extend(wrap_plain(
            line,
            body_width,
            SpanStyle::default(),
            LineStyle::System(SystemKind::Info),
            None,
            false,
        ));
    }
    if !collapsed && !body.is_empty() {
        rows.extend(painted_assistant(body, None, body_width, false));
    }
    apply_frame_to_lines(&mut rows, frame);
    lines.extend(rows);
    lines
}

const MIN_TASK_COLS: usize = 6;
const AGENT_TITLE_OVERHEAD: usize = "Agent \"\"".len();

fn subagent_title(task: &str, width: usize) -> String {
    let task_cols = display_cols(task);
    let name_cols = width.saturating_sub(AGENT_TITLE_OVERHEAD);
    if name_cols >= task_cols.min(MIN_TASK_COLS) {
        return format!(r#"Agent "{}""#, truncate_middle(task, name_cols));
    }
    // On very narrow terminals, common prefixes like "reviewer-" are
    // less useful than the suffix that distinguishes the tasks.
    if task_cols <= width || width <= 1 {
        take_suffix_cols(task, width).to_string()
    } else {
        format!("…{}", take_suffix_cols(task, width - 1))
    }
}

pub(super) fn painted_subagent_row(
    entry: &TranscriptEntry,
    width: usize,
    now: chrono::DateTime<chrono::Local>,
) -> Vec<PaintedLine> {
    use tools::AgentStatus::*;
    let TranscriptEntry::SubagentRow {
        agent_id,
        status,
        waiting_for_approval,
        activity_name,
        activity_summary,
        segment_started_at,
        elapsed,
        follow_up,
        ..
    } = entry
    else {
        return Vec::new();
    };
    let state = subagent_status_word(*status, *waiting_for_approval);
    let (icon, tool_status) = match status {
        PendingInit | Running if *waiting_for_approval => ("◆", ToolStatus::Running),
        PendingInit => ("◇", ToolStatus::Running),
        Running => ("⠋", ToolStatus::Running),
        Completed => ("◈", ToolStatus::Ok),
        Errored | Shutdown => ("◈", ToolStatus::Failed),
        Interrupted => ("◇", ToolStatus::Ok),
    };
    let title = subagent_task_name(agent_id).unwrap_or("task");
    let duration = if *status == Running {
        super::transcript::elapsed_since(segment_started_at, now)
    } else {
        *elapsed
    };
    let time = duration
        .map(|value| format!(" · {}", format_worked(value)))
        .unwrap_or_default();
    let budget = width.saturating_sub(display_cols(icon) + 2 + display_cols(state));
    let time = if budget >= AGENT_TITLE_OVERHEAD + display_cols(&time) + display_cols(title).min(10)
    {
        &time[..]
    } else {
        ""
    };
    let title = subagent_title(title, budget.saturating_sub(display_cols(time)));
    let label = if title.is_empty() {
        state.to_string()
    } else {
        format!("{title} {state}")
    };
    let mut remaining = width.saturating_sub(2 + display_cols(&label) + display_cols(time));
    let mut spans = vec![
        md_role(icon, SpanRole::AgentIndicator),
        md_plain(" "),
        md_role(label, SpanRole::AgentLabel),
    ];
    if !time.is_empty() {
        spans.push(md_role(time, SpanRole::ToolAuxiliary));
    }
    if !status_is_terminal(*status) && !waiting_for_approval {
        let delivery = subagent_delivery_text(*status, *follow_up)
            .map(|mode| format!("  · {mode}"))
            .unwrap_or_default();
        if let Some(activity) = subagent_activity_text(
            Some(agent_id),
            activity_name.as_deref(),
            activity_summary.as_deref(),
        ) {
            let text = truncate_ellipsis(
                &activity,
                remaining
                    .saturating_sub(4 + display_cols(&delivery))
                    .min(48),
            );
            if !text.is_empty() {
                remaining = remaining.saturating_sub(4 + display_cols(&text));
                spans.push(md_plain(format!("  · {text}")));
            }
        }
        if !delivery.is_empty() && display_cols(&delivery) <= remaining {
            spans.push(md_role(delivery, SpanRole::ToolAuxiliary));
        }
    }
    painted_single_header(spans, tool_status, width)
}

fn painted_subagent_wait(phase: SubagentWaitPhase, width: usize) -> Vec<PaintedLine> {
    let (text, role, status) = match phase {
        SubagentWaitPhase::Waiting => (
            "Waiting for agents",
            SpanRole::ToolRunning,
            ToolStatus::Running,
        ),
        SubagentWaitPhase::Finished => ("Wait finished", SpanRole::Plain, ToolStatus::Ok),
        SubagentWaitPhase::TimedOut => ("Wait timed out", SpanRole::Plain, ToolStatus::Ok),
        SubagentWaitPhase::Interrupted => {
            ("Wait interrupted", SpanRole::ToolAuxiliary, ToolStatus::Ok)
        }
    };
    painted_single_header(
        vec![indicator_span(), md_plain(" "), md_role(text, role)],
        status,
        width,
    )
}

fn painted_subagent_failure(
    kind: SubagentToolKind,
    task_name: Option<&str>,
    reason: &str,
    detail: &str,
    collapsed: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let budget = width.saturating_sub(display_cols("◈ ") + display_cols(" failed"));
    let separator = display_cols(" · ");
    let reason_cols = display_cols(reason);
    let min_preview = separator + reason_cols.min(6);
    let head_label = match (task_name, kind) {
        (Some(task), _) => {
            // Reserve a readable preview without sacrificing the task suffix.
            let spare = budget.saturating_sub(display_cols(task).min(MIN_TASK_COLS));
            let preview = if !reason.is_empty() && spare >= min_preview {
                spare.min(separator + reason_cols.min(12))
            } else {
                0
            };
            subagent_title(task, budget - preview)
        }
        (None, SubagentToolKind::Wait) => {
            if budget >= display_cols("Agent wait") {
                "Agent wait".to_string()
            } else if budget >= display_cols("Agent") {
                "Agent".to_string()
            } else {
                String::new()
            }
        }
        (None, _) => {
            if budget >= display_cols("Agent") {
                "Agent".to_string()
            } else {
                String::new()
            }
        }
    };
    let mut spans = vec![md_role("◈", SpanRole::AgentIndicator)];
    if !head_label.is_empty() {
        spans.push(md_plain(" "));
        spans.push(md_role(&head_label, SpanRole::AgentLabel));
        spans.push(md_role(" failed", SpanRole::ToolFailed));
    } else {
        spans.push(md_role(" failed", SpanRole::ToolFailed));
    }
    let remaining = budget.saturating_sub(display_cols(&head_label));
    if !reason.is_empty() && remaining >= min_preview {
        let short = truncate_ellipsis(reason, remaining - separator);
        if !short.is_empty() {
            spans.push(md_role(format!(" · {short}"), SpanRole::ToolAuxiliary));
        }
    }
    let mut lines = painted_single_header(spans, ToolStatus::Failed, width);
    if !collapsed && !detail.is_empty() {
        let frame = tool_frame(ToolStatus::Failed, BODY_RAIL_INDENT);
        let body_width = width.saturating_sub(frame.cols()).max(1);
        let mut rows = wrap_plain(
            detail,
            body_width,
            dim_style(),
            LineStyle::Plain,
            Some(0),
            true,
        );
        apply_frame_to_lines(&mut rows, frame);
        lines.push(tool_output_spacer(tool_frame(ToolStatus::Failed, 0)));
        lines.extend(rows);
    }
    lines
}

pub(super) fn subagent_activity_text(
    owner: Option<&str>,
    name: Option<&str>,
    summary: Option<&str>,
) -> Option<String> {
    let name = name.filter(|name| !name.is_empty())?;
    if let Some(action) = subagent_action_for(owner, name, summary.unwrap_or_default()) {
        return Some(action);
    }
    Some(tool_activity_text(name, summary?))
}

pub(super) fn tool_activity_text(name: &str, summary: &str) -> String {
    let summary = sanitize_user_visible(summary.lines().next().unwrap_or_default().trim());
    let label = tool_label(name);
    // Snapshots have no ExecuteDisplay to distinguish a description from a command.
    // Keep the full first line when it already includes the action.
    match name {
        "todo_write" => "Updating todos…".into(),
        "bash" if bash_description_detail(&summary).is_some() => summary,
        "load_skill" if summary.starts_with("Skill ") => {
            summary.split_whitespace().collect::<Vec<_>>().join(" ")
        }
        "ask_user" if summary == name => label.into(),
        _ if label == name && summary.starts_with("MCP · ") => summary,
        _ if summary.is_empty() || (label == name && summary == name) => label.into(),
        // A path or query can legitimately start with the verb. Preserve the argument.
        _ if summary
            .strip_prefix(label)
            .is_some_and(|rest| rest.starts_with(' ')) =>
        {
            format!("{label} · {summary}")
        }
        _ => format!("{label} {summary}"),
    }
}

pub(super) fn subagent_status_word(
    status: tools::AgentStatus,
    waiting_for_approval: bool,
) -> &'static str {
    use tools::AgentStatus::*;
    match status {
        PendingInit | Running if waiting_for_approval => "waiting for approval",
        PendingInit => "starting",
        Running => "running",
        Completed => "completed",
        Errored => "failed",
        Interrupted => "interrupted",
        Shutdown => "shutdown",
    }
}

fn subagent_delivery_text(
    status: tools::AgentStatus,
    follow_up: Option<tools::AgentMessageMode>,
) -> Option<&'static str> {
    if status_is_terminal(status) {
        return None;
    }
    match follow_up {
        Some(tools::AgentMessageMode::Steer) => Some("steer"),
        Some(tools::AgentMessageMode::Queue) => Some("queue"),
        Some(tools::AgentMessageMode::Note) | None => None,
    }
}

fn wrap_plain(
    text: &str,
    width: usize,
    style: SpanStyle,
    line_style: LineStyle,
    source_base: Option<u64>,
    selectable: bool,
) -> Vec<PaintedLine> {
    let source_range = source_base.map(|base| base..base + text.len() as u64);
    let span = MdSpan {
        text: text.to_string(),
        style,
        source_range,
    };
    wrap_span_rows(&[span], width, line_style, selectable)
}

fn wrap_span_rows(
    spans: &[MdSpan],
    width: usize,
    line_style: LineStyle,
    selectable: bool,
) -> Vec<PaintedLine> {
    wrap_span_rows_indented(spans, width, line_style, selectable, 0, false)
}

fn wrap_span_rows_indented(
    spans: &[MdSpan],
    width: usize,
    line_style: LineStyle,
    selectable: bool,
    hanging_indent: usize,
    preserve_whitespace: bool,
) -> Vec<PaintedLine> {
    let rows = if spans.iter().all(|s| s.text.is_empty()) {
        vec![WrappedRow {
            spans: spans.to_vec(),
            joiner: SelectionJoiner::Boundary,
        }]
    } else {
        let wrapped = wrap_spans_with_options(
            spans,
            WrapOptions {
                width,
                hanging_indent,
                preserve_whitespace,
            },
        );
        if wrapped.is_empty() {
            vec![WrappedRow {
                spans: spans.to_vec(),
                joiner: SelectionJoiner::Boundary,
            }]
        } else {
            wrapped
        }
    };
    rows.into_iter()
        .map(|row| {
            let joiner = row.joiner;
            let spans: Vec<PaintedSpan> = row.spans.into_iter().map(PaintedSpan::from).collect();
            let mut line = painted_line(spans, line_style);
            if selectable {
                line.selectable = selectable_from_painted(&line.spans, 0, joiner);
            }
            line
        })
        .collect()
}

fn painted_line(spans: Vec<PaintedSpan>, style: LineStyle) -> PaintedLine {
    let anchor = infer_anchor(style, &spans);
    PaintedLine {
        spans,
        timestamp: None,
        style,
        anchor,
        anchor_entry_id: None,
        selectable: None,
        copy_omit: Vec::new(),
        frame: ToolFrame::None,
        background: None,
        target: None,
        header: None,
    }
}

fn normalize_entry_selection_joiners(lines: &mut [PaintedLine]) {
    let mut first = true;
    for selectable in lines.iter_mut().filter_map(|line| line.selectable.as_mut()) {
        if first {
            selectable.joiner = SelectionJoiner::Boundary;
            first = false;
        } else if selectable.joiner == SelectionJoiner::Boundary {
            selectable.joiner = SelectionJoiner::Newline;
        }
    }
}

fn infer_anchor(style: LineStyle, spans: &[PaintedSpan]) -> AnchorPoint {
    if matches!(style, LineStyle::ToolHeader(_)) {
        return AnchorPoint::Header;
    }
    let region = match style {
        LineStyle::ToolOutput => ContentRegion::ToolOutput,
        _ => ContentRegion::Body,
    };
    if let Some(source_offset) = spans
        .iter()
        .filter_map(|span| span.source_range.as_ref().map(|range| range.start))
        .min()
    {
        return AnchorPoint::Content {
            region,
            source_offset,
        };
    }
    match style {
        LineStyle::ToolOutput => {
            if spans.iter().any(|span| !span.text.is_empty()) {
                AnchorPoint::Content {
                    region: ContentRegion::ToolOutput,
                    source_offset: 0,
                }
            } else {
                AnchorPoint::Header
            }
        }
        LineStyle::User | LineStyle::Heading => AnchorPoint::Content {
            region: ContentRegion::Body,
            source_offset: 0,
        },
        _ => AnchorPoint::Header,
    }
}

fn compact_search_summary(summary: &str, max_cols: usize, failed: bool) -> String {
    if display_cols(summary) <= max_cols {
        return summary.to_string();
    }
    let (body, result_suffix) = split_search_suffix(summary, failed);
    let result_width = display_cols(result_suffix);
    if let Some((pattern, location)) = body.rsplit_once(" in ") {
        let separator = " in ";
        let fixed = display_cols(separator).saturating_add(result_width);
        if fixed >= max_cols {
            return truncate_middle(summary, max_cols);
        }
        let content_budget = max_cols - fixed;
        let pattern_min = display_cols(pattern)
            .min(12)
            .min(content_budget.saturating_sub(1));
        let location_width = display_cols(location);
        let (pattern_budget, location_budget) =
            if location_width <= content_budget.saturating_sub(pattern_min) {
                (content_budget - location_width, location_width)
            } else {
                (pattern_min, content_budget.saturating_sub(pattern_min))
            };
        return format!(
            "{}{separator}{}{}",
            truncate_middle(pattern, pattern_budget),
            truncate_middle(location, location_budget),
            result_suffix
        );
    }

    if result_width >= max_cols {
        truncate_middle(summary, max_cols)
    } else {
        format!(
            "{}{}",
            truncate_middle(body, max_cols - result_width),
            result_suffix
        )
    }
}

fn split_match_suffix(summary: &str) -> (&str, &str) {
    let Some(index) = summary.rfind(" (") else {
        return (summary, "");
    };
    let suffix = &summary[index..];
    let count = suffix
        .strip_prefix(" (")
        .and_then(|suffix| suffix.strip_suffix(')'))
        .and_then(|suffix| suffix.strip_suffix(" matches"))
        .or_else(|| {
            suffix
                .strip_prefix(" (")
                .and_then(|suffix| suffix.strip_suffix(')'))
                .and_then(|suffix| suffix.strip_suffix(" match"))
        });
    if count.is_some_and(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())) {
        (&summary[..index], suffix)
    } else {
        (summary, "")
    }
}

fn split_search_suffix(summary: &str, failed: bool) -> (&str, &str) {
    let (body, matched) = split_match_suffix(summary);
    if !matched.is_empty() || !failed || !summary.ends_with(')') {
        return (body, matched);
    }
    let Some(index) = summary.rfind(" (") else {
        return (summary, "");
    };
    let prefix = &summary[..index];
    if prefix.ends_with('"') || prefix.contains(" in ") || !prefix.starts_with('"') {
        (prefix, &summary[index..])
    } else {
        (summary, "")
    }
}

fn read_header(
    summary: &str,
    display: Option<&ToolDisplayData>,
    collapsed: bool,
    cwd: Option<&Path>,
) -> String {
    if let Some(ToolDisplayData::Read(read)) = display {
        return format!(
            "{} {}",
            file_header_path(&read.path, collapsed, cwd),
            super::tool_renderers::read_range_text(read)
        );
    }
    let (path, suffix) = summary
        .rsplit_once(" (")
        .map_or((summary, ""), |(path, suffix)| (path, suffix));
    let path = file_header_path(path, collapsed, cwd);
    if suffix.is_empty() {
        path
    } else {
        format!("{path} ({suffix}")
    }
}

fn file_header_path(path: &str, collapsed: bool, cwd: Option<&Path>) -> String {
    if collapsed {
        let path = tools::terminal_file_path(None, path);
        path.rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(&path)
            .to_string()
    } else {
        tools::terminal_file_path(cwd, path)
    }
}

pub(crate) fn tool_label(name: &str) -> &str {
    match name {
        "read_file" => "Read",
        "list_dir" => "List",
        "grep" => "Search",
        "write_file" => "Write",
        "edit_file" => "Edit",
        "bash" => "Run",
        "get_task_output" => "Wait",
        "kill_task" => "Kill",
        "todo_write" => "Todos",
        "ask_user" => "Ask user",
        "load_skill" => "Skill",
        "tool_search" => "Tool Search",
        "tool_call" => "Tool Call",
        "spawn_agent" => "Agent",
        "send_agent_message" => "Agent",
        "wait_agent" => "Wait",
        "interrupt_agent" => "Agent",
        "list_agents" => "Agent",
        _ => name,
    }
}

fn edit_header_display<'a>(
    name: &str,
    display: Option<&'a ToolDisplayData>,
) -> Option<&'a EditDisplay> {
    match display {
        Some(ToolDisplayData::Edit(edit)) if name == "edit_file" || !edit.hunks.is_empty() => {
            Some(edit)
        }
        _ => None,
    }
}

fn completed_update(name: &str, edit: &EditDisplay, status: ToolStatus) -> bool {
    matches!(name, "edit_file" | "write_file")
        && status == ToolStatus::Ok
        && edit.kind == EditKind::Update
        && !edit.hunks.is_empty()
        && edit.preview.is_none()
        && !edit.prior_existence_unknown
}

fn collapsed_edit_path(path: &str, budget: usize) -> String {
    let mut cols = display_cols(path);
    if cols <= budget {
        return path.to_owned();
    }
    let mut tail = path;
    while let Some((parent, rest)) = tail.split_once('/') {
        cols = cols.saturating_sub(display_cols(parent) + 1);
        tail = rest;
        // With no parent left, show the basename without an orphaned ellipsis.
        if cols + 2 <= budget && tail.contains('/') {
            return format!("…/{tail}");
        }
    }
    truncate_middle(tail, budget)
}

fn painted_edit_header(
    name: &str,
    edit: &EditDisplay,
    status: ToolStatus,
    collapsed: bool,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    let suffix = status_suffix_span(status);
    let update = completed_update(name, edit, status);
    let basename_only =
        collapsed && (!update || (Path::new(&edit.path).is_absolute() && cwd.is_none()));
    let path = file_header_path(&edit.path, basename_only, cwd);
    let prefix_cols = display_cols(&format!("◆ {}  ", tool_label(name)));
    let available = width
        .saturating_sub(prefix_cols + suffix.as_ref().map_or(0, |span| display_cols(&span.text)));
    let added = format!("+{}", edit.additions);
    let deleted = format!("-{}", edit.deletions);
    let stat_cols = added.len() + 1 + deleted.len();
    let counts = if update {
        let required = if collapsed {
            path.rsplit('/').next().unwrap_or(&path)
        } else {
            &path
        };
        display_cols(required) + 2 + stat_cols <= available
    } else {
        // Older collapsed records keep their original inline counts.
        collapsed
            && edit.kind == EditKind::Update
            && edit.preview.is_none()
            && status == ToolStatus::Ok
    };
    let budget = if counts {
        available.saturating_sub(2 + stat_cols)
    } else {
        available
    };
    let path = if !collapsed {
        path
    } else if update {
        collapsed_edit_path(&path, budget)
    } else {
        truncate_middle(&path, budget)
    };
    let aligned = update && counts;
    let padding = if aligned {
        budget.saturating_sub(display_cols(&path))
    } else {
        0
    };
    let leading = vec![
        indicator_span(),
        md_plain(" "),
        verb_span(name),
        md_plain("  "),
        md_role(path, SpanRole::ToolPath),
    ];
    let mut trailing = Vec::new();
    if counts {
        trailing.push(md_plain(" ".repeat(2 + padding)));
        trailing.push(md_role(added, SpanRole::ToolDiffInsert));
        trailing.push(md_plain("/"));
        trailing.push(md_role(deleted, SpanRole::ToolDiffDelete));
    }
    trailing.extend(suffix);
    if !collapsed && !aligned {
        return wrap_header_keeping_trailing(leading, trailing, width, status);
    }
    let spans: Vec<MdSpan> = leading.into_iter().chain(trailing).collect();
    let mut rows = painted_single_header(spans, status, width);
    if aligned {
        // Count from the end: selectable text excludes the indicator and paths can be UTF-8.
        let header = &mut rows[0];
        if let Some(text) = &header.selectable {
            let end = text.text.len();
            if !collapsed {
                header.copy_omit.push(end - stat_cols - padding - 2..end);
            } else if padding > 0 {
                header
                    .copy_omit
                    .push(end - stat_cols - padding..end - stat_cols);
            }
        }
    }
    rows
}

fn split_trailing_status(mut spans: Vec<MdSpan>) -> (Vec<MdSpan>, Vec<MdSpan>) {
    let mut trailing = Vec::new();
    while spans.last().is_some_and(|span| {
        matches!(
            span.style.role,
            SpanRole::ToolRunning | SpanRole::ToolFailed
        )
    }) {
        trailing.insert(0, spans.pop().unwrap());
    }
    (spans, trailing)
}

fn wrap_header_keeping_trailing(
    leading: Vec<MdSpan>,
    trailing: Vec<MdSpan>,
    width: usize,
    status: ToolStatus,
) -> Vec<PaintedLine> {
    let reserved = trailing
        .iter()
        .map(|span| display_cols(&span.text))
        .sum::<usize>();
    let wrap_width = width.saturating_sub(reserved).max(1);
    let mut rows = wrap_span_rows(&leading, wrap_width, LineStyle::ToolHeader(status), true);
    if rows.is_empty() {
        rows.push(painted_line(Vec::new(), LineStyle::ToolHeader(status)));
    }
    if let Some(first) = rows.first_mut() {
        first
            .spans
            .extend(trailing.into_iter().map(PaintedSpan::from));
        let joiner = first
            .selectable
            .as_ref()
            .map(|selectable| selectable.joiner)
            .unwrap_or(SelectionJoiner::Boundary);
        first.selectable = selectable_from_painted(&first.spans, 0, joiner);
    }
    rows
}

fn painted_tool_status_header(
    name: &str,
    header: &str,
    status: ToolStatus,
    collapsed: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let prefix = if header.is_empty() {
        format!("◆ {}", tool_label(name))
    } else {
        format!("◆ {}  ", tool_label(name))
    };
    // Bash omits ordinary running/failed labels, but review needs an explicit state.
    let suffix = if matches!(status, ToolStatus::AwaitingApproval | ToolStatus::Denied) {
        status_suffix_span(status)
    } else {
        None
    };
    let reserved =
        display_cols(&prefix) + suffix.as_ref().map_or(0, |span| display_cols(&span.text));
    let body = if collapsed {
        truncate_middle(header, width.saturating_sub(reserved))
    } else {
        header.to_string()
    };
    let indicator = if name == "bash" && status == ToolStatus::Failed {
        md_role("!", SpanRole::ToolIndicator)
    } else {
        indicator_span()
    };
    let mut leading = vec![indicator, md_plain(" "), verb_span(name)];
    if !body.is_empty() {
        leading.push(md_plain("  "));
        leading.push(md_plain(body));
    }
    if collapsed {
        leading.extend(suffix);
        painted_single_header(leading, status, width)
    } else {
        wrap_header_keeping_trailing(leading, suffix.into_iter().collect(), width, status)
    }
}

// Match a whole verb only. The card supplies it, while an activity line keeps
// the original wording because snapshots do not distinguish commands from titles.
fn bash_description_detail(title: &str) -> Option<&str> {
    let title = title.trim();
    let (verb, rest) = title.split_at_checked(3)?;
    (verb.eq_ignore_ascii_case("run") && (rest.is_empty() || rest.starts_with(char::is_whitespace)))
        .then(|| rest.trim_start())
}

fn split_tool_header<'a>(
    name: &str,
    summary: &'a str,
    display: Option<&ToolDisplayData>,
) -> (&'a str, Option<&'a str>) {
    if name != "bash" {
        return (summary, None);
    }
    let header = summary.lines().next().unwrap_or(summary);
    if let Some(ToolDisplayData::Execute(exec)) = display {
        if !exec.command.is_empty() {
            // ExecuteDisplay stores a UTF-8-safe prefix for long commands.
            let raw = exec.command == summary
                || (summary.len() > tools::MAX_DISPLAY_BYTES
                    && exec.command
                        == tools::clamp_display_text(summary, tools::MAX_DISPLAY_BYTES));
            let title = if raw {
                header
            } else {
                bash_description_detail(header).unwrap_or(header)
            };
            return (title, None);
        }
    }
    if let Some((title, command)) = summary.split_once("\n$ ") {
        if !title.is_empty() && !command.is_empty() {
            return (
                bash_description_detail(header).unwrap_or(header),
                Some(command),
            );
        }
    }
    if header.len() < summary.len() {
        (header, Some(summary))
    } else {
        (header, None)
    }
}

/// Drop the trailing `exit: 0` that bash prompt_text appends on success.
/// Success is implied by the header; keep nonzero / signal outcomes visible.
pub(crate) fn bash_display_output(output: &str) -> &str {
    let body = output.strip_suffix('\n').unwrap_or(output);
    let Some((rest, last)) = body.rsplit_once('\n') else {
        return if body == "exit: 0" { "" } else { output };
    };
    if last != "exit: 0" {
        return output;
    }
    rest.strip_suffix('\n').unwrap_or(rest)
}

pub(crate) fn prepare_tool_display_output<'a>(
    name: &str,
    output: &'a str,
    cwd: Option<&Path>,
) -> Cow<'a, str> {
    match name {
        "grep" => cwd.map_or(Cow::Borrowed(output), |cwd| {
            Cow::Owned(display_search_output(output, cwd))
        }),
        "bash" => Cow::Borrowed(bash_display_output(output)),
        _ => Cow::Borrowed(output),
    }
}

fn logical_line_has_command_prompt(line: &ToolLogicalLine) -> bool {
    line.spans
        .iter()
        .any(|span| span.style.role == SpanRole::ToolPrompt && span.text == "$ ")
}

fn logical_line_is_framed_blank(line: &ToolLogicalLine) -> bool {
    !line.auxiliary && line.spans.iter().all(|span| span.text.is_empty())
}

pub(crate) fn wrap_logical_line(line: &ToolLogicalLine, width: usize) -> Vec<WrappedRow> {
    wrap_logical_line_with_whitespace(line, width, false)
}

fn wrap_logical_line_with_whitespace(
    line: &ToolLogicalLine,
    width: usize,
    preserve_whitespace: bool,
) -> Vec<WrappedRow> {
    if line.spans.iter().all(|span| span.text.is_empty()) {
        return vec![WrappedRow {
            spans: line.spans.clone(),
            joiner: line.joiner,
        }];
    }
    let wrapped = wrap_spans_with_options(
        &line.spans,
        WrapOptions {
            width,
            hanging_indent: line.hanging_indent,
            preserve_whitespace,
        },
    );
    if wrapped.is_empty() {
        vec![WrappedRow {
            spans: line.spans.clone(),
            joiner: line.joiner,
        }]
    } else {
        let mut wrapped = wrapped;
        if let Some(first) = wrapped.first_mut() {
            first.joiner = line.joiner;
        }
        wrapped
    }
}

struct ToolOutputOptions {
    frame: ToolFrame,
    clip: bool,
}

#[allow(clippy::too_many_arguments)]
fn painted_tool(
    name: &str,
    summary: &str,
    output: &str,
    output_base_offset: u64,
    output_truncated: bool,
    status: ToolStatus,
    display: Option<&ToolDisplayData>,
    context: RenderContext<'_>,
) -> Vec<PaintedLine> {
    let RenderContext { width, cwd } = context;
    let (header, _) = split_tool_header(name, summary, display);
    let header = if name == "read_file" {
        read_header(header, display, false, cwd)
    } else {
        header.to_string()
    };
    let body_frame = tool_frame(status, BODY_RAIL_INDENT);
    let mut lines = if let Some(edit) = edit_header_display(name, display) {
        painted_edit_header(name, edit, status, false, width, cwd)
    } else if let Some(mcp_header) = mcp_header_text(summary, display, status) {
        painted_mcp_header(&mcp_header, status, width)
    } else if let Some((name, caption)) = skill_header_parts(summary, display, status) {
        painted_skill_header(&name, &caption, status, width)
    } else if name == "bash" {
        painted_tool_status_header(name, &header, status, false, width)
    } else {
        let spans = tool_header_spans(name, &header, status, width, false);
        let (leading, trailing) = split_trailing_status(spans);
        wrap_header_keeping_trailing(leading, trailing, width, status)
    };
    lines.extend(paint_tool_output(
        name,
        summary,
        output,
        output_base_offset,
        output_truncated,
        status,
        display,
        context,
        ToolOutputOptions {
            frame: body_frame,
            clip: clips_tool_output(name, display),
        },
    ));
    lines
}

fn clips_tool_output(name: &str, display: Option<&ToolDisplayData>) -> bool {
    if matches!(display, Some(ToolDisplayData::Edit(edit)) if !edit.hunks.is_empty()) {
        return false;
    }
    if matches!(
        display,
        Some(ToolDisplayData::Mcp(_)) | Some(ToolDisplayData::Skill(_))
    ) {
        return false;
    }
    !matches!(name, "list_dir" | "read_file" | "grep")
}

fn mcp_header_text(
    summary: &str,
    display: Option<&ToolDisplayData>,
    status: ToolStatus,
) -> Option<String> {
    let ToolDisplayData::Mcp(mcp) = display? else {
        return None;
    };
    if status == ToolStatus::AwaitingApproval {
        return Some(tools::mcp_header_summary(
            &mcp.server,
            &mcp.tool,
            "awaiting approval",
        ));
    }
    if !summary.is_empty() {
        return Some(summary.to_string());
    }
    Some(format!("MCP · {} / {}", mcp.server, mcp.tool))
}

fn skill_header_parts(
    summary: &str,
    display: Option<&ToolDisplayData>,
    status: ToolStatus,
) -> Option<(String, String)> {
    let name = match display {
        Some(ToolDisplayData::Skill(skill)) => skill.name.clone(),
        _ => return None,
    };
    let caption = match status {
        ToolStatus::AwaitingApproval => "awaiting approval".into(),
        ToolStatus::Denied => skill_status_label(InvocationOutcome::Denied).into(),
        ToolStatus::Ok => String::new(),
        ToolStatus::Running => SKILL_STATUS_LOADING.to_string(),
        ToolStatus::Failed => skill_failed_caption(summary),
    };
    Some((name, caption))
}

fn skill_failed_caption(summary: &str) -> String {
    for outcome in [
        InvocationOutcome::Denied,
        InvocationOutcome::Cancelled,
        InvocationOutcome::TimedOut,
        InvocationOutcome::Skipped,
        InvocationOutcome::Failed,
    ] {
        let label = skill_status_label(outcome);
        if summary.ends_with(label) {
            return label.to_string();
        }
    }
    skill_status_label(InvocationOutcome::Failed).to_string()
}

fn painted_skill_header(
    name: &str,
    caption: &str,
    status: ToolStatus,
    width: usize,
) -> Vec<PaintedLine> {
    let mut spans = vec![
        indicator_span(),
        md_plain(" "),
        MdSpan {
            text: "Skill  ".into(),
            style: SpanStyle {
                bold: true,
                ..SpanStyle::default()
            },
            source_range: None,
        },
        md_role(name, SpanRole::ToolPath),
    ];
    if !caption.is_empty() {
        spans.push(md_role(format!("  {caption}"), SpanRole::ToolAuxiliary));
    }
    painted_single_header(spans, status, width)
}

const USER_GUTTER_COLS: usize = 2;
const WIDE_TIMESTAMP_COLUMNS: usize = 60;

fn message_wrap_width(width: usize, time: Option<&str>) -> usize {
    if width >= WIDE_TIMESTAMP_COLUMNS && time.is_some() {
        content_width(width)
    } else {
        width
    }
}

fn painted_user(text: &str, time: Option<&str>, width: usize) -> Vec<PaintedLine> {
    let visible = sanitize_user_visible(text);
    let inner = message_wrap_width(width, time);
    let gutter = if inner >= USER_GUTTER_COLS {
        USER_GUTTER_COLS
    } else {
        0
    };
    let wrap_w = inner.saturating_sub(gutter).max(1);
    let mut lines = wrap_plain(
        &visible,
        wrap_w,
        SpanStyle::default(),
        LineStyle::User,
        Some(0),
        true,
    );
    if gutter > 0 {
        prefix_user_lines(&mut lines);
    }
    apply_timestamp(&mut lines, time, width);
    lines
}

fn prefix_user_lines(lines: &mut [PaintedLine]) {
    for (index, line) in lines.iter_mut().enumerate() {
        let joiner = line.selectable.as_ref().map(|sel| sel.joiner);
        line.spans.insert(0, user_gutter_span(index == 0));
        if let Some(joiner) = joiner {
            line.selectable = selectable_from_painted(&line.spans, 0, joiner);
        }
    }
}

fn user_gutter_span(first: bool) -> PaintedSpan {
    PaintedSpan {
        text: if first {
            "› ".to_string()
        } else {
            "  ".to_string()
        },
        style: SpanStyle {
            role: SpanRole::ToolIndicator,
            bold: first,
            dim: true,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn painted_mcp_header(header: &str, status: ToolStatus, width: usize) -> Vec<PaintedLine> {
    let spans = vec![indicator_span(), md_plain(" "), md_plain(header)];
    painted_single_header(spans, status, width)
}

fn bash_hidden_marker(hidden: usize, available: usize) -> Option<String> {
    if available == 0 {
        return None;
    }
    let unit = if hidden == 1 { "row" } else { "rows" };
    let short = format!("… {hidden} {unit}");
    let cols = display_cols(&short);
    if cols + " hidden".len() <= available {
        Some(format!("{short} hidden"))
    } else if cols <= available {
        Some(short)
    } else {
        Some("…".into())
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_tool_output(
    name: &str,
    summary: &str,
    output: &str,
    output_base_offset: u64,
    output_truncated: bool,
    status: ToolStatus,
    display: Option<&ToolDisplayData>,
    context: RenderContext<'_>,
    opts: ToolOutputOptions,
) -> Vec<PaintedLine> {
    let RenderContext { width, cwd } = context;
    let (_, command) = split_tool_header(name, summary, display);
    let body_frame = opts.frame;
    let available = width.saturating_sub(body_frame.cols());
    let output_width = available.max(1);
    let mut body = render_tool_body(RenderToolContext {
        name,
        display,
        output,
        output_base_offset,
        output_truncated,
        cwd,
    });
    let update = match display {
        Some(ToolDisplayData::Edit(edit)) if completed_update(name, edit, status) => Some(edit),
        _ => None,
    };
    let mut omissions = update
        .map(|edit| super::tool_renderers::layout_update(edit, &mut body.lines, width))
        .unwrap_or_default();
    let logical = &body.lines;
    let owns_command = logical.iter().any(logical_line_has_command_prompt);
    let mut lines = Vec::new();
    if let Some(command) = command {
        if !owns_command {
            lines.extend(prefixed_command_lines(command, width, status));
        }
    }
    if logical.is_empty() {
        return lines;
    }

    let mut prelude = Vec::new();
    let mut body_rows = Vec::new();
    let mut in_prelude = true;
    let mut decorated_rows = Vec::new();
    for (index, line) in logical.iter().enumerate() {
        if let Some(ranges) = omissions.get_mut(index).filter(|ranges| !ranges.is_empty()) {
            // Only the first wrapped row carries the logical line's gutter.
            decorated_rows.push((body_rows.len(), std::mem::take(ranges)));
        }
        if line.auxiliary {
            body_rows.extend(
                wrap_logical_line(line, output_width)
                    .into_iter()
                    .map(|row| (row, true)),
            );
        } else if in_prelude
            && (logical_line_has_command_prompt(line) || logical_line_is_framed_blank(line))
        {
            prelude.push(line);
        } else {
            in_prelude = false;
            // Only source rows in a completed diff have a hanging gutter. Keep
            // overflowing spaces selectable even when no further text follows.
            let preserve_whitespace = update.is_some() && line.hanging_indent > 0;
            body_rows.extend(
                wrap_logical_line_with_whitespace(line, output_width, preserve_whitespace)
                    .into_iter()
                    .map(|row| (row, false)),
            );
        }
    }
    let content_count = body_rows.iter().filter(|(_, auxiliary)| !auxiliary).count();
    let prelude_has_blank = prelude
        .iter()
        .any(|line| logical_line_is_framed_blank(line));
    let spacer_frame = if matches!(body_frame, ToolFrame::None) {
        ToolFrame::None
    } else {
        ToolFrame::rail(status, 0)
    };
    if matches!(name, "read_file" | "grep" | "edit_file" | "write_file") {
        lines.push(tool_output_spacer(spacer_frame));
    }
    if command.is_some() && !owns_command && !prelude_has_blank && content_count > 0 {
        lines.push(tool_output_spacer(spacer_frame));
    }
    for line in prelude {
        if logical_line_is_framed_blank(line) {
            lines.push(tool_output_spacer(spacer_frame));
        } else {
            let mut command = ToolLogicalLine {
                spans: line.spans.clone(),
                joiner: line.joiner,
                auxiliary: line.auxiliary,
                hanging_indent: line.hanging_indent,
            };
            project_command_sources(&mut command.spans);
            lines.extend(
                wrap_logical_line(&command, output_width)
                    .into_iter()
                    .map(|row| framed_command_line(row.spans, row.joiner, status, body_frame)),
            );
        }
    }
    let hidden = if opts.clip {
        content_count.saturating_sub(TOOL_OUTPUT_VISIBLE_LINES)
    } else {
        0
    };
    let head_count = TOOL_OUTPUT_VISIBLE_LINES / 2;
    let tail_start = content_count.saturating_sub(TOOL_OUTPUT_VISIBLE_LINES - head_count);
    let marker_offset = if hidden > 0 {
        body_rows
            .iter()
            .filter(|(_, auxiliary)| !auxiliary)
            .nth(tail_start)
            .and_then(|(row, _)| {
                row.spans
                    .iter()
                    .filter_map(|span| span.source_range.as_ref().map(|range| range.start))
                    .min()
            })
            .unwrap_or(output_base_offset)
    } else {
        output_base_offset
    };
    let mut content_index = 0;
    let mut decorated_rows = decorated_rows.into_iter().peekable();
    for (index, (row, auxiliary)) in body_rows.into_iter().enumerate() {
        if auxiliary {
            lines.push(framed_auxiliary_line(row.spans, status, body_frame));
            continue;
        }
        if hidden > 0 && content_index == head_count {
            let marker = if name == "bash" {
                bash_hidden_marker(hidden, available)
            } else {
                Some(format!("… +{hidden} lines"))
            };
            if let Some(marker) = marker {
                lines.push(framed_tool_marker(
                    marker,
                    status,
                    Some(marker_offset..marker_offset),
                    body_frame,
                ));
            }
        }
        if hidden == 0 || content_index < head_count || content_index >= tail_start {
            let mut painted =
                framed_tool_body_line(row.spans, row.joiner, status, true, body_frame);
            if let Some((_, ranges)) = decorated_rows.next_if(|(row, _)| *row == index) {
                painted.copy_omit = ranges;
                // An old-only Insert has no valid number in either column.
                // Its ASCII fallback remains in selectable.text at the same cells.
                if let Some(number) = painted
                    .spans
                    .get_mut(1)
                    .filter(|span| span.style.role == SpanRole::ToolNumber)
                {
                    number.text = " ".repeat(number.text.len());
                    number.style.role = SpanRole::ToolDiffInsert;
                }
            }
            lines.push(painted);
        }
        content_index += 1;
    }
    if body.structured {
        for line in &mut lines {
            let AnchorPoint::Content {
                region: ContentRegion::ToolOutput,
                source_offset,
            } = line.anchor
            else {
                continue;
            };
            line.anchor = AnchorPoint::Content {
                region: ContentRegion::ToolDisplay,
                source_offset,
            };
        }
    }
    lines
}

fn tool_frame(status: ToolStatus, indent: u8) -> ToolFrame {
    ToolFrame::rail(status, indent)
}

fn tool_output_spacer(frame: ToolFrame) -> PaintedLine {
    let mut line = painted_line(Vec::new(), LineStyle::ToolOutput);
    line.anchor = AnchorPoint::BeforeOutput;
    line.frame = frame;
    line
}

fn apply_frame_to_lines(lines: &mut [PaintedLine], frame: ToolFrame) {
    for line in lines {
        line.frame = frame;
        if let Some(selectable) = line.selectable.as_mut() {
            selectable.display_start = selectable.display_start.saturating_add(frame.cols());
        }
    }
}

fn framed_tool_body_line(
    spans: Vec<MdSpan>,
    joiner: SelectionJoiner,
    _status: ToolStatus,
    selectable: bool,
    frame: ToolFrame,
) -> PaintedLine {
    let background = background_for_spans(&spans);
    let selectable_line = selectable
        .then(|| selectable_from_md_spans(&spans, frame.cols(), joiner))
        .flatten();
    let painted_spans = spans.into_iter().map(PaintedSpan::from).collect();
    let mut line = painted_line(painted_spans, LineStyle::ToolOutput);
    line.frame = frame;
    line.background = background;
    line.selectable = selectable_line;
    line
}

fn framed_auxiliary_line(spans: Vec<MdSpan>, status: ToolStatus, frame: ToolFrame) -> PaintedLine {
    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    let source_range = spans.iter().find_map(|span| span.source_range.clone());
    framed_tool_marker(text, status, source_range, frame)
}

fn framed_tool_marker(
    text: String,
    _status: ToolStatus,
    source_range: Option<Range<u64>>,
    frame: ToolFrame,
) -> PaintedLine {
    let mut line = painted_line(
        vec![PaintedSpan {
            text,
            style: dim_style(),
            source_range,
        }],
        LineStyle::ToolOutput,
    );
    line.frame = frame;
    line
}

fn background_for_spans(spans: &[MdSpan]) -> Option<ToolLineBg> {
    if spans
        .iter()
        .any(|span| span.style.role == SpanRole::ToolDiffInsert)
    {
        Some(ToolLineBg::DiffInsert)
    } else if spans
        .iter()
        .any(|span| span.style.role == SpanRole::ToolDiffDelete)
    {
        Some(ToolLineBg::DiffDelete)
    } else {
        None
    }
}

fn prefixed_command_lines(command: &str, width: usize, status: ToolStatus) -> Vec<PaintedLine> {
    let output_width = width
        .saturating_sub(ToolFrame::rail(status, BODY_RAIL_INDENT).cols())
        .max(1);
    let mut logical = super::tool_renderers::command_line(command);
    project_command_sources(&mut logical.spans);
    wrap_logical_line(&logical, output_width)
        .into_iter()
        .map(|row| {
            framed_command_line(
                row.spans,
                row.joiner,
                status,
                ToolFrame::rail(status, BODY_RAIL_INDENT),
            )
        })
        .collect()
}

fn project_command_sources(spans: &mut [MdSpan]) {
    let mut offset = 0;
    for span in spans {
        let end = offset + span.text.len() as u64;
        span.source_range = Some(offset..end);
        offset = end;
    }
}

fn framed_command_line(
    spans: Vec<MdSpan>,
    joiner: SelectionJoiner,
    status: ToolStatus,
    frame: ToolFrame,
) -> PaintedLine {
    let mut line = framed_tool_body_line(spans, joiner, status, true, frame);
    if let AnchorPoint::Content { source_offset, .. } = line.anchor {
        line.anchor = AnchorPoint::Content {
            region: ContentRegion::ToolCommand,
            source_offset,
        };
    }
    line
}

fn strip_quotes(token: &str) -> &str {
    let token = token.trim();
    let bytes = token.as_bytes();
    if bytes.len() >= 2 {
        let (first, last) = (bytes[0], bytes[bytes.len() - 1]);
        if first == last && (first == b'"' || first == b'\'') {
            return &token[1..token.len() - 1];
        }
    }
    token
}

fn looks_like_tool_path(token: &str) -> bool {
    let token = strip_quotes(token);
    if token.is_empty() || token.starts_with("--") || token.contains('=') {
        return false;
    }
    token.starts_with("./")
        || token.starts_with("../")
        || token.starts_with('/')
        || token.starts_with("~/")
        || token == "~"
        || token.contains('/')
}

fn looks_like_filename(token: &str) -> bool {
    let token = strip_quotes(token);
    if token.is_empty() || token.starts_with('-') || token.contains('/') {
        return false;
    }
    Path::new(token)
        .extension()
        .is_some_and(|ext| !ext.is_empty())
}

fn looks_like_search_path(token: &str) -> bool {
    looks_like_tool_path(token) || looks_like_filename(token)
}

fn md_span(text: &str, role: SpanRole, start: u64) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: Some(start..start + text.len() as u64),
    }
}

pub(crate) fn tool_output_spans(name: &str, output: &str, output_base_offset: u64) -> Vec<MdSpan> {
    let mut offset = 0u64;
    let mut spans = Vec::new();
    for part in output.split_inclusive('\n') {
        let newline = part.ends_with('\n');
        let line = part.strip_suffix('\n').unwrap_or(part);
        let start = output_base_offset + offset;
        spans.extend(classify_output_line(name, line, start));
        if newline {
            let at = start + line.len() as u64;
            spans.push(MdSpan {
                text: "\n".to_string(),
                style: SpanStyle::default(),
                source_range: Some(at..at + 1),
            });
        }
        offset += part.len() as u64;
    }
    spans
}

fn classify_output_line(name: &str, line: &str, start: u64) -> Vec<MdSpan> {
    match name {
        "grep" => highlight_search_line(line, start),
        "read_file" | "list_dir" => highlight_path_line(line, start),
        _ => vec![md_span(line, SpanRole::Plain, start)],
    }
}

fn highlight_search_line(line: &str, start: u64) -> Vec<MdSpan> {
    if let Some((path, rest)) = line.split_once(':') {
        if looks_like_search_path(path) {
            let mut spans = vec![md_span(path, SpanRole::ToolPath, start)];
            let colon_at = start + path.len() as u64;
            spans.push(md_span(":", SpanRole::Plain, colon_at));
            let rest_at = colon_at + 1;
            if let Some((number, text)) = rest.split_once(':') {
                if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
                    spans.push(md_span(number, SpanRole::ToolNumber, rest_at));
                    let second = rest_at + number.len() as u64;
                    spans.push(md_span(":", SpanRole::Plain, second));
                    spans.push(md_span(text, SpanRole::Plain, second + 1));
                    return spans;
                }
            }
            if !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()) {
                spans.push(md_span(rest, SpanRole::ToolNumber, rest_at));
                return spans;
            }
            spans.push(md_span(rest, SpanRole::Plain, rest_at));
            return spans;
        }
    }
    if looks_like_search_path(line) {
        return vec![md_span(line, SpanRole::ToolPath, start)];
    }
    let digit_count = line.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count > 0 {
        let delimiter = line.get(digit_count..digit_count + 1);
        if delimiter == Some(":") || delimiter == Some("-") {
            let remainder = &line[digit_count + 1..];
            if !(delimiter == Some("-") && looks_like_search_path(remainder)) {
                return vec![
                    md_span(&line[..digit_count], SpanRole::ToolNumber, start),
                    md_span(
                        delimiter.expect("checked delimiter"),
                        SpanRole::Plain,
                        start + digit_count as u64,
                    ),
                    md_span(remainder, SpanRole::Plain, start + digit_count as u64 + 1),
                ];
            }
        }
    }
    vec![md_span(line, SpanRole::Plain, start)]
}

fn highlight_path_line(line: &str, start: u64) -> Vec<MdSpan> {
    if let Some((path, suffix)) = line.rsplit_once(" (") {
        if looks_like_search_path(path) || looks_like_tool_path(path) {
            let suffix = format!(" ({suffix}");
            return vec![
                md_span(path, SpanRole::ToolPath, start),
                md_span(&suffix, SpanRole::Plain, start + path.len() as u64),
            ];
        }
    }
    if looks_like_search_path(line) || looks_like_tool_path(line) || line.ends_with('/') {
        vec![md_span(line, SpanRole::ToolPath, start)]
    } else {
        vec![md_span(line, SpanRole::Plain, start)]
    }
}

fn display_search_output(output: &str, cwd: &Path) -> String {
    output
        .split('\n')
        .map(|line| display_search_line(line, cwd))
        .collect::<Vec<_>>()
        .join("\n")
}

fn display_search_line(line: &str, cwd: &Path) -> String {
    if Path::new(line).is_absolute() {
        return workspace_display_path(cwd, line);
    }
    if let Some((path, count)) = line.rsplit_once(':') {
        if !count.is_empty()
            && count.bytes().all(|byte| byte.is_ascii_digit())
            && Path::new(path).is_absolute()
        {
            return format!("{}:{count}", workspace_display_path(cwd, path));
        }
    }
    line.to_string()
}

fn line_content_cols(line: &PaintedLine) -> usize {
    line.spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
        .sum()
}

fn streaming_cursor_span() -> PaintedSpan {
    PaintedSpan {
        text: " ".into(),
        style: SpanStyle {
            role: SpanRole::StreamingCursor,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn attach_streaming_caret(lines: &mut Vec<PaintedLine>, budget: usize) {
    if lines.is_empty() {
        lines.push(painted_line(
            vec![streaming_cursor_span()],
            LineStyle::Plain,
        ));
        return;
    }
    let last = lines.last_mut().unwrap();
    if line_content_cols(last) < budget {
        last.spans.push(streaming_cursor_span());
        return;
    }
    split_last_grapheme_as_tail(last);
}

fn split_last_grapheme_as_tail(line: &mut PaintedLine) {
    while line.spans.last().is_some_and(|s| s.text.is_empty()) {
        line.spans.pop();
    }
    let Some(span) = line.spans.pop() else {
        line.spans.push(streaming_cursor_span());
        return;
    };
    let mut graphemes: Vec<&str> = span.text.graphemes(true).collect();
    let Some(last) = graphemes.pop() else {
        line.spans.push(streaming_cursor_span());
        return;
    };
    let prefix_len: usize = graphemes.iter().map(|g| g.len()).sum();
    if !graphemes.is_empty() {
        let prefix = span.text[..prefix_len].to_string();
        let prefix_range = span
            .source_range
            .as_ref()
            .map(|r| r.start..r.start + prefix_len as u64);
        line.spans.push(PaintedSpan {
            text: prefix,
            style: span.style,
            source_range: prefix_range,
        });
    }
    let tail_range = span.source_range.as_ref().map(|r| {
        let start = r.start + prefix_len as u64;
        start..r.end
    });
    line.spans.push(PaintedSpan {
        text: last.to_string(),
        style: SpanStyle {
            role: SpanRole::StreamingTail,
            ..span.style
        },
        source_range: tail_range,
    });
}

fn painted_assistant(text: &str, time: Option<&str>, width: usize, live: bool) -> Vec<PaintedLine> {
    let wrap_w = message_wrap_width(width, time);
    let mut lines: Vec<PaintedLine> = Vec::new();
    for row in parse_markdown_lines(text, wrap_w) {
        if let Some(code) = row.code {
            if let Some(language) = code.language {
                let language = if language.is_empty() {
                    "code"
                } else {
                    &language
                };
                lines.push(code_border(
                    &format!("╭─ {language}"),
                    wrap_w,
                    row.spans
                        .iter()
                        .find_map(|span| span.source_range.as_ref().map(|range| range.start)),
                ));
            }
            lines.extend(painted_code_rows(&row.spans, wrap_w));
            if code.last {
                lines.push(code_border(
                    "╰─",
                    wrap_w,
                    row.spans
                        .iter()
                        .rev()
                        .find_map(|span| span.source_range.as_ref().map(|range| range.end)),
                ));
            }
            continue;
        }
        let line_style = if row.heading {
            LineStyle::Heading
        } else {
            LineStyle::Plain
        };
        let mut painted = wrap_span_rows_indented(
            &row.spans,
            wrap_w,
            line_style,
            true,
            row.hanging_indent,
            false,
        );
        if let (Some(offset), Some(first)) = (row.source_anchor, painted.first_mut()) {
            if !first.spans.iter().any(|span| span.source_range.is_some()) {
                first.spans.push(PaintedSpan {
                    text: String::new(),
                    style: SpanStyle::default(),
                    source_range: Some(offset..offset),
                });
                first.anchor = AnchorPoint::Content {
                    region: ContentRegion::Body,
                    source_offset: offset,
                };
            }
        }
        lines.extend(painted);
    }
    if live {
        attach_streaming_caret(&mut lines, wrap_w);
    }
    apply_timestamp(&mut lines, time, width);
    lines
}

fn code_chrome(text: String) -> PaintedSpan {
    PaintedSpan {
        text,
        style: SpanStyle {
            role: SpanRole::ToolAuxiliary,
            dim: true,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn code_border(text: &str, width: usize, source: Option<u64>) -> PaintedLine {
    let mut spans = vec![code_chrome(truncate_ellipsis(text, width))];
    if let Some(offset) = source {
        spans.push(PaintedSpan {
            text: String::new(),
            style: SpanStyle::default(),
            source_range: Some(offset..offset),
        });
    }
    painted_line(spans, LineStyle::Plain)
}

fn painted_code_rows(spans: &[MdSpan], width: usize) -> Vec<PaintedLine> {
    let gutter = if width >= 4 { "│ " } else { "" };
    let content_width = width.saturating_sub(display_cols(gutter)).max(1);
    let indentation = spans
        .iter()
        .flat_map(|span| span.text.chars())
        .take_while(|&ch| ch == ' ')
        .count()
        .min(content_width.saturating_sub(3) / 2);
    let hanging = (indentation + 2).min(content_width.saturating_sub(1));
    let mut rows =
        wrap_span_rows_indented(spans, content_width, LineStyle::Plain, true, hanging, true);
    for row in &mut rows {
        let mut selectable = row.selectable.take();
        let joiner = selectable
            .as_ref()
            .map(|line| line.joiner)
            .unwrap_or(SelectionJoiner::Boundary);
        if is_continuation_joiner(joiner) {
            if let Some(indent) = row
                .spans
                .first_mut()
                .filter(|span| span.source_range.is_none())
            {
                let marker = if hanging == 1 {
                    "↳".into()
                } else {
                    format!("{}↳ ", " ".repeat(hanging.saturating_sub(2)))
                };
                *indent = code_chrome(marker);
            }
        }
        if !gutter.is_empty() {
            row.spans.insert(0, code_chrome(gutter.into()));
        }
        if let Some(line) = selectable.as_mut() {
            line.display_start += display_cols(gutter);
        }
        row.selectable = selectable;
    }
    rows
}

fn apply_timestamp(lines: &mut Vec<PaintedLine>, stamp: Option<&str>, width: usize) {
    let Some(stamp) = stamp else { return };
    let content_w = content_width(width);
    if content_w == width {
        return;
    }
    if lines.is_empty() {
        lines.push(painted_line(Vec::new(), LineStyle::Plain));
    }
    let line = &mut lines[0];
    let used: usize = line.spans.iter().map(|span| display_cols(&span.text)).sum();
    // Keep the usual eleven-column gutter. A relative date can borrow spare
    // space from a short message, but must not overflow a full first line.
    let compact;
    let stamp = match stamp.strip_prefix("Yesterday ") {
        Some(time) if width.saturating_sub(used) <= stamp.len() => {
            compact = format!("Yday {time}");
            compact.as_str()
        }
        _ => stamp,
    };
    let Some(padding) = width
        .checked_sub(TIMESTAMP_COLS.max(stamp.len()))
        .and_then(|space| space.checked_sub(used))
    else {
        return;
    };
    if padding > 0 {
        line.spans.push(PaintedSpan {
            text: " ".repeat(padding),
            style: SpanStyle::default(),
            source_range: None,
        });
    }
    line.timestamp = Some(format!("{stamp:>TIMESTAMP_COLS$}"));
}

fn display_cols(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub(crate) fn truncate_middle(s: &str, max_cols: usize) -> String {
    if display_cols(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    const ELL: &str = "…";
    let ell_w = display_cols(ELL);
    if max_cols <= ell_w {
        return ELL.to_string();
    }
    let keep = max_cols - ell_w;
    let left_cols = keep / 2;
    let right_cols = keep - left_cols;
    format!(
        "{}{ELL}{}",
        take_prefix_cols(s, left_cols),
        take_suffix_cols(s, right_cols)
    )
}

fn take_prefix_cols(s: &str, cols: usize) -> &str {
    let mut w = 0;
    for (i, grapheme) in s.grapheme_indices(true) {
        let cw = UnicodeWidthStr::width(grapheme);
        if w + cw > cols {
            return &s[..i];
        }
        w += cw;
    }
    s
}

fn take_suffix_cols(s: &str, cols: usize) -> &str {
    let mut w = 0;
    let mut start = s.len();
    for (i, grapheme) in s.grapheme_indices(true).rev() {
        let cw = UnicodeWidthStr::width(grapheme);
        if w + cw > cols {
            break;
        }
        w += cw;
        start = i;
    }
    &s[start..]
}

#[cfg(test)]
pub(super) fn retry_edit_display() -> EditDisplay {
    use tools::{DiffHunk, DiffLine, DiffLineKind::*};
    let line = |old_line, new_line, kind, text: &str| DiffLine {
        old_line,
        new_line,
        kind,
        text: text.into(),
    };
    EditDisplay {
        path: "src/http/retry.rs".into(),
        kind: EditKind::Update,
        prior_existence_unknown: false,
        additions: 2,
        deletions: 1,
        preview: None,
        line_count: None,
        hunks: vec![
            DiffHunk {
                header: "@@ -18,3 +18,3 @@".into(),
                lines: vec![
                    line(Some(18), Some(18), Context, "fn retry(c: u16) -> bool {"),
                    line(Some(19), None, Delete, "    c >= 400"),
                    line(None, Some(19), Insert, "    c >= 500"),
                    line(Some(20), Some(20), Context, "}"),
                ],
            },
            DiffHunk {
                header: "@@ -104,2 +104,3 @@".into(),
                lines: vec![
                    line(Some(104), Some(104), Context, "fn check_retry() {"),
                    line(None, Some(105), Insert, "    assert!(!retry(404));"),
                    line(Some(105), Some(106), Context, "}"),
                ],
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::text_selection::{selected_text, TextPoint, TextSelection};
    use crate::tui::SpanRole;
    use protocol::{ConversationItem, InvocationOutcome};
    use shell::SessionEvent;
    use tools::{
        ListDisplay, ListRow, ReadDisplay, TaskDisplay, TaskItem, ToolDisplayData,
        ToolDisplayStatus,
    };

    fn painted_text(line: &PaintedLine) -> String {
        line.spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn subagent_narrow_header_keeps_status_style_and_name_suffix() {
        let mut model = TranscriptModel::default();
        model.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "spawn".into(),
                    name: "spawn_agent".into(),
                    arguments:
                        r#"{"task_name":"reviewer-architecture","message":"private instructions"}"#
                            .into(),
                }],
            ),
            ConversationItem::tool_result(
                "spawn",
                r#"{"task_name":"/root/reviewer-architecture"}"#,
            ),
        ]);
        for width in [24, 32, 60, 120] {
            let lines = render_entry_painted(&model.entries()[0], width);
            assert_eq!(lines.len(), 1);
            let row = &lines[0];
            let text = painted_text(row);
            assert!(display_cols(&text) <= width, "{width}: {text}");
            assert!(text.ends_with(r#"re" running"#), "{text}");
            assert_eq!(row.spans[0].style.role, SpanRole::AgentIndicator);
            assert_eq!(text.matches('"').count(), 2);
            assert!(!text.contains("private"));
        }
    }

    fn edit_fixture(collapsed: bool, inserted: usize) -> TranscriptEntry {
        use tools::{DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind};
        let mut diff_lines = Vec::new();
        for n in 1..=3 {
            diff_lines.push(DiffLine {
                old_line: Some(n),
                new_line: Some(n),
                kind: DiffLineKind::Context,
                text: format!("context-{n}"),
            });
        }
        for n in 0..inserted {
            diff_lines.push(DiffLine {
                old_line: None,
                new_line: Some(4 + n),
                kind: DiffLineKind::Insert,
                text: format!("- **added-{n}**"),
            });
        }
        for n in 4..=6 {
            diff_lines.push(DiffLine {
                old_line: Some(n),
                new_line: Some(n + inserted),
                kind: DiffLineKind::Context,
                text: format!("context-{n}"),
            });
        }
        let data = ToolDisplayData::Edit(EditDisplay {
            path: "/workspace/progress.md".into(),
            kind: EditKind::Update,
            prior_existence_unknown: false,
            hunks: vec![DiffHunk {
                header: "@@ sample @@".into(),
                lines: diff_lines,
            }],
            additions: inserted,
            deletions: 0,
            line_count: None,
            preview: None,
        });
        let mut model = TranscriptModel::default();
        for event in [
            SessionEvent::ToolStarted { call_id: "edit".into(), name: "edit_file".into(),
                summary: "/workspace/progress.md\n--- progress.md\n+++ progress.md\n@@ legacy @@\n+legacy-preview".into(), display: None },
            SessionEvent::ToolFinished { call_id: "edit".into(), name: "edit_file".into(), ok: true, outcome: InvocationOutcome::Succeeded,
                summary: "updated progress.md".into(), preview: "updated progress.md".into(),
                preview_truncated: false, display: Some(data) },
        ] {
            model.apply_event(&event, chrono::Local::now(), std::time::Instant::now());
        }
        model.set_collapsed(model.entries()[0].id(), collapsed);
        model.entries()[0].clone()
    }

    fn cancelled_edit_fixture(collapsed: bool) -> TranscriptEntry {
        let mut entry = edit_fixture(collapsed, 1);
        if let TranscriptEntry::Tool {
            status,
            output,
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            *status = ToolStatus::Failed;
            *output = "cancelled".into();
            data.path = "/workspace/docs/CHANGELOG.md".into();
            data.additions = 4;
            data.deletions = 2;
        }
        entry
    }

    #[test]
    fn cancelled_edit_collapsed_is_one_line_filename_and_status() {
        let lines = render_entry_painted_with_cwd(
            &cancelled_edit_fixture(true),
            80,
            Some(Path::new("/workspace")),
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        let text = painted_text(&lines[0]);
        assert_eq!(text, "◆ Edit  CHANGELOG.md failed");
        assert!(
            !text.contains("+4") && !text.contains("-2"),
            "cancelled collapsed header must not show diffstat: {text}"
        );
    }

    #[test]
    fn cancelled_edit_expanded_shows_reason_and_structured_diff() {
        let lines = render_entry_painted_with_cwd(
            &cancelled_edit_fixture(false),
            100,
            Some(Path::new("/workspace")),
        );
        let text = lines
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            painted_text(&lines[0]).contains("docs/CHANGELOG.md"),
            "expanded header must use the relative path: {text}"
        );
        assert!(
            painted_text(&lines[0]).contains("failed"),
            "expanded header keeps the failed suffix: {text}"
        );
        assert!(text.contains("cancelled"), "{text}");
        assert!(text.contains("added-0"), "{text}");
        assert!(!text.contains("+++ "), "{text}");
        assert!(!text.contains("--- CHANGELOG.md"), "{text}");
        assert!(
            lines.iter().any(|line| line.spans.iter().any(|span| {
                span.style.role == SpanRole::ToolDiffInsert && span.style.bg.is_some()
            })),
            "expanded cancelled edit must paint structured insert backgrounds: {text}"
        );
        let header = painted_text(&lines[0]);
        assert!(
            !header.contains("+4") && !header.contains("-2"),
            "cancelled header must not show diffstat: {header}"
        );
    }

    #[test]
    fn cancelled_edit_toggle_hides_and_restores_body() {
        let mut entry = cancelled_edit_fixture(true);
        let collapsed = render_entry_painted(&entry, 100);
        assert_eq!(collapsed.len(), 1);
        if let TranscriptEntry::Tool { collapsed, .. } = &mut entry {
            *collapsed = false;
        }
        let expanded = render_entry_painted(&entry, 100);
        assert!(
            expanded.len() > collapsed.len(),
            "expand must restore the structured body"
        );
        if let TranscriptEntry::Tool { collapsed, .. } = &mut entry {
            *collapsed = true;
        }
        let folded = render_entry_painted(&entry, 100);
        assert_eq!(folded.len(), 1);
        assert_eq!(painted_text(&folded[0]), painted_text(&collapsed[0]));
    }

    #[test]
    fn cancelled_edit_expanded_long_path_keeps_failed_on_first_header_line() {
        let mut entry = cancelled_edit_fixture(false);
        if let TranscriptEntry::Tool {
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            data.path =
                "/workspace/crates/tandrio/src/tui/tool_renderers/nested/deep/CHANGELOG.md".into();
        }
        let lines = render_entry_painted_with_cwd(&entry, 40, Some(Path::new("/workspace")));
        let header: Vec<String> = lines
            .iter()
            .filter(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .map(painted_text)
            .collect();
        assert!(
            header[0].contains("failed"),
            "failed must stay on the first header line: {header:?}"
        );
        assert!(
            header.iter().skip(1).all(|line| !line.contains("failed")),
            "wrapped header continuations must not steal failed: {header:?}"
        );
        let joined = header.join("");
        assert!(
            joined.contains("tool_renderers/nested/deep/CHANGELOG.md"),
            "expanded header must still show the full relative path: {header:?}"
        );
    }

    fn cancelled_bash_without_description(collapsed: bool) -> TranscriptEntry {
        let command = "echo row0\necho row1\n+++\necho rowN";
        let mut model = TranscriptModel::default();
        model.set_permission_preview(
            "bash",
            &tools::PermissionPreview {
                requirement: Default::default(),
                source_agent_id: None,
                execution_owner: None,
                source_agent_path: None,
                source_session_id: None,
                classifier_reason: None,
                call_id: "bash-1".into(),
                summary: command.into(),
                display: Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: command.into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
        );
        model.permission_resolved(false);
        model.set_collapsed(model.entries()[0].id(), collapsed);
        model.entries()[0].clone()
    }

    #[test]
    fn cancelled_bash_without_description_collapse_hides_script() {
        let lines = render_entry_painted(&cancelled_bash_without_description(true), 80);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let text = painted_text(&lines[0]);
        assert!(text.contains("Run"), "{text}");
        assert!(!text.contains("failed"), "{text}");
        assert!(
            !text.contains("echo rowN") && !text.contains("+++"),
            "collapsed bash title must not dump the script: {text}"
        );
        assert_eq!(text.matches("echo row0").count(), 1, "{text}");
    }

    #[test]
    fn cancelled_bash_without_description_expand_shows_command_in_body() {
        let lines = render_entry_painted(&cancelled_bash_without_description(false), 80);
        let header: Vec<String> = lines
            .iter()
            .filter(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .map(painted_text)
            .collect();
        let body: Vec<String> = lines
            .iter()
            .filter(|line| !matches!(line.style, LineStyle::ToolHeader(_)))
            .map(painted_text)
            .collect();
        assert!(
            header[0].contains("Run") && !header[0].contains("failed"),
            "failed bash header must drop the failed suffix: {header:?}"
        );
        assert!(
            header.iter().all(|line| !line.contains('$')),
            "command prompt belongs in the body, not the title: {header:?}"
        );
        assert!(
            header
                .iter()
                .all(|line| !line.contains("echo rowN") && !line.contains("+++")),
            "expanded title must not dump later script lines: {header:?}"
        );
        let body_text = body.join("\n");
        assert!(
            body_text.contains('$') && body_text.contains("echo rowN"),
            "expanded body must show the $ command once: {body_text}"
        );
        assert_eq!(
            body_text.matches("echo rowN").count(),
            1,
            "command must not be duplicated in the body: {body_text}"
        );
    }

    #[test]
    fn edit_collapsed_header_shows_basename_and_final_counts() {
        let mut entry = edit_fixture(true, 6);
        if let TranscriptEntry::Tool {
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            data.deletions = 1;
        }
        let lines = render_entry_painted(&entry, 80);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            painted_text(&lines[0]),
            format!("◆ Edit  progress.md{:56}+6/-1", "")
        );
        for (text, role) in [
            ("+6", SpanRole::ToolDiffInsert),
            ("-1", SpanRole::ToolDiffDelete),
        ] {
            let span = lines[0]
                .spans
                .iter()
                .find(|span| span.text == text)
                .unwrap();
            assert_eq!(span.style.role, role);
            assert!(span.style.fg.is_none());
            assert!(span.style.bg.is_none());
        }
    }

    #[test]
    fn expanded_edit_wraps_full_relative_path() {
        let path = "crates/tandrio/src/tui/tool_renderers/very_long_directory/progress.md";
        let mut entry = edit_fixture(false, 1);
        if let TranscriptEntry::Tool {
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            data.path = format!("/workspace/{path}");
        }
        let lines = render_entry_painted_with_cwd(&entry, 40, Some(Path::new("/workspace")));
        let header = lines
            .iter()
            .filter(|l| matches!(l.style, LineStyle::ToolHeader(_)))
            .flat_map(|l| l.spans.iter().map(|s| s.text.as_str()))
            .collect::<String>();
        assert!(header.contains(path), "{header}");
        assert!(!header.contains("+1/-0"));
        assert!(lines.iter().all(|l| display_cols(&l.visual_text()) <= 40));
    }

    #[test]
    fn records_5a_paths() {
        let header = |path: &str, width, cwd| {
            let mut entry = edit_fixture(true, 2);
            let TranscriptEntry::Tool {
                display: Some(ToolDisplayData::Edit(data)),
                ..
            } = &mut entry
            else {
                unreachable!()
            };
            data.path = path.into();
            data.deletions = 1;
            let rows = render_entry_painted_with_cwd(&entry, width, cwd);
            assert_eq!(rows.len(), 1);
            painted_text(&rows[0])
        };
        let cwd = Some(Path::new("/workspace"));
        let src = "/workspace/src/http/retry.rs";
        assert_eq!(header(src, 36, cwd), "◆ Edit  src/http/retry.rs      +2/-1");
        assert_eq!(
            header("/workspace/tests/http/retry.rs", 36, cwd),
            "◆ Edit  tests/http/retry.rs    +2/-1"
        );
        assert_eq!(header(src, 30, cwd), "◆ Edit  …/http/retry.rs  +2/-1");
        assert_eq!(
            header(src, 36, None),
            "◆ Edit  retry.rs               +2/-1"
        );
        let special = "/workspace/目录/e\u{301}👩‍💻\t.rs";
        let full = header(special, 80, cwd);
        assert_eq!(
            full,
            format!("◆ Edit  目录/e\u{301}👩\\u{{200d}}💻\\t.rs{:44}+2/-1", "")
        );
        for width in 17..40 {
            let line = header(special, width, cwd);
            assert!(
                display_cols(&line) <= width && !line.chars().any(char::is_control),
                "{line:?}"
            );
        }
        let failed = render_entry_painted_with_cwd(&cancelled_edit_fixture(true), 36, cwd);
        assert_eq!(painted_text(&failed[0]), "◆ Edit  CHANGELOG.md failed");
    }

    fn retry_entry(edit: EditDisplay, collapsed: bool, status: ToolStatus) -> TranscriptEntry {
        let mut entry = edit_fixture(false, 2);
        let TranscriptEntry::Tool {
            display,
            status: state,
            collapsed: folded,
            ..
        } = &mut entry
        else {
            unreachable!()
        };
        *display = Some(ToolDisplayData::Edit(edit));
        *state = status;
        *folded = collapsed;
        entry
    }

    #[test]
    fn records_5b_stats() {
        let cwd = Some(Path::new("/workspace"));
        let header = |path: &str, width, collapsed, additions| {
            let mut edit = retry_edit_display();
            edit.path = format!("/workspace/{path}");
            edit.additions = additions;
            let entry = retry_entry(edit, collapsed, ToolStatus::Ok);
            let rows = render_entry_painted_with_cwd(&entry, width, cwd);
            if collapsed {
                assert_eq!(rows.len(), 1);
            }
            rows[0].visual_text()
        };
        let src = "src/http/retry.rs";
        let src36 = header(src, 36, true, 2);
        let tests36 = header("tests/http/retry.rs", 36, true, 2);
        let expanded36 = header(src, 36, false, 2);
        let collapsed23 = header(src, 23, true, 2);
        let collapsed22 = header(src, 22, true, 2);
        let expanded31 = header(src, 31, false, 2);
        let expanded32 = header(src, 32, false, 2);
        let zero_update = render_entry(&edit_fixture(false, 0), 80)[0].clone();
        let mut new_file = retry_edit_display();
        new_file.kind = EditKind::Create;
        new_file.hunks.clear();
        new_file.preview = Some("created".into());
        new_file.additions = 0;
        new_file.deletions = 0;
        let create = render_entry(&retry_entry(new_file, true, ToolStatus::Ok), 80)[0].clone();
        assert_eq!(src36, "◆ Edit  src/http/retry.rs      +2/-1");
        assert_eq!(tests36, "◆ Edit  tests/http/retry.rs    +2/-1");
        assert_eq!(expanded36, src36);
        assert_eq!(collapsed23, "◆ Edit  retry.rs  +2/-1");
        assert_eq!(collapsed22, "◆ Edit  retry.rs");
        assert!(!expanded31.contains("+2/-1"));
        assert_eq!(expanded32, "◆ Edit  src/http/retry.rs  +2/-1");
        assert!(zero_update.ends_with("+0/-0"));
        assert!(!create.contains("+0/-0"));
        assert_eq!(header(src, 25, true, 123), "◆ Edit  retry.rs  +123/-1");
        assert_eq!(header(src, 24, true, 123), "◆ Edit  …/http/retry.rs");

        let mut legacy = retry_edit_display();
        legacy.hunks.clear();
        let old = retry_entry(legacy, false, ToolStatus::Ok);
        assert_eq!(render_entry(&old, 80)[0], "◆ Edit  src/http/retry.rs");
    }

    fn retry_rows(edit: &EditDisplay, width: usize, status: ToolStatus) -> Vec<String> {
        render_entry_painted(&retry_entry(edit.clone(), false, status), width)
            .iter()
            .map(PaintedLine::visual_text)
            .collect()
    }

    #[test]
    fn records_5b_gutters() {
        let mut edit = retry_edit_display();
        let rows = |width| retry_rows(&edit, width, ToolStatus::Ok);
        let wide = rows(76);
        let narrow = rows(36);
        let (wide_delete, wide_insert, wide_last) = (&wide[3], &wide[4], &wide[9]);
        let (narrow_delete, narrow_last, gap) = (&narrow[3], &narrow[9], &wide[6]);
        assert_eq!(wide_delete, "│  19     -     c >= 400");
        assert_eq!(wide_insert, "│      19 +     c >= 500");
        assert_eq!(wide_last, "│ 105 106   }");
        assert_eq!(narrow_delete, "│  19 -     c >= 400");
        assert_eq!(narrow_last, "│ 106   }");
        assert_eq!(gap, "│ … 83 unchanged lines");
        assert_eq!(wide[2], "│  18  18   fn retry(c: u16) -> bool {");
        assert_eq!(wide[8], "│     105 +     assert!(!retry(404));");
        assert!(rows(19).iter().any(|s| s.starts_with("│ 19 - ")));
        assert!(rows(20).iter().any(|s| s.starts_with("│  19 - ")));
        let dual_at_63_64_65 = [63, 64, 65].map(|w| rows(w)[2].starts_with("│  18  18   "));
        assert_eq!(dual_at_63_64_65, [false, true, true]);

        edit.hunks[1].lines[2].new_line = Some(100000);
        let dual_at_65_66_67 = [65, 66, 67]
            .map(|w| retry_rows(&edit, w, ToolStatus::Ok)[2].starts_with("│     18     18   "));
        assert_eq!(dual_at_65_66_67, [false, true, true]);
    }

    #[test]
    fn records_5b_missing_numbers_markers_and_continuations() {
        use tools::DiffLineKind::*;
        let mut edit = retry_edit_display();
        edit.hunks[0].lines = vec![
            tools::DiffLine {
                old_line: Some(99),
                new_line: Some(100),
                kind: Context,
                text: "first".into(),
            },
            tools::DiffLine {
                old_line: None,
                new_line: None,
                kind: Hunk,
                text: "… truncated".into(),
            },
            tools::DiffLine {
                old_line: None,
                new_line: None,
                kind: Insert,
                text: String::new(),
            },
            tools::DiffLine {
                old_line: Some(999),
                new_line: Some(1000),
                kind: Context,
                text: "last".into(),
            },
        ];
        edit.hunks[1].lines[1].text = "中文".repeat(40);
        let mut entry = retry_entry(edit, false, ToolStatus::Ok);
        if let TranscriptEntry::Tool { output, .. } = &mut entry {
            *output = "reason".into();
        }
        let rows = render_entry_painted(&entry, 64);
        assert_eq!(rows[2].visual_text(), "│ reason");
        assert_eq!(rows[3].visual_text(), "│   99  100   first");
        assert_eq!(rows[4].visual_text(), "│ … truncated");
        assert_eq!(rows[5].visual_text(), "│           +  ");
        assert_eq!(rows[6].visual_text(), "│  999 1000   last");
        let mut wrapped = rows.iter().filter(|line| line.visual_text().contains('中'));
        assert!(wrapped
            .next()
            .unwrap()
            .visual_text()
            .starts_with("│       105 + 中文"));
        let rest: Vec<_> = wrapped.collect();
        assert!(!rest.is_empty());
        for line in rest {
            assert!(line.copy_omit.is_empty());
            let row = line.visual_text();
            assert!(
                row.strip_prefix("│             ")
                    .unwrap()
                    .chars()
                    .all(|c| matches!(c, '中' | '文')),
                "{row}"
            );
            assert!(display_cols(&row) <= 64);
        }
    }

    #[test]
    fn records_5b_insert_without_new_number_keeps_fallback_only_for_copy_and_single_column() {
        let mut edit = retry_edit_display();
        let inserted = &mut edit.hunks[0].lines[2];
        inserted.old_line = Some(19);
        inserted.new_line = None;
        let entry = retry_entry(edit, false, ToolStatus::Ok);
        for (width, expected) in [
            (36, "│  19 +     c >= 500"),
            (64, "│         +     c >= 500"),
        ] {
            let rows = render_entry_painted(&entry, width);
            let row = &rows[4];
            let copied = crate::tui::text_selection::selected_text_with_omissions(
                TextSelection {
                    anchor: TextPoint { line: 0, column: 2 },
                    head: TextPoint {
                        line: 0,
                        column: usize::MAX,
                    },
                },
                |_| row.selectable.clone(),
                |_| row.copy_omit.clone(),
            );
            assert_eq!(copied.as_deref(), Some("19 +     c >= 500"));
            assert_eq!(row.visual_text(), expected);
        }
    }

    #[test]
    fn records_5b_preserves_preview_and_failure_layout() {
        let edit = retry_edit_display();
        for status in [
            ToolStatus::AwaitingApproval,
            ToolStatus::Denied,
            ToolStatus::Failed,
            ToolStatus::Running,
        ] {
            let rows = retry_rows(&edit, 76, status);
            assert!(!rows[0].contains("+2/-1"));
            assert_eq!(rows[3], "│ 19 -     c >= 400");
            assert_eq!(rows[9], "│ 106   }");
            assert!(
                !render_entry(&retry_entry(edit.clone(), true, status), 76)[0].contains("+2/-1")
            );
        }
        let preview = crate::tui::tool_renderers::edit_lines(&edit);
        let text = |line: &ToolLogicalLine| {
            line.spans
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>()
        };
        assert_eq!(text(&preview[1]), "19 -     c >= 400");
        assert_eq!(text(&preview[7]), "106   }");
    }

    #[test]
    fn records_5a_bash_status() {
        let model = bash_entry("Check retry policy\n$ cargo test retry", "exit: 101", false);
        let mut entry = model.entries()[0].clone();
        for collapsed in [false, true] {
            for (status, expected) in [
                (ToolStatus::Failed, "! Run  Check retry policy"),
                (
                    ToolStatus::AwaitingApproval,
                    "◆ Run  Check retry policy awaiting approval",
                ),
                (ToolStatus::Denied, "◆ Run  Check retry policy denied"),
            ] {
                let TranscriptEntry::Tool {
                    status: state,
                    collapsed: fold,
                    ..
                } = &mut entry
                else {
                    unreachable!()
                };
                *state = status;
                *fold = collapsed;
                let rows = render_entry_painted(&entry, 80);
                assert_eq!(painted_text(&rows[0]), expected);
                assert!(!rows[0].selectable.as_ref().unwrap().text.contains('!'));
                if !collapsed && status == ToolStatus::Failed {
                    assert!(rows
                        .iter()
                        .any(|line| painted_text(line).contains("exit: 101")));
                }
            }
        }
    }

    #[test]
    fn records_5a_marker_width() {
        for (hidden, available, expected) in [
            (12, 16, Some("… 12 rows hidden")),
            (12, 15, Some("… 12 rows")),
            (1, 7, Some("… 1 row")),
            (12, 8, Some("…")),
            (12, 0, None),
        ] {
            let output = vec!["x"; 8 + hidden].join("\n");
            let model = bash_entry("w", &output, false);
            let rows = render_entry_painted(&model.entries()[0], available + 2);
            let marker = rows
                .iter()
                .map(painted_text)
                .find(|row| row.starts_with('…'));
            assert_eq!(marker.as_deref(), expected, "{available} cells");
        }
    }

    #[test]
    fn records_5a_wrapped_hidden_rows() {
        // Two rail cells leave 18 content cells per row.
        for (count, marker) in [(8, None), (9, Some("… 1 row hidden"))] {
            let model = bash_entry("wrap", &"x".repeat(count * 18), false);
            let rows = render_entry(&model.entries()[0], 20);
            assert_eq!(rows.iter().filter(|line| line.contains("xxxxx")).count(), 8);
            assert_eq!(
                rows.iter()
                    .find(|line| line.contains('…'))
                    .map(|s| s.trim_start_matches('│').trim()),
                marker
            );
        }
    }

    #[test]
    fn edit_path_is_workspace_relative_when_expanded_and_collapsed() {
        let mut entry = edit_fixture(false, 6);
        if let TranscriptEntry::Tool {
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            data.path = "/workspace/docs/guide/progress.md".into();
        }

        let expanded = render_entry_painted_with_cwd(&entry, 100, Some(Path::new("/workspace")));
        assert_eq!(
            painted_text(&expanded[0]),
            format!("◆ Edit  docs/guide/progress.md{:65}+6/-0", "")
        );

        if let TranscriptEntry::Tool { collapsed, .. } = &mut entry {
            *collapsed = true;
        }
        let collapsed = render_entry_painted_with_cwd(&entry, 100, Some(Path::new("/workspace")));
        assert_eq!(painted_text(&collapsed[0]), painted_text(&expanded[0]));
    }

    #[test]
    fn edit_expanded_does_not_repeat_legacy_diff_or_update_details() {
        let lines = render_entry_painted(&edit_fixture(false, 1), 100);
        let text = lines
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("legacy"), "{text}");
        assert!(!text.contains("Update  "), "{text}");
        assert!(!text.contains("updated progress.md"), "{text}");
        assert!(!text.contains("@@"), "{text}");
    }

    #[test]
    fn edit_short_hunk_keeps_all_context() {
        let lines = render_entry_painted(&edit_fixture(false, 1), 100);
        let text = lines
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("… +"), "{text}");
        for n in 1..=6 {
            assert!(text.contains(&format!("context-{n}")), "{text}");
        }
    }

    #[test]
    fn edit_large_hunk_keeps_middle_changes_when_wrapped() {
        let lines = render_entry_painted(&edit_fixture(false, 30), 24);
        let text = lines
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        for n in 0..30 {
            assert!(
                text.contains(&format!("added-{n}")),
                "missing change {n}: {text}"
            );
        }
        assert!(lines
            .iter()
            .all(|line| display_cols(&line.visual_text()) <= 24));
    }

    #[test]
    fn edit_collapsed_long_filename_drops_counts_before_truncation() {
        let mut entry = edit_fixture(true, 6);
        if let TranscriptEntry::Tool {
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            data.path = "/workspace/很长的进度文件名称-progress.md".into();
        }
        let lines = render_entry(&entry, 26);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0], "◆ Edit  很长的进…ogress.md");
        assert!(display_cols(&lines[0]) <= 26);
    }

    fn write_preview_fixture(collapsed: bool) -> TranscriptEntry {
        let mut entry = edit_fixture(collapsed, 0);
        if let TranscriptEntry::Tool {
            name,
            summary,
            display: Some(ToolDisplayData::Edit(data)),
            ..
        } = &mut entry
        {
            *name = "write_file".into();
            *summary = "progress.md (30 lines)".into();
            data.hunks.clear();
            data.line_count = Some(30);
            data.preview = Some((0..30).map(|n| format!("preview-{n}\n")).collect());
        }
        entry
    }

    #[test]
    fn edit_write_preview_does_not_claim_zero_changes() {
        for collapsed in [false, true] {
            let lines = render_entry(&write_preview_fixture(collapsed), 80);
            assert!(!lines[0].contains("+0/-0"), "{lines:?}");
        }
    }

    #[test]
    fn edit_write_preview_retains_bounded_output() {
        let lines = render_entry(&write_preview_fixture(false), 80);
        assert!(lines.iter().any(|line| line.contains("… +")), "{lines:?}");
        assert!(lines.iter().any(|line| line.contains("preview-0")));
        assert!(lines.iter().any(|line| line.contains("preview-29")));
        assert!(!lines.iter().any(|line| line.contains("preview-15")));
    }

    #[test]
    fn fmt_tokens_and_header_omits_zero_usage() {
        assert_eq!(fmt_tokens(12), "12");
        assert_eq!(fmt_tokens(12_000), "12K");
        let branch = BranchSegment {
            name: "tandrio-mvp".into(),
            glyphs: String::new(),
        };
        let hidden = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "",
                provider: "",
                provider_count: 0,
                effort: None,
                used: None,
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            80,
        );
        let hidden_text = status_text(&hidden);
        assert!(hidden_text.contains("tandrio-mvp"), "{hidden_text}");
        assert!(!hidden_text.contains("0 /"), "{hidden_text}");
        let shown = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "",
                provider: "",
                provider_count: 0,
                effort: None,
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/x",
                branch: None,
            },
            80,
        );
        assert!(status_text(&shown).contains("12K / 256K"));
    }

    #[test]
    fn header_keeps_context_when_left_side_needs_truncation() {
        let cwd = "~/work/ossp/tandrio/crates/tandrio/src/tui";
        let line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "",
                provider: "",
                provider_count: 0,
                effort: None,
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd,
                branch: None,
            },
            32,
        );
        let text = status_text(&line);
        assert!(text.contains("12K / 256K"), "context disappeared: {text:?}");
        assert_eq!(text, "12K / 256K · tui");
        assert!(!text.contains(cwd), "{text:?}");
        assert!(line.width() <= 32, "{line:?}");
    }

    #[test]
    fn middle_truncation_preserves_extended_graphemes() {
        let family = "👨‍👩‍👧‍👦";
        let truncated = truncate_middle(&format!("abcdef{family}"), 6);

        assert!(
            truncated.ends_with(family),
            "split emoji cluster: {truncated:?}"
        );
        assert!(display_cols(&truncated) <= 6, "{truncated:?}");
    }

    #[test]
    fn footer_model_label_qualifies_two_providers_and_keeps_implicit_bare() {
        assert_eq!(
            model_footer_label("openai", "gpt-5.1", false),
            "openai/gpt-5.1"
        );
        assert_eq!(model_footer_label("default", "gpt-5", true), "gpt-5");
        assert_eq!(
            model_status_label("instruct_model", "xisoft", 1),
            "instruct_model"
        );
        assert_eq!(
            model_status_label("gpt-5.1", "openai", 2),
            "(openai) gpt-5.1"
        );
    }

    #[test]
    fn footer_model_segment_prefixes_provider_only_when_it_fits() {
        assert_eq!(
            footer_model_segment("instruct_model", "xisoft", 1, 80),
            "instruct_model"
        );
        assert_eq!(
            footer_model_segment("instruct_model", "xisoft", 2, 80),
            "(xisoft) instruct_model"
        );
        assert_eq!(
            footer_model_segment("instruct_model", "xisoft", 2, 14),
            "instruct_model"
        );
        assert_eq!(
            footer_model_segment("Qwen/Qwen3-32B", "openai", 2, 80),
            "(openai) Qwen/Qwen3-32B"
        );
        assert_eq!(footer_model_segment("gpt-5", "", 2, 80), "gpt-5");
    }

    fn rgb(color: (u8, u8, u8)) -> ratatui::style::Color {
        ratatui::style::Color::Rgb(color.0, color.1, color.2)
    }

    fn span_fg(line: &ratatui::text::Line<'_>, needle: &str) -> ratatui::style::Color {
        line.spans
            .iter()
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in {line:?}"))
            .style
            .fg
            .unwrap_or_else(|| panic!("no foreground for {needle:?} in {line:?}"))
    }

    fn status_text(line: &ratatui::text::Line<'_>) -> String {
        line.spans.iter().map(|span| span.content.clone()).collect()
    }

    fn sample(width: usize) -> String {
        let branch = BranchSegment {
            name: "main".into(),
            glyphs: "*".into(),
        };
        let line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            width,
        );
        assert!(line.width() <= width, "{line:?}");
        status_text(&line)
    }

    fn piece_texts(line: &ratatui::text::Line<'_>) -> Vec<String> {
        line.spans
            .iter()
            .filter(|span| span.content.as_ref() != " · ")
            .map(|span| span.content.to_string())
            .collect()
    }

    #[test]
    fn status_line_orders_segments_and_skips_empty_ones() {
        let text = sample(120);
        assert_eq!(
            text,
            "(xisoft) instruct_model · high · 12K / 256K · ~/work/ossp/tandrio · ⎇ main*"
        );
        let branch = BranchSegment {
            name: "main".into(),
            glyphs: "*".into(),
        };
        let line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            120,
        );
        let spans: Vec<&str> = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(
            spans,
            [
                "(xisoft) instruct_model",
                " · ",
                "high",
                " · ",
                "12K / 256K",
                " · ",
                "~/work/ossp/tandrio",
                " · ",
                "⎇ main*",
            ]
        );
        let branch = BranchSegment {
            name: "main".into(),
            glyphs: "*".into(),
        };
        let line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 1,
                effort: None,
                used: None,
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work",
                branch: Some(&branch),
            },
            80,
        );
        let text = status_text(&line);
        assert_eq!(text, "instruct_model · ~/work · ⎇ main*");
        assert!(!text.contains("queued"));
        assert!(!text.contains("0 /"));
        assert!(line.width() <= 80, "{line:?}");
    }

    #[test]
    fn status_line_colors_each_segment() {
        let branch = BranchSegment {
            name: "main".into(),
            glyphs: String::new(),
        };
        let line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "m",
                provider: "",
                provider_count: 1,
                effort: Some("high"),
                used: Some(12),
                window: Some(100),
                threshold: 85,
                cwd: "~/x",
                branch: Some(&branch),
            },
            80,
        );
        assert_eq!(span_fg(&line, "m"), rgb(ACCENT_PRIMARY));
        assert_eq!(span_fg(&line, "high"), rgb(DIM));
        assert_eq!(span_fg(&line, " · "), rgb(DIM));
        assert_eq!(span_fg(&line, "12 / 100"), rgb(DIM));
        assert_eq!(span_fg(&line, "~/x"), rgb(TOOL_PATH));
        assert_eq!(span_fg(&line, "⎇ main"), rgb(ACCENT_PRIMARY));
        assert!(
            line.spans.iter().any(|span| span.content.as_ref() == " · "),
            "separator must be its own span: {line:?}"
        );
        assert!(line.width() <= 80, "{line:?}");
    }

    fn project_status_input() -> StatusLineInput<'static> {
        StatusLineInput {
            model_id: "Qwen3-Coder-30B-A3B-Instruct",
            provider: "",
            provider_count: 1,
            effort: None,
            used: Some(7_000),
            window: Some(131_072),
            threshold: 85,
            cwd: "/work/projects/tandrio",
            branch: None,
        }
    }

    #[test]
    fn project_status_width_boundaries() {
        let input = project_status_input();
        for (w, expected) in [
            (0, ""),
            (28, "Qwen3-Coder-30B… · 7K / 131K"),
            (29, "Qwen3-Coder… · 7K/131K · t…io"),
            (35, "Qwen3-Coder-30… · 7K/131K · tandrio"),
            (36, "Qwen3-Coder-30B… · 7K/131K · tandrio"),
            (37, "Qwen3-Coder-30B-… · 7K/131K · tandrio"),
            (47, "Qwen3-Coder-30B-A3B-Instru… · 7K/131K · tandrio"),
            (48, "Qwen3-Coder-30B-A3B-Instruct · 7K/131K · tandrio"),
            (49, "Qwen3-Coder-30B-A3B-Instruct · 7K/131K · tandrio"),
            (50, "Qwen3-Coder-30B-A3B-Instruct · 7K / 131K · tandrio"),
            (51, "Qwen3-Coder-30B-A3B-Instruct · 7K / 131K · tandrio"),
            (64, "Qwen3-Coder-30B-A3B-Instruct · 7K / 131K · tandrio"),
            (
                65,
                "Qwen3-Coder-30B-A3B-Instruct · 7K / 131K · /work/projects/tandrio",
            ),
        ] {
            let line = compose_status_line(ThemePreference::Oscura, &input, w);
            assert_eq!(status_text(&line), expected, "W={w}");
            assert!(line.width() <= w);
        }
    }

    #[test]
    fn project_status_path_components() {
        assert_eq!(footer_project_name(""), None);
        assert_eq!(footer_project_name("a/.."), None);
        assert_eq!(footer_project_name("~"), Some("~"));
        assert_eq!(footer_project_name("/"), Some("/"));
        #[cfg(windows)]
        {
            assert_eq!(footer_project_name(r"C:\"), Some(r"C:\"));
            assert_eq!(footer_project_name(r"C:\work\tandrio\"), Some("tandrio"));
        }
        #[cfg(unix)]
        assert_eq!(footer_project_name(r"/work/a\b"), Some(r"a\b"));

        for cwd in ["", "/work/a/.."] {
            let input = StatusLineInput {
                cwd,
                ..project_status_input()
            };
            let line = compose_status_line(ThemePreference::Oscura, &input, 36);
            assert_eq!(status_text(&line), "Qwen3-Coder-30B-A3B-Ins… · 7K / 131K");
        }
    }

    #[test]
    fn project_status_preserves_padding_only_for_visible_names() {
        for (cwd, w, expected) in [
            (
                "/work/ project  ",
                35,
                "Qwen3-Coder… · 7K/131K ·  project  ",
            ),
            ("/work/ project  ", 29, "Qwen3-Coder-30B-… · 7K / 131K"),
            ("/work/   ", 29, "Qwen3-Coder-30B-… · 7K / 131K"),
        ] {
            let input = StatusLineInput {
                cwd,
                ..project_status_input()
            };
            let line = compose_status_line(ThemePreference::Oscura, &input, w);
            assert_eq!(status_text(&line), expected, "{cwd:?} at W={w}");
        }
    }

    #[test]
    fn project_status_rejects_invisible_names_and_abbreviations() {
        for cwd in [
            "/work/\u{200b}项目甲  ",
            "/work/ 项目甲  \u{200b}",
            "/work/ \u{200b} ",
            "/work/\u{301}项目甲  ",
        ] {
            let input = StatusLineInput {
                cwd,
                ..project_status_input()
            };
            let line = compose_status_line(ThemePreference::Oscura, &input, 29);
            assert_eq!(
                status_text(&line),
                "Qwen3-Coder-30B-… · 7K / 131K",
                "{cwd:?}"
            );
        }
        // A literal ellipsis is a filename, not a marker inserted by truncation.
        for cwd in ["/work/…", "/work/\u{200b}甲", "/work/👩‍💻"] {
            let input = StatusLineInput {
                cwd,
                ..project_status_input()
            };
            let line = compose_status_line(ThemePreference::Oscura, &input, 29);
            assert_eq!(piece_texts(&line)[2], cwd.strip_prefix("/work/").unwrap());
        }
    }

    #[test]
    fn project_status_paths_and_graphemes() {
        for (cwd, w, expected) in [
            ("~/work/tandrio/", 51, "tandrio"),
            ("/tmp/tandrio", 51, "tandrio"),
            ("~/工作/项目甲", 36, "项目甲"),
            ("~/工作/项目甲", 30, "项…甲"),
            ("/work/e\u{301} long name 👩‍💻", 29, "e\u{301}…👩‍💻"),
            ("/work/projects/tandrio/crates", 51, "crates"),
            (
                "/work/projects/tandrio/crates",
                120,
                "/work/projects/tandrio/crates",
            ),
            ("~/work/tandrio/", 120, "~/work/tandrio/"),
        ] {
            let input = StatusLineInput {
                cwd,
                ..project_status_input()
            };
            let line = compose_status_line(ThemePreference::Oscura, &input, w);
            assert_eq!(piece_texts(&line)[2], expected, "{cwd} at W={w}");
            assert!(line.width() <= w);
        }

        let long_model = "模型👩‍💻-e\u{301}-".repeat(16);
        let long_path = format!("/work/{}甲", "long 项目👩‍💻 ".repeat(12));
        for cwd in [
            "~/work/tandrio/",
            "/tmp/tandrio",
            "~/工作/项目甲",
            "/work/e\u{301} long name 👩‍💻",
            "/work/projects/tandrio/crates",
            &long_path,
        ] {
            for model_id in [project_status_input().model_id, &long_model] {
                let input = StatusLineInput {
                    model_id,
                    cwd,
                    ..project_status_input()
                };
                for w in 0..=120 {
                    let line = compose_status_line(ThemePreference::Oscura, &input, w);
                    assert!(line.width() <= w, "{cwd} at W={w}: {line:?}");
                }
            }
        }
    }

    #[test]
    fn project_status_optional_segments() {
        let render = |input, w| compose_status_line(ThemePreference::Oscura, &input, w);
        let input = StatusLineInput {
            model_id: "m",
            ..project_status_input()
        };
        let line = render(input, 24);
        assert_eq!(status_text(&line), "m · 7K / 131K · tandrio");

        let input = StatusLineInput {
            model_id: "",
            ..project_status_input()
        };
        let line = render(input, 20);
        assert_eq!(status_text(&line), "7K / 131K · tandrio");

        let input = StatusLineInput {
            used: Some(0),
            ..project_status_input()
        };
        let line = render(input, 36);
        assert_eq!(piece_texts(&line)[1], "0/131K");

        let input = StatusLineInput {
            window: None,
            ..project_status_input()
        };
        let line = render(input, 36);
        assert_eq!(piece_texts(&line)[1], "7K");

        let input = StatusLineInput {
            used: None,
            ..project_status_input()
        };
        let line = render(input, 36);
        assert_eq!(piece_texts(&line).len(), 2);
        assert_eq!(piece_texts(&line)[1], "tandrio");
        assert!(!status_text(&line).contains('/'));
        assert_eq!(status_text(&line), piece_texts(&line).join(" · "));
    }

    #[test]
    fn project_status_colors() {
        let render = |used| {
            let input = StatusLineInput {
                used: Some(used),
                window: Some(100),
                ..project_status_input()
            };
            compose_status_line(ThemePreference::Oscura, &input, 36)
        };
        let warm = render(85);
        let hot = render(95);
        assert_eq!(span_fg(&warm, "85/100"), rgb(WRITING));
        assert_eq!(span_fg(&hot, "95/100"), rgb(ACCENT_ERROR));
        assert_eq!(span_fg(&hot, "tandrio"), rgb(TOOL_PATH));
        assert_eq!(span_fg(&hot, " · "), rgb(DIM));
        assert_eq!(hot.spans[0].style.fg, Some(rgb(ACCENT_PRIMARY)));
    }

    #[test]
    fn status_line_drops_in_spec_order() {
        let full = sample(120);
        let full_cols = display_cols(&full);
        assert_eq!(full_cols, 75, "full sample columns");

        let without_branch = sample(full_cols - 1);
        assert_eq!(
            without_branch,
            "(xisoft) instruct_model · high · 12K / 256K · ~/work/ossp/tandrio"
        );
        assert!(!without_branch.contains('⎇'));
        assert!(!without_branch.contains("main"));

        let without_effort = sample(display_cols(&without_branch) - 1);
        assert_eq!(
            without_effort,
            "(xisoft) instruct_model · 12K / 256K · ~/work/ossp/tandrio"
        );
        assert!(!without_effort.contains("high"));
        assert!(!without_effort.contains("hi"));

        let bare = sample(display_cols(&without_effort) - 1);
        assert_eq!(bare, "instruct_model · 12K / 256K · ~/work/ossp/tandrio");
        assert!(!bare.contains("xisoft"));
        assert!(!bare.contains('…'));

        let cwd_width = display_cols(&bare) - 1;
        let branch = BranchSegment {
            name: "main".into(),
            glyphs: "*".into(),
        };
        let cwd_line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            cwd_width,
        );
        assert!(cwd_line.width() <= cwd_width, "{cwd_line:?}");
        let cwd_parts = piece_texts(&cwd_line);
        assert_eq!(cwd_parts[0], "instruct_model");
        assert_eq!(cwd_parts[1], "12K / 256K");
        assert_eq!(cwd_parts[2], "tandrio");
        assert!(!status_text(&cwd_line).contains("high"));
        assert!(!status_text(&cwd_line).contains("xisoft"));
        assert!(!status_text(&cwd_line).contains('⎇'));

        let bare_tokens_cols = display_cols("instruct_model · 12K / 256K");
        let model_width = bare_tokens_cols - 1;
        let model_line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            model_width,
        );
        assert!(model_line.width() <= model_width, "{model_line:?}");
        let model_parts = piece_texts(&model_line);
        assert_eq!(model_parts.len(), 2, "{model_parts:?}");
        let model_budget = model_width - display_cols(" · 12K / 256K");
        assert_eq!(
            model_parts[0],
            crate::extensions_ui::truncate_ellipsis("instruct_model", model_budget)
        );
        assert!(model_parts[0].contains('…'), "{model_parts:?}");
        assert_ne!(model_parts[0], "instruct_model");
        assert_eq!(model_parts[1], "12K / 256K");
        assert!(!status_text(&model_line).contains("~/"));
        assert!(!status_text(&model_line).contains("high"));
        assert!(!status_text(&model_line).contains("xisoft"));

        let token_width = 4 + display_cols(" · ") + display_cols("12K / 256K") - 1;
        let token_line = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            token_width,
        );
        assert!(token_line.width() <= token_width, "{token_line:?}");
        let token_parts = piece_texts(&token_line);
        assert_eq!(token_parts.len(), 2, "{token_parts:?}");
        assert_eq!(display_cols(&token_parts[0]), 4, "{token_parts:?}");
        assert_eq!(
            token_parts[0],
            crate::extensions_ui::truncate_ellipsis("instruct_model", 4)
        );
        assert!(token_parts[1].contains('…'), "{token_parts:?}");
        assert_ne!(token_parts[1], "12K / 256K");
        assert!(!status_text(&token_line).contains("high"));
        assert!(!status_text(&token_line).contains("~/"));
        assert_eq!(token_line.spans[2].style.fg, Some(rgb(DIM)));

        let clipped = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: Some(12_000),
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            3,
        );
        assert!(clipped.width() <= 3, "{clipped:?}");
        assert_eq!(clipped.spans.len(), 1, "{clipped:?}");
        assert_eq!(clipped.spans[0].style.fg, Some(rgb(ACCENT_PRIMARY)));
        assert_eq!(
            clipped.spans[0].content.as_ref(),
            crate::extensions_ui::truncate_ellipsis("instruct_model", 3)
        );
        assert!(!status_text(&clipped).contains("12K"));
        assert!(!status_text(&clipped).contains("high"));
        assert!(!status_text(&clipped).contains("~/"));
        assert!(!status_text(&clipped).contains("xisoft"));

        let branch = BranchSegment {
            name: "main".into(),
            glyphs: "*".into(),
        };
        let no_tokens = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "instruct_model",
                provider: "xisoft",
                provider_count: 2,
                effort: Some("high"),
                used: None,
                window: Some(256_000),
                threshold: 85,
                cwd: "~/work/ossp/tandrio",
                branch: Some(&branch),
            },
            120,
        );
        let no_token_text = status_text(&no_tokens);
        assert!(!no_token_text.contains(" / "));
        assert!(!no_token_text.contains("12K"));
        assert!(!no_token_text.contains("256"));
        assert!(no_token_text.contains("high"));
        assert!(no_tokens.width() <= 120);

        let zero_window = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "m",
                provider: "",
                provider_count: 1,
                effort: None,
                used: Some(12),
                window: Some(0),
                threshold: 85,
                cwd: "",
                branch: None,
            },
            40,
        );
        assert!(status_text(&zero_window).contains("12 / 0"));
        assert_eq!(span_fg(&zero_window, "12 / 0"), rgb(DIM));
        assert!(zero_window.width() <= 40);

        let unknown_window = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "m",
                provider: "",
                provider_count: 1,
                effort: None,
                used: Some(12),
                window: None,
                threshold: 85,
                cwd: "",
                branch: None,
            },
            40,
        );
        assert!(status_text(&unknown_window).contains("12"));
        assert!(!status_text(&unknown_window).contains('/'));
        assert_eq!(span_fg(&unknown_window, "12"), rgb(DIM));
        assert!(unknown_window.width() <= 40);

        // 95% exactly, and the window stays under the summary reserve.
        let hot = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "m",
                provider: "",
                provider_count: 1,
                effort: None,
                used: Some(95),
                window: Some(100),
                threshold: 85,
                cwd: "",
                branch: None,
            },
            40,
        );
        assert!(status_text(&hot).contains("95 / 100"));
        assert_eq!(span_fg(&hot, "95 / 100"), rgb(ACCENT_ERROR));

        // At the threshold and below 95%, still under the summary reserve.
        let warm = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "m",
                provider: "",
                provider_count: 1,
                effort: None,
                used: Some(85),
                window: Some(100),
                threshold: 85,
                cwd: "",
                branch: None,
            },
            40,
        );
        assert!(status_text(&warm).contains("85 / 100"));
        assert_eq!(span_fg(&warm, "85 / 100"), rgb(WRITING));

        let empty = compose_status_line(
            ThemePreference::Oscura,
            &StatusLineInput {
                model_id: "",
                provider: "xisoft",
                provider_count: 2,
                effort: None,
                used: None,
                window: Some(256_000),
                threshold: 85,
                cwd: "",
                branch: None,
            },
            80,
        );
        assert_eq!(empty.width(), 0);
        assert!(empty.spans.is_empty(), "{empty:?}");
    }

    #[test]
    fn permission_mode_notices_and_cycle() {
        assert_eq!(
            permission_toggle_notice(true, true),
            "\u{26A0} Always-approve ON: all tool actions auto-run"
        );
        assert_eq!(
            permission_toggle_notice(true, false),
            "\u{2713} Always-approve: off"
        );
        assert_eq!(
            permission_toggle_notice(false, true),
            "\u{26A0} Accept-edits ON: file edits auto-run"
        );
        assert_eq!(
            permission_toggle_notice(false, false),
            "\u{2713} Accept-edits: off"
        );
        assert!(
            !permission_toggle_notice(true, true).contains("auto-approve"),
            "scrollback/toast copy must use always-approve, not auto-approve"
        );
        assert_eq!(permission_toggle_kind(true, true), ToastKind::Danger);
        assert_eq!(permission_toggle_kind(false, true), ToastKind::Permission);
        assert_eq!(permission_toggle_kind(true, false), ToastKind::Info);
        assert_eq!(
            cycle_permission_mode(false, false, false),
            (false, true, false)
        );
        assert_eq!(
            cycle_permission_mode(false, true, false),
            (false, false, true)
        );
        assert_eq!(
            cycle_permission_mode(false, false, true),
            (true, false, false)
        );
        assert_eq!(
            cycle_permission_mode(true, false, false),
            (false, false, false)
        );
        assert_eq!(
            cycle_permission_mode(true, true, false),
            (false, false, false)
        );
        assert_eq!(
            permission_cycle_notice(false, true, false),
            "\u{26A0} Accept-edits ON: file edits auto-run"
        );
        assert_eq!(
            permission_cycle_notice(false, false, true),
            "\u{26A0} Auto ON: safe actions run, others may need review"
        );
        assert_eq!(
            permission_cycle_notice(true, false, false),
            "\u{26A0} Always-approve ON: all tool actions auto-run"
        );
        assert_eq!(
            permission_cycle_notice(false, false, false),
            "\u{2713} Permission mode: Default"
        );
        assert_eq!(permission_cycle_kind(false, false, false), ToastKind::Info);
        assert_eq!(
            permission_cycle_kind(false, false, true),
            ToastKind::Permission
        );
    }

    #[test]
    fn user_lines_use_codex_prefix_and_hanging_indent() {
        let mut t = TranscriptModel::default();
        t.echo_user(&"x".repeat(70), chrono::Local::now());
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(
            painted[0]
                .spans
                .first()
                .is_some_and(|span| span.text == "› "),
            "first user row starts with › "
        );
        assert_eq!(
            painted[0].spans.first().map(|span| span.style.role),
            Some(SpanRole::ToolIndicator)
        );
        let wrapped = painted
            .iter()
            .filter(|line| {
                line.spans
                    .iter()
                    .any(|span| span.text.contains('x') || span.text == "  ")
            })
            .count();
        assert!(wrapped >= 2, "70 x's must wrap after reserving › ");
        let cont = painted
            .iter()
            .find(|line| line.spans.first().is_some_and(|span| span.text == "  "))
            .expect("hanging indent on wrapped user row");
        assert_eq!(cont.spans[0].style.role, SpanRole::ToolIndicator);
        let copied: String = painted
            .iter()
            .filter_map(|line| line.selectable.as_ref().map(|sel| sel.text.as_str()))
            .collect();
        assert!(
            !copied.contains('›'),
            "copy must omit the user prefix: {copied:?}"
        );
        assert!(copied.contains('x'), "{copied:?}");
    }

    #[test]
    fn transcript_user_and_tool_structure() {
        let mut t = TranscriptModel::default();
        t.echo_user("你是谁？", chrono::Local::now());
        t.set_permission_ask("list_dir", ".");
        t.permission_resolved(true);
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "list_dir".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: ". (2 entries)".into(),
                preview: "a.rs\nb.rs".into(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let lines = render_transcript(&t, 80);
        assert!(lines.iter().any(|l| l.contains("你是谁？")));
        assert!(lines.iter().any(|line| line == "◆ List  . (2 entries)"));
    }

    #[test]
    fn long_command_output_keeps_head_and_tail_with_hidden_line_count() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: (0..12)
                    .map(|i| format!("line-{i}\n"))
                    .collect::<Vec<_>>()
                    .concat(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let lines = render_transcript(&t, 80);
        assert!(lines[0].contains("Run") && !lines[0].contains("running"));
        assert!(lines
            .iter()
            .any(|line| line.trim_start_matches('│').trim() == "… 4 rows hidden"));
        assert!(lines.iter().any(|line| line.contains("line-0")));
        assert!(lines.iter().any(|line| line.contains("line-3")));
        assert!(!lines.iter().any(|line| line.contains("line-4")));
        assert!(!lines.iter().any(|line| line.contains("line-7")));
        assert!(lines.iter().any(|line| line.contains("line-8")));
        assert!(lines.iter().any(|line| line.contains("line-11")));
    }

    #[test]
    fn successful_collapsed_read_uses_basename_without_ok_suffix() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "read_file".into(),
                summary: "src/tui/tool.rs".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "read_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "src/tui/tool.rs (131-170 of 195)".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let lines = render_transcript(&t, 80);
        assert_eq!(lines, ["◆ Read  tool.rs (131-170 of 195)"]);
    }

    #[test]
    fn long_search_title_stays_on_one_line_and_preserves_location_and_matches() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "grep".into(),
                summary: r#""fn span_style|fn code_style|fn link_style|SpanRole::" in crates/tandrio/src/tui/markdown.rs"#.into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "grep".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "19 matches".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let lines = render_transcript(&t, 80);

        assert_eq!(lines.len(), 1, "search title wrapped: {lines:?}");
        assert!(
            lines[0].contains('…'),
            "pattern was not compacted: {lines:?}"
        );
        assert!(
            lines[0].contains("crates/tandrio/src/tui/markdown.rs"),
            "location disappeared: {lines:?}"
        );
        assert!(
            lines[0].ends_with("(19 matches)"),
            "count disappeared: {lines:?}"
        );
        assert!(
            display_cols(&lines[0]) <= 80,
            "title exceeded width: {lines:?}"
        );
    }

    #[test]
    fn expanded_list_shows_every_entry_without_hidden_output_marker() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "list_dir".into(),
                summary: ".".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "list_dir".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: ". (12 entries)".into(),
                preview: (0..12)
                    .map(|i| format!("dir-{i}/\n"))
                    .collect::<Vec<_>>()
                    .concat(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);
        let lines = render_transcript(&t, 80);
        assert_eq!(lines[0], "◆ List  . (12 entries)");
        assert!(lines.iter().any(|line| line.contains("dir-0/")));
        assert!(lines.iter().any(|line| line.contains("dir-11/")));
        assert!(!lines.iter().any(|line| line.contains("… +")));
        assert!(!lines.iter().any(|line| line.contains("output truncated")));
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("│ ")).count(),
            12
        );
    }

    #[test]
    fn cjk_user_line_keeps_timestamp_in_right_column() {
        let mut t = TranscriptModel::default();
        let ts = chrono::Local::now();
        t.echo_user(
            "我是 **Tandrio**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。",
            ts,
        );
        let stamp = ts.format("%H:%M").to_string();
        let stamp = stamp.trim();
        let lines = render_transcript(&t, 80);
        for line in &lines {
            assert!(!line.contains("23/2026"), "{line}");
            assert!(
                unicode_width::UnicodeWidthStr::width(line.as_str()) <= 80,
                "{line}"
            );
            if line.contains(stamp) {
                let tail = if line.len() >= 11 {
                    &line[line.len() - 11..]
                } else {
                    ""
                };
                assert!(
                    tail.contains(stamp),
                    "timestamp must sit in the right 11 cols: {line}"
                );
                assert!(!line[..line.len() - 11].contains(stamp), "{line}");
            }
        }
        assert!(lines.iter().any(|l| l.contains(stamp)));
    }

    #[test]
    fn assistant_keeps_markdown_marks() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "**hi**\n*em*\n`code`".into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(painted[0]
            .spans
            .iter()
            .any(|s| s.style.bold && s.text.contains("hi")));
        assert!(painted_text(&painted[0]).contains("hi"));
        assert!(!painted_text(&painted[0]).contains("**"));
        assert!(painted[1].spans.iter().any(|s| s.style.italic));
        assert_eq!(
            painted[2]
                .spans
                .iter()
                .find(|s| !s.text.trim().is_empty())
                .map(|s| s.style.role),
            Some(SpanRole::InlineCode)
        );
        let lines = render_transcript(&t, 80);
        assert!(lines.iter().any(|l| l.contains("hi") && !l.contains("**")));
    }

    #[test]
    fn thought_header_and_fold_rendering() {
        let mut t = TranscriptModel::default();
        let start = std::time::Instant::now();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "secret plan".into(),
            },
            chrono::Local::now(),
            start,
        );
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thinking…"]);

        let later = start + std::time::Duration::from_millis(3200);
        t.apply_event(
            &SessionEvent::TextDelta { text: "hi".into() },
            chrono::Local::now(),
            later,
        );
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thought for 3s"]);
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(painted[0].spans.iter().any(|span| {
            span.text == "Thought" && span.style.bold && span.style.role == SpanRole::Plain
        }));
        assert!(painted[0]
            .spans
            .iter()
            .any(|span| { span.text == " for 3s" && span.style.role == SpanRole::ToolAuxiliary }));
        assert!(!render_transcript(&t, 80)
            .iter()
            .any(|line| line.contains("secret plan")));

        let id = match &t.entries()[0] {
            TranscriptEntry::Thought { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        t.toggle_collapsed(id);
        let lines = render_entry(&t.entries()[0], 80);
        assert_eq!(lines[0], "◆ Thought for 3s");
        assert_eq!(lines[1], "│");
        assert!(lines.iter().any(|line| line.contains("secret plan")));
        assert!(
            lines.iter().skip(2).all(|line| line.starts_with("│ ")),
            "expanded thought body keeps the rail under the diamond: {lines:?}"
        );
    }

    #[test]
    fn expanded_thought_without_text_is_unavailable() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[protocol::ConversationItem::Reasoning(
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
        let id = match &t.entries()[0] {
            TranscriptEntry::Thought { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        t.toggle_collapsed(id);
        assert_eq!(
            render_entry(&t.entries()[0], 80),
            ["◆ Thought", "│", "│ Thought details unavailable"]
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(matches!(painted[0].frame, ToolFrame::None));
        assert!(matches!(
            painted[2].frame,
            ToolFrame::Rail {
                indent: BODY_RAIL_INDENT,
                ..
            }
        ));
        assert!(painted[0].header.is_some_and(|header| header.expanded));

        let member = render_activity_member(&t.entries()[0], 80, None);
        let visuals: Vec<_> = member
            .iter()
            .map(PaintedLine::visual_text)
            .filter(|text| !text.is_empty())
            .collect();
        assert!(
            visuals.first().is_some_and(|line| line.starts_with('◆')),
            "an expanded thought title stays in the collapsed column: {visuals:?}"
        );
        assert!(
            visuals.iter().skip(2).all(|line| line.starts_with("│ ")),
            "an expanded thought body keeps the rail under the diamond: {visuals:?}"
        );
    }

    #[test]
    fn collapsed_tool_renders_header_only() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "line-0\nline-1\n".into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let id = match &t.entries()[0] {
            TranscriptEntry::Tool { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        t.set_collapsed(id, true);
        let lines = render_entry(&t.entries()[0], 80);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("Run") && !lines[0].contains("running"));
        assert!(!lines.iter().any(|line| line.contains("line-0")));
    }

    #[test]
    fn agent_activity_handles_live_and_preformatted_summaries() {
        for (name, summary, expected) in [
            ("bash", "Run the daemon.", "Run the daemon."),
            ("bash", "cargo test", "Run cargo test"),
            (
                "load_skill",
                "Skill review  loading",
                "Skill review loading",
            ),
            ("load_skill", "review", "Skill review"),
            ("todo_write", "todos", "Updating todos…"),
            (
                "docs__search",
                "MCP · docs / search · running",
                "MCP · docs / search · running",
            ),
            ("custom", "custom", "custom"),
        ] {
            assert_eq!(
                subagent_activity_text(None, Some(name), Some(summary)).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn generic_header_does_not_echo_the_tool_id() {
        for (name, label) in [("ask_user", "Ask user"), ("custom", "custom running")] {
            let spans = tool_header_spans(name, name, ToolStatus::Running, 80, true);
            let line: String = spans.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(line, format!("◆ {label}"));
        }
    }

    #[test]
    fn bash_titles_match_a_whole_run_verb_without_changing_commands() {
        for (description, detail) in [
            ("Run", ""),
            ("  rUn  ", ""),
            ("run tests", "tests"),
            ("RUN\tchecks", "checks"),
            ("Runner status", "Runner status"),
            ("运行测试", "运行测试"),
        ] {
            let summary = format!("{description}\n$ cargo test");
            assert_eq!(
                split_tool_header("bash", &summary, None),
                (detail, Some("cargo test"))
            );
            let display =
                tools::started_display("bash", &serde_json::json!({"command": "cargo test"}));
            assert_eq!(
                split_tool_header("bash", description, display.as_ref()),
                (detail, None)
            );
        }
        assert_eq!(tool_activity_text("bash", "run tests"), "run tests");
        assert_eq!(tool_activity_text("bash", "RUN"), "RUN");
        for prefix in ["Run ", "run "] {
            let command = format!(
                "{prefix}{}界",
                "x".repeat(tools::MAX_DISPLAY_BYTES - prefix.len() - 1)
            );
            let display =
                tools::started_display("bash", &serde_json::json!({"command": command})).unwrap();
            assert_eq!(
                split_tool_header("bash", &command, Some(&display)),
                (command.as_str(), None)
            );
            assert_eq!(
                split_tool_header("bash", "Run tests", Some(&display)),
                ("tests", None)
            );
        }
    }

    #[test]
    fn bash_description_does_not_repeat_the_run_label() {
        let summary = "Run the daemon.\n$ daemon start";
        let t = bash_entry(summary, "", true);
        let painted = render_entry_painted(&t.entries()[0], 80);
        let header = painted_text(&painted[0]);
        assert!(header.contains("Run  the daemon."), "{header}");
        assert_eq!(
            subagent_activity_text(None, Some("bash"), Some(summary)).as_deref(),
            Some("Run the daemon.")
        );
        assert_eq!(
            split_tool_header("bash", "Run script", None).0,
            "Run script"
        );
        let display = ToolDisplayData::Execute(tools::ExecuteDisplay {
            command: "Run script".into(),
            task_id: None,
            terminal_id: None,
        });
        assert_eq!(
            split_tool_header("bash", "Run the daemon.", Some(&display)),
            ("the daemon.", None)
        );
        assert_eq!(
            split_tool_header("bash", "Run script", Some(&display)),
            ("Run script", None)
        );
        assert_eq!(
            subagent_activity_text(None, Some("read_file"), Some("Read me.txt")).as_deref(),
            Some("Read · Read me.txt")
        );
    }

    #[test]
    fn bash_description_stays_on_header_and_command_goes_to_dim_output() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "查看最近提交，了解提交风格\n$ git log --oneline -3".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "638bdc2 feat: add always allow\n".into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "查看最近提交，了解提交风格\n$ git log --oneline -3".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let painted = render_entry_painted(&t.entries()[0], 80);
        let header = painted
            .iter()
            .find(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .expect("tool header");
        let header_text = painted_text(header);
        assert!(
            header_text.contains("查看最近提交，了解提交风格"),
            "description missing from header: {header_text:?}"
        );
        assert!(
            !header_text.contains("git log"),
            "command leaked into header: {header_text:?}"
        );
        assert!(
            header_text.contains("Run") && !header_text.contains(" ok"),
            "successful bash should not show an ok suffix: {header_text:?}"
        );
        assert_eq!(
            painted
                .iter()
                .filter(|line| matches!(line.style, LineStyle::ToolHeader(_)))
                .count(),
            1,
            "header should be a single line: {painted:?}"
        );

        let command = painted
            .iter()
            .find(|line| {
                line.style == LineStyle::ToolOutput && painted_text(line).contains("git log")
            })
            .expect("command in expanded output");
        let command_text = command.visual_text();
        assert!(
            command_text.starts_with("│ "),
            "command should stay inside the tool frame: {command_text:?}"
        );
        assert!(
            command_text.contains("$ git log --oneline -3"),
            "command missing $ prompt: {command_text:?}"
        );
        assert!(
            painted
                .iter()
                .any(|line| line.style == LineStyle::ToolOutput
                    && painted_text(line).contains("638bdc2")),
            "stdout should remain in dim output"
        );
    }

    #[test]
    fn bash_display_output_strips_only_trailing_success_exit() {
        assert_eq!(bash_display_output("exit: 0"), "");
        assert_eq!(bash_display_output("exit: 0\n"), "");
        assert_eq!(bash_display_output("a.rs\nb.rs\n\nexit: 0"), "a.rs\nb.rs");
        assert_eq!(bash_display_output("hello\nexit: 0"), "hello");
        assert_eq!(bash_display_output("exit: 1"), "exit: 1");
        assert_eq!(bash_display_output("boom\nexit: 2"), "boom\nexit: 2");
        assert_eq!(
            bash_display_output("printed exit: 0\nexit: 0"),
            "printed exit: 0"
        );
        assert_eq!(
            bash_display_output("exit: 0 still running"),
            "exit: 0 still running"
        );
    }

    fn bash_entry(summary: &str, preview: &str, ok: bool) -> TranscriptModel {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: summary.into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok,
                outcome: if ok {
                    InvocationOutcome::Succeeded
                } else {
                    InvocationOutcome::Failed
                },
                summary: summary.into(),
                preview: preview.into(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t
    }

    #[test]
    fn expanded_bash_uses_a_continuous_tool_frame() {
        let t = bash_entry(
            "查看变更\n$ git diff crates/tandrio/src/tui/card.rs",
            "diff --git a/card.rs b/card.rs\n+added\n-removed",
            true,
        );

        let expanded = render_entry(&t.entries()[0], 80);
        assert!(
            expanded.first().is_some_and(|line| line.starts_with('◆')),
            "expanded title stays in the collapsed column: {expanded:?}"
        );
        assert!(
            expanded
                .iter()
                .skip(1)
                .all(|line| line == "│" || line.starts_with("│ ")),
            "body rows keep the rail under the diamond: {expanded:?}"
        );
        assert!(
            expanded.iter().any(|line| line == "│"),
            "the command/output boundary keeps a framed blank row: {expanded:?}"
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(matches!(painted[0].frame, ToolFrame::None));
        assert!(
            painted
                .iter()
                .skip(1)
                .all(|line| line.frame != ToolFrame::None),
            "expanded body rows carry frame metadata"
        );

        let mut collapsed = t;
        let id = collapsed.interactive_ids()[0];
        collapsed.set_collapsed(id, true);
        assert!(
            render_entry(&collapsed.entries()[0], 80)
                .iter()
                .all(|line| !line.starts_with("│ ")),
            "collapsed summaries must stay compact"
        );
    }

    #[test]
    fn dim_style_uses_tool_auxiliary_without_ansi_dim() {
        let style = dim_style();
        assert_eq!(style.role, SpanRole::ToolAuxiliary);
        assert!(!style.dim);
    }

    #[test]
    fn bash_command_separates_prompt_path_and_body() {
        let t = bash_entry(
            "检查渲染\n$ cargo test -p tandrio crates/tandrio/src/tui/render.rs",
            "finished output",
            true,
        );
        let painted = render_entry_painted(&t.entries()[0], 100);
        let command = painted
            .iter()
            .find(|line| painted_text(line).contains("cargo test"))
            .expect("command line");
        assert!(command
            .spans
            .iter()
            .any(|span| span.style.role == SpanRole::ToolPrompt && span.text == "$ "));
        assert!(command.spans.iter().any(|span| {
            span.style.role == SpanRole::ToolPath
                && span.text.contains("crates/tandrio/src/tui/render.rs")
        }));
        let command_text: String = command
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect();
        assert!(command_text.contains("cargo test -p tandrio"));

        let output = painted
            .iter()
            .find(|line| painted_text(line).contains("finished output"))
            .expect("stdout line");
        assert!(
            output
                .spans
                .iter()
                .any(|span| { span.text.contains("finished output") && !span.style.dim }),
            "stdout should use the secondary body color, not dim text: {output:?}"
        );
    }

    #[test]
    fn diff_output_classifies_metadata_hunks_and_changes() {
        let t = bash_entry(
            "查看差异\n$ git diff",
            "diff --git a/card.rs b/card.rs\n--- a/card.rs\n+++ b/card.rs\n@@ -1 +1 @@\n-old\n+new\n context",
            true,
        );
        let painted = render_entry_painted(&t.entries()[0], 100);
        let role_for = |needle: &str| {
            painted
                .iter()
                .find(|line| painted_text(line).contains(needle))
                .and_then(|line| {
                    line.spans
                        .iter()
                        .find(|span| span.text.contains(needle))
                        .map(|span| span.style.role)
                })
                .expect("styled diff line")
        };

        assert_eq!(role_for("diff --git"), SpanRole::Plain);
        assert_eq!(role_for("--- a/"), SpanRole::Plain);
        assert_eq!(role_for("+++ b/"), SpanRole::Plain);
        assert_eq!(role_for("@@ -1"), SpanRole::Plain);
        assert_eq!(role_for("-old"), SpanRole::Plain);
        assert_eq!(role_for("+new"), SpanRole::Plain);
        assert_eq!(role_for(" context"), SpanRole::Plain);
        assert!(
            painted
                .iter()
                .filter(|line| {
                    let text = painted_text(line);
                    text.contains("+new") || text.contains("-old")
                })
                .all(|line| line.background.is_none()),
            "bash diffs must not request insert/delete backgrounds: {painted:?}"
        );
        assert!(
            painted
                .iter()
                .filter(|line| {
                    let text = painted_text(line);
                    text.contains("diff --git")
                        || text.contains("@@ -1")
                        || text.contains(" context")
                })
                .all(|line| line.background.is_none()),
            "plain bash diff rows stay uncolored"
        );
    }

    #[test]
    fn diff_output_stops_classifying_after_the_hunk_is_complete() {
        let spans = tool_output_spans(
            "bash",
            "diff --git a/card.rs b/card.rs\n--- a/card.rs\n+++ b/card.rs\n@@ -1 +1 @@\n-old\n+new\n+ordinary log",
            0,
        );
        let ordinary = spans
            .iter()
            .find(|span| span.text == "+ordinary log")
            .expect("ordinary output after diff");

        assert_eq!(ordinary.style.role, SpanRole::Plain);
    }

    #[test]
    fn diff_output_classifies_later_hunks_in_the_same_file() {
        let spans = tool_output_spans(
            "bash",
            "\
diff --git a/card.rs b/card.rs
--- a/card.rs
+++ b/card.rs
@@ -1,2 +1,2 @@
 context
-old1
+new1
@@ -20,2 +20,2 @@
 later
-old2
+new2
",
            0,
        );
        let role_for = |needle: &str| {
            spans
                .iter()
                .find(|span| span.text.contains(needle))
                .map(|span| span.style.role)
                .unwrap_or_else(|| panic!("missing {needle}: {spans:?}"))
        };

        assert_eq!(role_for("@@ -1,2"), SpanRole::Plain);
        assert_eq!(role_for("-old1"), SpanRole::Plain);
        assert_eq!(role_for("+new1"), SpanRole::Plain);
        assert_eq!(role_for("@@ -20,2"), SpanRole::Plain);
        assert_eq!(role_for("-old2"), SpanRole::Plain);
        assert_eq!(role_for("+new2"), SpanRole::Plain);
    }

    #[test]
    fn diff_output_treats_blank_context_lines_as_hunk_context() {
        let spans = tool_output_spans(
            "bash",
            "\
diff --git a/card.rs b/card.rs
--- a/card.rs
+++ b/card.rs
@@ -1,3 +1,3 @@
-old

+new
 more
",
            0,
        );
        let role_for = |needle: &str| {
            spans
                .iter()
                .find(|span| span.text.contains(needle))
                .map(|span| span.style.role)
                .unwrap_or_else(|| panic!("missing {needle}: {spans:?}"))
        };

        assert_eq!(role_for("-old"), SpanRole::Plain);
        assert_eq!(role_for("+new"), SpanRole::Plain);
        assert_eq!(role_for(" more"), SpanRole::Plain);
    }

    #[test]
    fn diff_output_keeps_later_hunk_after_localized_no_newline_marker() {
        let spans = tool_output_spans(
            "bash",
            "\
diff --git a/card.rs b/card.rs
--- a/card.rs
+++ b/card.rs
@@ -1 +1 @@
-old
+new
\\ 文件尾没有换行符
@@ -20,2 +20,2 @@
 later
-old2
+new2
",
            0,
        );
        let role_for = |needle: &str| {
            spans
                .iter()
                .find(|span| span.text.contains(needle))
                .map(|span| span.style.role)
                .unwrap_or_else(|| panic!("missing {needle}: {spans:?}"))
        };

        assert_eq!(role_for("\\ 文件尾没有换行符"), SpanRole::Plain);
        assert_eq!(role_for("@@ -20,2"), SpanRole::Plain);
        assert_eq!(role_for("-old2"), SpanRole::Plain);
        assert_eq!(role_for("+new2"), SpanRole::Plain);
    }

    #[test]
    fn diff_output_classifies_comment_deletions_and_increment_insertions_in_hunk() {
        let spans = tool_output_spans(
            "bash",
            "\
diff --git a/script.sql b/script.sql
--- a/script.sql
+++ b/script.sql
@@ -1,2 +1,2 @@
--- old comment
+++ count;
",
            0,
        );
        let role_for = |needle: &str| {
            spans
                .iter()
                .find(|span| span.text.contains(needle))
                .map(|span| span.style.role)
                .unwrap_or_else(|| panic!("missing {needle}: {spans:?}"))
        };

        assert_eq!(role_for("--- old comment"), SpanRole::Plain);
        assert_eq!(role_for("+++ count;"), SpanRole::Plain);
    }

    #[test]
    fn diff_coloring_is_gated_by_tool_profile_and_diff_header() {
        let tool = |name: &str, preview: &str| {
            let mut model = TranscriptModel::default();
            model.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c1".into(),
                    name: name.into(),
                    summary: "query".into(),
                    display: None,
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            model.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: "c1".into(),
                    name: name.into(),
                    ok: true,
                    outcome: InvocationOutcome::Succeeded,
                    summary: "query".into(),
                    preview: preview.into(),
                    preview_truncated: false,
                    display: None,
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            let id = model.interactive_ids()[0];
            model.set_collapsed(id, false);
            model
        };

        let role_for = |model: &TranscriptModel, needle: &str| {
            render_entry_painted(&model.entries()[0], 100)
                .into_iter()
                .find(|line| painted_text(line).contains(needle))
                .and_then(|line| {
                    line.spans
                        .into_iter()
                        .find(|span| span.text.contains(needle))
                        .map(|span| span.style.role)
                })
                .unwrap_or_else(|| panic!("missing {needle}"))
        };

        let read = tool("read_file", "- item\n---\n+ plus");
        assert_eq!(role_for(&read, "- item"), SpanRole::Plain);
        assert_eq!(role_for(&read, "---"), SpanRole::Plain);
        assert_eq!(role_for(&read, "+ plus"), SpanRole::Plain);

        let bash_log = bash_entry("run tests\n$ cargo test", "---\n- item\n+ plus", true);
        assert_eq!(role_for(&bash_log, "---"), SpanRole::Plain);
        assert_eq!(role_for(&bash_log, "- item"), SpanRole::Plain);
        assert_eq!(role_for(&bash_log, "+ plus"), SpanRole::Plain);

        let unknown = tool("custom_tool", "+added\n-removed");
        assert_eq!(role_for(&unknown, "+added"), SpanRole::Plain);
        assert_eq!(role_for(&unknown, "-removed"), SpanRole::Plain);
    }

    #[test]
    fn expanded_wrapped_title_keeps_a_rail_on_every_row() {
        let t = bash_entry(
            &format!("{} 摘要", "很长的工具描述".repeat(12)),
            "out",
            true,
        );
        let painted = render_entry_painted(&t.entries()[0], 36);
        let title: Vec<_> = painted
            .iter()
            .filter(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .map(PaintedLine::visual_text)
            .collect();
        assert!(
            title.len() > 1,
            "expected the expanded title to wrap: {title:?}"
        );
        assert!(
            title.iter().all(|line| !line.starts_with('│')),
            "wrapped title rows stay in the collapsed column: {title:?}"
        );
        assert!(
            title.first().is_some_and(|line| line.starts_with('◆')),
            "expanded title keeps its diamond: {title:?}"
        );
    }

    #[test]
    fn expanded_search_title_wraps_full_pattern_and_scope() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "grep".into(),
                summary: r#""fn span_style|fn code_style|fn link_style|SpanRole::" in crates/tandrio/src/tui/markdown.rs"#.into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "grep".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "19 matches".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);

        let lines = render_entry(&t.entries()[0], 80);
        assert!(lines.len() > 1, "expanded title should wrap: {lines:?}");
        assert!(
            lines[0].starts_with('◆'),
            "expanded title stays in the collapsed column: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.starts_with('│')),
            "a wrapped title has no rail: {lines:?}"
        );
        assert!(lines.iter().all(|line| display_cols(line) <= 80));
        let title = lines.join("");
        assert!(
            title.contains(r#""fn span_style|fn code_style|fn link_style|SpanRole::""#),
            "full pattern should remain visible: {lines:?}"
        );
        assert!(title.contains("crates/tandrio/src/tui/markdown.rs"));
        assert!(title.contains("(19 matches)"));
        assert!(
            !title.contains('…'),
            "expanded title must not compact: {lines:?}"
        );

        let member = render_activity_member(&t.entries()[0], 46, None);
        let member_title = member
            .iter()
            .take_while(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .collect::<Vec<_>>();
        assert!(member_title.len() > 1, "{member_title:?}");
        let pattern = member_title
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.role == SpanRole::ToolString)
            .map(|span| span.text.as_str())
            .collect::<String>();
        let full_pattern = r#""fn span_style|fn code_style|fn link_style|SpanRole::""#;
        assert_eq!(pattern.replace(' ', ""), full_pattern.replace(' ', ""));
        assert!(
            copy_painted(&member, 0, member_title.len() - 1).contains(full_pattern),
            "copying a wrapped title should restore its spaces"
        );
    }

    #[test]
    fn expanded_markdown_paths_keep_extension_with_basename() {
        let t = bash_entry(
            "查看 git 状态\n$ git status",
            "docs/superpowers/plans/2026-09-03-tool-frame-rendering.md\n\
             docs/superpowers/specs/2026-09-03-tool-frame-rendering-design.md\n",
            true,
        );
        for width in 20..=80 {
            let lines = render_entry(&t.entries()[0], width);
            for line in &lines {
                let content = line.trim().trim_start_matches('│').trim();
                assert_ne!(
                    content, ".md",
                    "width {width} orphaned a markdown extension: {lines:?}"
                );
            }
        }
    }

    #[test]
    fn tool_frame_spacer_is_not_a_content_anchor() {
        let t = bash_entry("查看差异\n$ git diff", "hello", true);
        let painted = render_entry_painted(&t.entries()[0], 80);
        let spacer = painted
            .iter()
            .find(|line| painted_text(line).trim_end_matches('│').trim().is_empty())
            .expect("command/output spacer");
        assert!(
            matches!(spacer.anchor, AnchorPoint::BeforeOutput),
            "decorative rail must not steal output offset 0: {:?}",
            spacer.anchor
        );
    }

    #[test]
    fn command_paths_ignore_flags_and_accept_quoted_forms() {
        let t = bash_entry(
            "检查渲染\n$ cargo test --path=foo/bar ./crates/tandrio \"~/work/file.rs\"",
            "done",
            true,
        );
        let command = render_entry_painted(&t.entries()[0], 120)
            .into_iter()
            .find(|line| painted_text(line).contains("cargo test"))
            .expect("command line");
        let path_text: String = command
            .spans
            .iter()
            .filter(|span| span.style.role == SpanRole::ToolPath)
            .map(|span| span.text.as_str())
            .collect();
        assert!(
            path_text.contains("./crates/tandrio"),
            "relative path missing: {command:?}"
        );
        assert!(
            command
                .spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolString
                    && span.text.contains("~/work/file.rs")),
            "quoted path should retain shell string highlighting: {command:?}"
        );
        assert!(
            command
                .spans
                .iter()
                .filter(|span| span.style.role != SpanRole::ToolPath)
                .map(|span| span.text.as_str())
                .collect::<String>()
                .contains("--path=foo/bar"),
            "flag values must not be treated as paths: {command:?}"
        );
    }

    #[test]
    fn tool_profiles_highlight_stable_path_structures() {
        let tool = |name: &str, preview: &str| {
            let mut model = TranscriptModel::default();
            model.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c1".into(),
                    name: name.into(),
                    summary: "query".into(),
                    display: None,
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            model.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: "c1".into(),
                    name: name.into(),
                    ok: true,
                    outcome: InvocationOutcome::Succeeded,
                    summary: "query".into(),
                    preview: preview.into(),
                    preview_truncated: false,
                    display: None,
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            let id = model.interactive_ids()[0];
            model.set_collapsed(id, false);
            model
        };

        for (name, preview) in [
            ("grep", "crates/tandrio/src/tui/render.rs:42:needle"),
            (
                "read_file",
                "crates/tandrio/src/tui/render.rs (1-20 of 900)",
            ),
            ("list_dir", "crates/tandrio/src/tui/"),
        ] {
            let model = tool(name, preview);
            assert!(render_entry_painted(&model.entries()[0], 100)
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.style.role == SpanRole::ToolPath));
        }

        let grep = tool("grep", "foo.rs:12:needle");
        let grep_line = render_entry_painted(&grep.entries()[0], 100)
            .into_iter()
            .find(|line| painted_text(line).contains("needle"))
            .expect("grep hit");
        assert!(
            grep_line.spans.iter().any(|span| {
                span.style.role == SpanRole::ToolPath && span.text.contains("foo.rs")
            }),
            "relative search paths should highlight: {grep_line:?}"
        );
        assert!(
            grep_line
                .spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolNumber && span.text.contains("12")),
            "search line numbers should highlight: {grep_line:?}"
        );
        assert!(
            grep_line
                .spans
                .iter()
                .any(|span| span.text.contains("needle") && span.style.role == SpanRole::Plain),
            "match text should stay body-colored: {grep_line:?}"
        );

        let read = tool(
            "read_file",
            "crates/tandrio/src/tui/render.rs (1-20 of 900)",
        );
        let read_line = render_entry_painted(&read.entries()[0], 100)
            .into_iter()
            .find(|line| painted_text(line).contains("render.rs"))
            .expect("read path");
        assert!(
            read_line.spans.iter().any(|span| {
                span.style.role == SpanRole::ToolPath
                    && span.text.contains("render.rs")
                    && !span.text.contains("1-20")
            }),
            "read range counts must not inherit the path color: {read_line:?}"
        );

        let generic = tool("custom_tool", "plain result");
        assert!(render_entry_painted(&generic.entries()[0], 100)
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.text.contains("plain result"))
            .all(|span| span.style.role == SpanRole::Plain));
    }

    #[test]
    fn grep_date_prefixed_paths_keep_path_and_line_number() {
        let spans = tool_output_spans(
            "grep",
            "2026-09-03-terminal-output-rendering-design.md:12:needle",
            0,
        );
        assert!(
            spans.iter().any(|span| {
                span.style.role == SpanRole::ToolPath
                    && span.text == "2026-09-03-terminal-output-rendering-design.md"
            }),
            "date-prefixed search paths should keep the path role: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text == "12" && span.style.role == SpanRole::ToolNumber),
            "the real line number should stay a number: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text == "needle" && span.style.role == SpanRole::Plain),
            "match text should stay body-colored: {spans:?}"
        );

        let heading = tool_output_spans(
            "grep",
            "2026-09-03-terminal-output-rendering-design.md\n12:needle",
            0,
        );
        assert!(
            heading.iter().any(|span| {
                span.text == "2026-09-03-terminal-output-rendering-design.md"
                    && span.style.role == SpanRole::ToolPath
            }),
            "heading-mode date-prefixed files should stay paths: {heading:?}"
        );
        assert!(
            heading
                .iter()
                .any(|span| span.text == "12" && span.style.role == SpanRole::ToolNumber),
            "heading-mode line numbers should still highlight: {heading:?}"
        );
    }

    #[test]
    fn grep_heading_output_styles_match_and_context_line_numbers() {
        let spans = tool_output_spans(
            "grep",
            "Found 1 matching lines\nfoo.rs\n12:needle\n13-context",
            0,
        );

        assert!(spans
            .iter()
            .any(|span| span.text == "foo.rs" && span.style.role == SpanRole::ToolPath));
        for number in ["12", "13"] {
            assert!(
                spans
                    .iter()
                    .any(|span| { span.text == number && span.style.role == SpanRole::ToolNumber }),
                "grep line number {number} should use the semantic number role: {spans:?}"
            );
        }
    }

    #[test]
    fn expanded_bash_hides_successful_exit_line() {
        let t = bash_entry("list files\n$ ls", "a.rs\nb.rs\n\nexit: 0", true);
        let lines = render_entry(&t.entries()[0], 80);
        assert!(
            lines.iter().any(|line| line.contains("a.rs")),
            "stdout missing: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("exit: 0")),
            "success exit should not appear in expanded output: {lines:?}"
        );
    }

    #[test]
    fn expanded_bash_with_only_exit_zero_has_no_output_body() {
        let t = bash_entry("noop\n$ true", "exit: 0", true);
        let lines = render_entry(&t.entries()[0], 80);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Run") && !line.contains(" ok")),
            "header missing: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("$ true")),
            "command missing: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("exit:")),
            "success-only exit should leave no output body: {lines:?}"
        );
    }

    #[test]
    fn bash_headers_omit_running_and_failed_suffixes() {
        let running = {
            let mut t = TranscriptModel::default();
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    summary: "build".into(),
                    display: None,
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            render_entry(&t.entries()[0], 80)
        };
        assert!(
            running[0].contains("Run") && running[0].contains("build"),
            "{running:?}"
        );
        assert!(
            !running[0].contains("running") && !running[0].contains("failed"),
            "running bash must not use a text suffix: {running:?}"
        );

        let failed = bash_entry("fail\n$ false", "exit: 1", false);
        let failed_lines = render_entry(&failed.entries()[0], 80);
        assert!(
            failed_lines[0].contains("Run") && !failed_lines[0].contains("failed"),
            "failed bash header must drop the failed suffix: {failed_lines:?}"
        );
        assert!(
            failed_lines.iter().any(|line| line.contains("exit: 1")),
            "nonzero exit stays in the body: {failed_lines:?}"
        );
    }

    #[test]
    fn search_headers_keep_running_suffix() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "g1".into(),
                name: "grep".into(),
                summary: "needle".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let lines = render_entry(&t.entries()[0], 80);
        assert!(
            lines[0].contains("Search") && lines[0].ends_with(" running"),
            "grep still uses tool_header_spans suffixes: {lines:?}"
        );
    }

    #[test]
    fn expanded_bash_keeps_nonzero_exit_line() {
        let t = bash_entry("fail\n$ false", "exit: 1", false);
        let lines = render_entry(&t.entries()[0], 80);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Run") && !line.contains("failed")),
            "failed bash header must drop the failed suffix: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("exit: 1")),
            "nonzero exit should stay visible: {lines:?}"
        );
    }

    #[test]
    fn collapsed_bash_hides_command_and_keeps_description_header() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "暂存所有更改并提交\n$ git add -A && git commit -m \"feat: x\"".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "暂存所有更改并提交\n$ git add -A && git commit -m \"feat: x\"".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let id = match &t.entries()[0] {
            TranscriptEntry::Tool { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        t.set_collapsed(id, true);
        let lines = render_entry(&t.entries()[0], 80);
        assert_eq!(lines, ["◆ Run  暂存所有更改并提交"]);
        assert!(!lines.iter().any(|line| line.contains("git add")));
    }

    #[test]
    fn tool_output_prefix_has_no_source_range() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "hello".into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        let output = painted
            .iter()
            .find(|line| line.style == LineStyle::ToolOutput)
            .expect("tool output line");
        assert_eq!(
            output.frame,
            ToolFrame::Rail {
                status: ToolStatus::Running,
                indent: BODY_RAIL_INDENT
            }
        );
        assert!(output
            .spans
            .iter()
            .all(|span| span.source_range.is_some() || span.text.trim().is_empty()));
        let body = output
            .spans
            .iter()
            .find(|s| s.text.contains("hello"))
            .expect("output body");
        assert_eq!(body.source_range, Some(0..5));
    }

    #[test]
    fn yesterday_timestamp_keeps_its_date_in_a_tight_gutter() {
        for (width, expected) in [(80, "Yesterday 23:59"), (40, "Yday 23:59")] {
            let mut lines = vec![painted_line(
                vec![PaintedSpan {
                    text: "a".repeat(29),
                    style: SpanStyle::default(),
                    source_range: None,
                }],
                LineStyle::Plain,
            )];
            apply_timestamp(&mut lines, Some("Yesterday 23:59"), width);
            let stamp = lines[0].timestamp.as_deref().unwrap();
            assert_eq!(stamp.trim(), expected);
            assert_eq!(
                lines[0].spans.iter().map(|s| s.text.len()).sum::<usize>() + stamp.len(),
                width
            );
        }
    }

    #[test]
    fn timestamps_require_forty_paint_columns() {
        let mut t = TranscriptModel::default();
        t.echo_user("hello", chrono::Local::now());
        let narrow = render_entry_painted(&t.entries()[0], 36);
        assert!(
            narrow[0].timestamp.is_none(),
            "inset 40-col terminals paint 36 cols and must not steal timestamp space"
        );
        let wide = render_entry_painted(&t.entries()[0], 40);
        assert!(
            wide[0].timestamp.is_some(),
            "paint width 40 (terminal 44 with hpad 2) still shows clocks"
        );
    }

    #[test]
    fn user_timestamp_yields_to_a_message_that_fits_at_full_width() {
        let text = "再帮我总结一下有哪些配置会影响启动。";
        let mut t = TranscriptModel::default();
        t.echo_user(text, chrono::Local::now());
        let lines = render_entry_painted(&t.entries()[0], 48);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].visual_text(), format!("› {text}"));
        assert!(lines[0].timestamp.is_none());
    }

    #[test]
    fn assistant_markdown_tables_align_and_fit_the_available_columns() {
        let src = "| 项目 | Limit |\n| :--- | ---: |\n| 超时 | 30 |\n| Retry | **2** |";
        let entry = finished_assistant(src);
        let lines = render_entry_painted(&entry, 22);
        let text: Vec<_> = lines.iter().map(PaintedLine::visual_text).collect();
        assert_eq!(
            text,
            [
                "项目  │ Limit",
                "──────┼──────",
                "超时  │    30",
                "Retry │     2"
            ]
        );
        assert!(lines[3]
            .spans
            .iter()
            .any(|span| span.text == "2" && span.style.bold));
    }

    #[test]
    fn assistant_markdown_table_wraps_wide_cells_without_losing_text() {
        let src = "| 项目 | 值 |\n| --- | --- |\n| 连接和读取超时时间 | 1234567890 |";
        let entry = finished_assistant(src);
        let lines = render_entry_painted(&entry, 16);
        let text: Vec<_> = lines.iter().map(PaintedLine::visual_text).collect();
        assert!(text.iter().all(|row| display_cols(row) <= 16), "{text:?}");
        assert!(text[2..].iter().all(|row| row.contains('│')), "{text:?}");
        let values: String = text[2..]
            .iter()
            .map(|row| row.split_once('│').unwrap().1.trim())
            .collect();
        assert_eq!(values, "1234567890");
    }

    fn live_assistant(text: &str) -> TranscriptEntry {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: text.into() },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.entries()[0].clone()
    }

    fn finished_assistant(text: &str) -> TranscriptEntry {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: text.into() },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: shell::TurnOutcome::Completed {
                    final_text: text.into(),
                },
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Assistant { .. }))
            .expect("assistant")
            .clone()
    }

    #[test]
    fn live_assistant_appends_streaming_cursor_span() {
        let live = render_entry_painted(&live_assistant("Hi"), 80);
        let dead = render_entry_painted(&finished_assistant("Hi"), 80);
        assert_eq!(
            live.len(),
            dead.len(),
            "must not add a PaintedLine: {live:?}"
        );
        let last = live.last().expect("line");
        let cursor_idx = last
            .spans
            .iter()
            .position(|s| s.style.role == SpanRole::StreamingCursor)
            .expect("cursor span");
        let span = &last.spans[cursor_idx];
        assert_eq!(span.text, " ");
        assert_eq!(span.source_range, None);
        assert!(
            last.spans[..cursor_idx]
                .iter()
                .any(|s| s.text.contains("Hi")),
            "cursor after Hi: {:?}",
            last.spans
        );
        assert_eq!(
            last.spans.get(cursor_idx + 1),
            None,
            "assistant text does not pad a timestamp gutter: {:?}",
            last.spans
        );
    }

    #[test]
    fn finished_assistant_has_no_streaming_cursor() {
        let dead = render_entry_painted(&finished_assistant("Hi"), 80);
        for line in &dead {
            assert!(
                line.spans.iter().all(|s| !matches!(
                    s.style.role,
                    SpanRole::StreamingCursor | SpanRole::StreamingTail
                )),
                "{line:?}"
            );
        }
    }

    #[test]
    fn live_assistant_full_width_pulses_last_grapheme() {
        let text = "xxxxxxxxxxxxxxxxxxxx";
        let width = 20;
        let live = render_entry_painted(&live_assistant(text), width);
        let dead = render_entry_painted(&finished_assistant(text), width);
        assert_eq!(
            live.len(),
            dead.len(),
            "full width must not wrap a caret row"
        );
        let last = live.last().expect("line");
        let span = last.spans.last().expect("tail");
        assert_eq!(span.text, "x");
        assert_eq!(span.style.role, SpanRole::StreamingTail);
        assert!(span.source_range.is_some(), "{span:?}");
    }

    #[test]
    fn live_assistant_omits_timestamp() {
        let live = render_entry_painted(&live_assistant("Hi"), 80);
        assert!(
            live.iter().all(|line| line.timestamp.is_none()),
            "assistant text has no clock: {live:?}"
        );
        assert!(
            live[0]
                .spans
                .iter()
                .all(|s| s.style.role != SpanRole::StreamingTail),
            "tail stays in the content: {:?}",
            live[0]
        );
        let cursor = live[0]
            .spans
            .iter()
            .find(|s| s.style.role == SpanRole::StreamingCursor)
            .expect("cursor in content");
        assert_eq!(cursor.text, " ");
    }

    #[test]
    fn user_timestamp_padding_is_plain() {
        let mut t = TranscriptModel::default();
        t.echo_user("**bold**", chrono::Local::now());
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(painted[0].timestamp.is_some());
        let pad = painted[0]
            .spans
            .iter()
            .find(|s| {
                s.style.role != SpanRole::StreamingCursor
                    && s.text.chars().all(|c| c == ' ')
                    && !s.text.is_empty()
            })
            .expect("timestamp pad");
        assert!(!pad.style.bold);
        assert!(!pad.style.italic);
        assert_eq!(pad.style.role, SpanRole::Plain);
        assert_eq!(pad.source_range, None);
    }

    fn task_entry(name: &str, display: ToolDisplayData) -> TranscriptModel {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: name.into(),
                summary: name.into(),
                display: Some(display.clone()),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: name.into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: name.into(),
                preview: String::new(),
                preview_truncated: false,
                display: Some(display),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t
    }

    #[test]
    fn expanded_read_search_edit_and_write_separate_title_from_body() {
        use tools::{
            EditDisplay, EditKind, SearchDisplay, SearchGroup, SearchLine, SearchLineKind,
        };

        let read = task_entry(
            "read_file",
            ToolDisplayData::Read(ReadDisplay {
                path: "src/read.rs".into(),
                start_line: 1,
                total_lines: 1,
                content: "fn read() {}".into(),
                truncated: false,
            }),
        )
        .entries()[0]
            .clone();
        let search = task_entry(
            "grep",
            ToolDisplayData::Search(SearchDisplay {
                pattern: "needle".into(),
                scope: "src".into(),
                groups: vec![SearchGroup {
                    path: "src/search.rs".into(),
                    lines: vec![SearchLine {
                        line_number: 1,
                        kind: SearchLineKind::Match,
                        text: "needle".into(),
                        matched_ranges: std::iter::once(0..6).collect(),
                    }],
                }],
                truncated: false,
            }),
        )
        .entries()[0]
            .clone();
        let edit = edit_fixture(false, 1);
        let write = task_entry(
            "write_file",
            ToolDisplayData::Edit(EditDisplay {
                path: "src/write.rs".into(),
                kind: EditKind::Create,
                prior_existence_unknown: false,
                hunks: Vec::new(),
                additions: 0,
                deletions: 0,
                line_count: Some(1),
                preview: Some("fn write() {}".into()),
            }),
        )
        .entries()[0]
            .clone();

        for (name, mut entry) in [
            ("Read", read),
            ("Search", search),
            ("Edit", edit),
            ("Write", write),
        ] {
            if let TranscriptEntry::Tool { collapsed, .. } = &mut entry {
                *collapsed = false;
            }
            let lines = render_entry_painted(&entry, 80);
            let first_body = lines
                .iter()
                .position(|line| {
                    line.style == LineStyle::ToolOutput
                        && line.spans.iter().any(|span| !span.text.is_empty())
                })
                .unwrap();
            assert!(first_body >= 2, "{name}: {lines:?}");
            assert!(
                lines[first_body - 1].spans.is_empty(),
                "{name} needs a blank row before body: {lines:?}"
            );
            assert_eq!(lines[first_body - 1].anchor, AnchorPoint::BeforeOutput);
            assert_eq!(lines[first_body - 1].visual_text(), "│");

            if let TranscriptEntry::Tool { collapsed, .. } = &mut entry {
                *collapsed = true;
            }
            assert_eq!(render_entry_painted(&entry, 80).len(), 1, "{name}");
        }
    }

    #[test]
    fn records_5a_hidden_rows() {
        let mut entry = task_entry(
            "bash",
            ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "printf output".into(),
                task_id: Some("b-123".into()),
                terminal_id: None,
            }),
        )
        .entries()[0]
            .clone();
        if let TranscriptEntry::Tool {
            output,
            output_truncated,
            collapsed,
            ..
        } = &mut entry
        {
            *output = "stdout-line\n".into();
            *output_truncated = true;
            *collapsed = false;
        }
        let lines = render_entry(&entry, 80);
        let row = |needle: &str| lines.iter().position(|line| line.contains(needle)).unwrap();
        assert!(row("$ printf output") < row("stdout-line"), "{lines:?}");
        assert!(row("stdout-line") < row("b-123"), "{lines:?}");
        assert!(row("b-123") < row("… output truncated"), "{lines:?}");

        if let TranscriptEntry::Tool { output, .. } = &mut entry {
            *output = (0..20)
                .map(|index| format!("stdout-{index}"))
                .collect::<Vec<_>>()
                .join("\n");
        }
        let clipped = render_entry(&entry, 80);
        let visible_indices: Vec<usize> = clipped
            .iter()
            .filter_map(|row| row.split_once("stdout-")?.1.trim().parse().ok())
            .collect();
        assert_eq!(visible_indices, [0, 1, 2, 3, 16, 17, 18, 19]);
        assert!(
            clipped.iter().any(|row| row.contains("… 12 rows hidden")),
            "{clipped:?}"
        );
        let row = |needle: &str| {
            clipped
                .iter()
                .position(|line| line.contains(needle))
                .unwrap()
        };
        assert!(row("stdout-0") < row("… 12 rows hidden"), "{clipped:?}");
        assert!(row("… 12 rows hidden") < row("stdout-19"), "{clipped:?}");
        assert!(row("stdout-19") < row("b-123"), "{clipped:?}");
        assert!(row("b-123") < row("… output truncated"), "{clipped:?}");
    }

    #[test]
    fn task_display_vte_keeps_final_progress_and_status_text() {
        let t = task_entry(
            "get_task_output",
            ToolDisplayData::Task(TaskDisplay {
                tasks: vec![TaskItem {
                    id: "b-a".into(),
                    output_truncated: false,
                    status: ToolDisplayStatus::Running,
                    output: "10%\r20%\n".into(),
                }],
            }),
        );
        let lines = render_entry(&t.entries()[0], 80);
        assert!(
            lines.iter().any(|line| line.contains("b-a")),
            "task id missing: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("running")),
            "status text missing: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("20%")),
            "final progress missing: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("10%")),
            "overwritten progress must not remain: {lines:?}"
        );
    }

    #[test]
    fn task_without_typed_display_falls_back_to_generic() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "get_task_output".into(),
                summary: "legacy".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "get_task_output".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "legacy".into(),
                preview: "plain task output".into(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(painted
            .iter()
            .any(|line| painted_text(line).contains("plain task output")
                && line
                    .spans
                    .iter()
                    .any(|span| span.style.role == SpanRole::Plain)));
    }

    fn copy_painted(lines: &[PaintedLine], start: usize, end: usize) -> String {
        let start_line = lines[start]
            .selectable
            .as_ref()
            .expect("start line is selectable");
        let end_line = lines[end]
            .selectable
            .as_ref()
            .expect("end line is selectable");
        let end_width = UnicodeWidthStr::width(end_line.text.as_str());
        selected_text(
            TextSelection {
                anchor: TextPoint {
                    line: start,
                    column: start_line.display_start,
                },
                head: TextPoint {
                    line: end,
                    column: end_line
                        .display_start
                        .saturating_add(end_width.saturating_sub(1)),
                },
            },
            |line| {
                lines
                    .get(line)
                    .and_then(|painted| painted.selectable.clone())
            },
        )
        .unwrap_or_default()
    }

    #[test]
    fn list_summary_and_notice_stay_in_tree_and_selectable() {
        let mut t = task_entry(
            "list_dir",
            ToolDisplayData::List(ListDisplay {
                root: "src".into(),
                rows: vec![
                    ListRow::Directory {
                        path: "tui/".into(),
                        depth: 1,
                    },
                    ListRow::Summary {
                        depth: 2,
                        text: "12 files (rs, toml)".into(),
                    },
                    ListRow::Notice {
                        text: "too large to list fully".into(),
                    },
                ],
                entry_count: 12,
                truncated: true,
            }),
        );
        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);
        let painted = render_entry_painted(&t.entries()[0], 80);
        let texts: Vec<String> = painted.iter().map(painted_text).collect();
        let root = texts
            .iter()
            .position(|text| text.contains("- src/"))
            .expect("root directory");
        assert_eq!(root, 2, "one blank row separates title and tree: {texts:?}");
        assert!(texts[1].is_empty(), "spacer contains no text: {texts:?}");
        let directory = texts
            .iter()
            .position(|text| text.contains("tui/"))
            .expect("directory");
        let summary = texts
            .iter()
            .position(|text| text.contains("12 files"))
            .expect("summary");
        let notice = texts
            .iter()
            .position(|text| text.contains("too large to list fully"))
            .expect("notice");
        assert!(
            root < directory && directory < summary && summary < notice,
            "root, summary and notice must stay in tree order, got {texts:?}"
        );
        assert!(
            texts
                .iter()
                .filter(|text| !text.contains('◆'))
                .all(|text| !text.contains("entries")),
            "list body must not repeat the header count: {texts:?}"
        );
        for (label, index) in [("summary", summary), ("notice", notice)] {
            let line = &painted[index];
            assert!(
                line.selectable.is_some(),
                "{label} must stay selectable, not an unselectable marker: {line:?}"
            );
            assert!(
                !(line.selectable.is_none()
                    && line.spans.len() == 1
                    && line.spans[0].style == dim_style()),
                "{label} must not use unselectable marker style: {line:?}"
            );
        }
    }

    #[test]
    fn wrap_logical_line_preserves_continuations_after_first_row() {
        let line = ToolLogicalLine {
            spans: vec![MdSpan {
                text: "hello world extra".into(),
                style: SpanStyle::default(),
                source_range: None,
            }],
            joiner: SelectionJoiner::Newline,
            auxiliary: false,
            hanging_indent: 0,
        };
        let rows = wrap_logical_line(&line, 8);
        assert!(rows.len() > 1, "expected the logical line to wrap");
        assert_eq!(
            rows.first().map(|row| row.joiner),
            Some(SelectionJoiner::Newline)
        );
        for (index, row) in rows.iter().enumerate().skip(1) {
            assert!(
                matches!(row.joiner, SelectionJoiner::Space | SelectionJoiner::Empty),
                "wrap continuation {index} must keep Space/Empty"
            );
        }
    }

    #[test]
    fn wrapping_read_logical_lines_copy_with_newline_between_them() {
        let mut t = task_entry(
            "read_file",
            ToolDisplayData::Read(ReadDisplay {
                path: "file.rs".into(),
                start_line: 1,
                total_lines: 2,
                content: "hello world extra\nfoo".into(),
                truncated: false,
            }),
        );
        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);
        let painted = render_entry_painted(&t.entries()[0], 18);
        let texts: Vec<String> = painted.iter().map(painted_text).collect();
        let first_rows: Vec<usize> = painted
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                let text = painted_text(line);
                line.selectable.is_some()
                    && (text.contains("hello") || text.contains("world") || text.contains("extra"))
                    && !text.contains("file.rs")
            })
            .map(|(index, _)| index)
            .collect();
        let foo = painted
            .iter()
            .position(|line| {
                line.selectable.is_some()
                    && painted_text(line).contains("foo")
                    && !painted_text(line).contains("hello")
            })
            .expect("second logical line");
        assert!(
            first_rows.len() > 1,
            "first read line should wrap: {texts:?}"
        );
        let last_wrap = *first_rows.last().expect("wrapped continuation");
        assert!(last_wrap < foo, "continuation should precede the next line");
        assert_eq!(
            painted[foo]
                .selectable
                .as_ref()
                .map(|selectable| selectable.joiner),
            Some(SelectionJoiner::Newline),
            "next logical line must start with a newline joiner: {texts:?}"
        );
        let copied = copy_painted(&painted, last_wrap, foo);
        assert!(
            copied.contains('\n'),
            "wrapped logical lines must copy with a newline between them, got {copied:?}"
        );
        assert!(
            !copied.contains("extra foo") && !copied.contains("world foo"),
            "wrap continuation must not join the next logical line with a space: {copied:?}"
        );
        assert!(
            !copied.chars().any(|ch| ch.is_ascii_digit()),
            "read copy must omit the gutter: {copied:?}"
        );
    }

    #[test]
    fn copying_read_body_keeps_blank_lines() {
        let mut t = task_entry(
            "read_file",
            ToolDisplayData::Read(ReadDisplay {
                path: "file.rs".into(),
                start_line: 1,
                total_lines: 3,
                content: "first\n\nlast".into(),
                truncated: false,
            }),
        );
        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);
        let painted = render_entry_painted(&t.entries()[0], 80);
        let texts: Vec<String> = painted.iter().map(painted_text).collect();
        let first = painted
            .iter()
            .position(|line| {
                painted_text(line).contains("first") && !painted_text(line).contains("Read")
            })
            .expect("first body line");
        let blank = painted
            .iter()
            .position(|line| painted_text(line).trim() == "2")
            .expect("blank body line");
        let last = painted
            .iter()
            .position(|line| {
                painted_text(line).contains("last") && !painted_text(line).contains("first")
            })
            .expect("last body line");
        assert!(
            first < blank && blank < last,
            "blank line must sit between body rows: {texts:?}"
        );
        let selectable = painted[blank]
            .selectable
            .as_ref()
            .expect("blank body line must stay selectable");
        assert!(
            selectable.text.is_empty(),
            "gutter-only body row must copy as empty text: {selectable:?}"
        );
        assert_eq!(selectable.joiner, SelectionJoiner::Newline);
        let copied = copy_painted(&painted, first, last);
        assert_eq!(
            copied, "first\n\nlast",
            "blank read lines must keep their newline: {texts:?}"
        );
        assert!(
            !copied.chars().any(|ch| ch.is_ascii_digit()),
            "read copy must omit the gutter: {copied:?}"
        );
    }

    #[test]
    fn read_before_edit_keeps_the_filename_on_one_terminal_line() {
        let display = ToolDisplayData::Read(ReadDisplay {
            path: "docs/A\rB\tC.txt".into(),
            start_line: 1,
            total_lines: 1,
            content: "old".into(),
            truncated: false,
        });
        for collapsed in [true, false] {
            let header = read_header("", Some(&display), collapsed, None);
            assert!(header.contains(r"A\rB\tC.txt"), "{header:?}");
        }
    }

    #[test]
    fn activity_member_read_header_uses_workspace_path_when_expanded() {
        let mut t = task_entry(
            "read_file",
            ToolDisplayData::Read(ReadDisplay {
                path: "src/one/mod.rs".into(),
                start_line: 1,
                total_lines: 1,
                content: "fn one() {}".into(),
                truncated: false,
            }),
        );
        let id = t.interactive_ids()[0];
        let collapsed = render_activity_member(&t.entries()[0], 80, None);
        let collapsed_header = painted_text(&collapsed[0]);
        assert!(
            collapsed_header.contains("mod.rs"),
            "collapsed member keeps basename: {collapsed_header}"
        );
        assert!(
            !collapsed_header.contains("src/one/mod.rs"),
            "collapsed member must not show the workspace path: {collapsed_header}"
        );
        assert!(
            collapsed
                .iter()
                .all(|line| !line.visual_text().contains('│')),
            "collapsed member has no rail: {:?}",
            collapsed
                .iter()
                .map(PaintedLine::visual_text)
                .collect::<Vec<_>>()
        );

        t.set_collapsed(id, false);
        let expanded = render_activity_member(&t.entries()[0], 80, None);
        let expanded_header = painted_text(&expanded[0]);
        assert!(
            expanded_header.contains("src/one/mod.rs"),
            "expanded member must restore the workspace path: {expanded_header}"
        );
        assert!(
            expanded
                .iter()
                .any(|line| painted_text(line).contains("fn one()")),
            "expanded member still shows the body"
        );
        let visuals: Vec<_> = expanded
            .iter()
            .map(PaintedLine::visual_text)
            .filter(|text| !text.is_empty())
            .collect();
        assert!(
            visuals.first().is_some_and(|line| line.starts_with('◆')),
            "expanded member title stays in the collapsed column: {visuals:?}"
        );
        assert!(
            visuals.iter().skip(1).all(|line| line.starts_with('│')),
            "expanded member body keeps the rail under the diamond: {visuals:?}"
        );
        assert!(
            expanded[0]
                .header
                .is_some_and(|header| header.keep_expanded_bright),
            "expanded member title stays bright when unselected"
        );

        let narrow = render_activity_member(&t.entries()[0], 20, None);
        let title = narrow
            .iter()
            .take_while(|line| matches!(line.style, LineStyle::ToolHeader(_)))
            .collect::<Vec<_>>();
        assert!(title.len() > 1, "long group member title wraps: {title:?}");
        let path = title
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.role == SpanRole::ToolPath)
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert_eq!(path, "src/one/mod.rs", "expanded path stays complete");
    }

    #[test]
    fn activity_header_copy_omits_indicator_and_keeps_visible_label() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "read_file".into(),
                summary: "src/app.rs".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "read_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "src/app.rs (1-3 of 3)".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        let selectable = painted[0]
            .selectable
            .as_ref()
            .expect("header should be copyable");
        assert!(
            !selectable.text.contains('◆')
                && !selectable.text.contains('▸')
                && !selectable.text.contains('▾'),
            "{selectable:?}"
        );
        assert!(
            selectable.text.contains("Read") && selectable.text.contains("app.rs"),
            "{selectable:?}"
        );
        assert_eq!(selectable.display_start, 2);
    }

    #[test]
    fn cjk_emoji_narrow_titles_copy_only_visible_text() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "read_file".into(),
                summary: "中文目录/👨‍👩‍👧‍👦.rs (1-8 of 8)".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "read_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "中文目录/👨‍👩‍👧‍👦.rs (1-8 of 8)".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let entry = &t.entries()[0];
        for width in [20, 8, 5, 4, 2, 1] {
            let painted = render_entry_painted(entry, width);
            assert_eq!(painted.len(), 1, "title wrapped at width {width}");
            let visual = painted_text(&painted[0]);
            assert!(
                display_cols(&visual) <= width,
                "width {width} overflowed: {visual:?}"
            );
            if let Some(selectable) = painted[0].selectable.as_ref() {
                assert!(
                    display_cols(&selectable.text) <= width,
                    "copy overflowed at {width}: {:?}",
                    selectable.text
                );
                assert!(
                    visual.ends_with(&selectable.text),
                    "copy restored hidden text at width {width}: visual={visual:?} copy={:?}",
                    selectable.text
                );
                assert!(
                    !selectable.text.contains('◆')
                        && !selectable.text.contains('▸')
                        && !selectable.text.contains('▾'),
                    "copy included indicator at {width}: {:?}",
                    selectable.text
                );
            }
        }
    }

    #[test]
    fn wrapped_execute_output_copies_without_extra_newlines() {
        for output in ["abcdefghijklmno", "hello world extra", "hello\nworld"] {
            let t = task_entry(
                "bash",
                ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: String::new(),
                    task_id: None,
                    terminal_id: None,
                }),
            );
            let mut entry = t.entries()[0].clone();
            if let TranscriptEntry::Tool { output: body, .. } = &mut entry {
                *body = output.into();
            }
            let painted = render_entry_painted(&entry, 12);
            let selected: Vec<_> = painted
                .iter()
                .enumerate()
                .filter(|(_, line)| {
                    line.selectable.is_some() && matches!(line.style, LineStyle::ToolOutput)
                })
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                copy_painted(&painted, selected[0], *selected.last().unwrap()),
                output
            );
        }
    }

    #[test]
    fn failed_tools_render_final_error_instead_of_started_display() {
        for (name, args, error) in [
            (
                "edit_file",
                serde_json::json!({"file_path":"a.rs"}),
                "old_string not found in a.rs",
            ),
            (
                "write_file",
                serde_json::json!({"file_path":"a.rs", "content":"proposed content"}),
                "failed to write a.rs: denied",
            ),
            (
                "list_dir",
                serde_json::json!({"file_path":"missing"}),
                "not a directory: missing",
            ),
            (
                "grep",
                serde_json::json!({"pattern":"["}),
                "regex parse error: unclosed character class",
            ),
            (
                "get_task_output",
                serde_json::json!({"task_ids":["a"]}),
                "task_ids exceeds maximum",
            ),
        ] {
            let mut t = TranscriptModel::default();
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c1".into(),
                    name: name.into(),
                    summary: name.into(),
                    display: tools::started_display(name, &args),
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            t.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: "c1".into(),
                    name: name.into(),
                    ok: false,
                    outcome: InvocationOutcome::Failed,
                    summary: String::new(),
                    preview: error.into(),
                    preview_truncated: false,
                    display: None,
                },
                chrono::Local::now(),
                std::time::Instant::now(),
            );
            t.set_collapsed(t.entries()[0].id(), false);
            let text = render_entry(&t.entries()[0], 120).join("\n");
            assert!(text.contains(error), "{name}: {text}");
            assert!(
                !text.contains("proposed content"),
                "failed write showed uncommitted content"
            );
        }
    }

    fn mcp_entry(summary: &str, collapsed: bool, result: &str, truncated: bool) -> TranscriptEntry {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "docs__search".into(),
                summary: summary.into(),
                display: Some(ToolDisplayData::Mcp(tools::McpDisplay {
                    version: 1,
                    server: "docs".into(),
                    tool: "search".into(),
                    arguments_preview: r#"{"q":"中文查询"}"#.into(),
                    arguments_truncated: false,
                    result_preview: result.into(),
                    result_truncated: truncated,
                    result_unknown: false,
                })),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.set_collapsed(t.entries()[0].id(), collapsed);
        t.entries()[0].clone()
    }

    #[test]
    fn mcp_header_fits_narrow_and_wide_columns() {
        let entry = mcp_entry("MCP · docs / search · running", true, "", false);
        for width in [40, 80, 120] {
            let painted = render_entry_painted(&entry, width);
            assert_eq!(painted.len(), 1, "collapsed MCP wrapped at {width}");
            let visual = painted_text(&painted[0]);
            assert!(
                display_cols(&visual) <= width,
                "width {width} overflowed: {visual:?}"
            );
            assert!(visual.contains("MCP"), "{visual}");
            assert!(visual.contains("docs"), "{visual}");
            assert!(!visual.contains("docs__search"), "{visual}");
            assert_eq!(
                visual.matches("running").count(),
                1,
                "MCP header must keep its own status and not add another running suffix: {visual}"
            );
            if let Some(selectable) = painted[0].selectable.as_ref() {
                assert!(
                    !selectable.text.contains('◆'),
                    "copy included decoration at {width}: {:?}",
                    selectable.text
                );
            }
        }
    }

    #[test]
    fn mcp_copy_excludes_frame_and_keeps_result_text() {
        let entry = mcp_entry(
            "MCP · docs / search · succeeded",
            false,
            r#"{"hits":1}"#,
            false,
        );
        let painted = render_entry_painted(&entry, 80);
        let text = painted
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("中文查询"), "{text}");
        assert!(text.contains("hits"), "{text}");
        assert!(text.contains(tools::MCP_REWIND_NOTE), "{text}");
        let copied = copy_painted(&painted, 0, painted.len() - 1);
        assert!(!copied.contains('◆'), "{copied}");
        assert!(!copied.contains('│'), "{copied}");
        assert!(copied.contains("hits"), "{copied}");
    }

    fn skill_entry(summary: &str, collapsed: bool, body: &str, truncated: bool) -> TranscriptEntry {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "load_skill".into(),
                summary: summary.into(),
                display: Some(ToolDisplayData::Skill(tools::SkillDisplay {
                    version: 1,
                    name: "review".into(),
                    source: "project".into(),
                    base_directory: "/very/long/path/.tandrio/skills/review".into(),
                    args_preview: r#"中文  "quoted"   extra"#.into(),
                    body_preview: body.into(),
                    body_truncated: truncated,
                })),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.set_collapsed(t.entries()[0].id(), collapsed);
        t.entries()[0].clone()
    }

    #[test]
    fn skill_header_fits_narrow_and_wide_columns() {
        let entry = skill_entry("Skill review", true, "", false);
        for width in [40, 80, 120] {
            let painted = render_entry_painted(&entry, width);
            assert_eq!(painted.len(), 1, "collapsed Skill wrapped at {width}");
            let visual = painted_text(&painted[0]);
            assert!(
                display_cols(&visual) <= width,
                "width {width} overflowed: {visual:?}"
            );
            assert!(visual.contains("Skill"), "{visual}");
            assert!(visual.contains("review"), "{visual}");
            assert!(!visual.contains("load_skill"), "{visual}");
            if let Some(selectable) = painted[0].selectable.as_ref() {
                assert!(
                    !selectable.text.contains('◆'),
                    "copy included decoration at {width}: {:?}",
                    selectable.text
                );
            }
        }
    }

    #[test]
    fn skill_copy_excludes_frame_and_keeps_preview() {
        let entry = skill_entry("Skill review", false, "Check the 中文 diff.", true);
        let painted = render_entry_painted(&entry, 80);
        let text = painted
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("中文"), "{text}");
        assert!(!text.contains("来源"), "{text}");
        assert!(text.contains("… truncated"), "{text}");
        let copied = copy_painted(&painted, 0, painted.len() - 1);
        assert!(!copied.contains('◆'), "{copied}");
        assert!(copied.contains("Check the 中文 diff."), "{copied}");
    }

    #[test]
    fn user_skill_command_is_copyable_without_body() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[ConversationItem::User(protocol::UserItem {
            client_message: None,
            content: "B".repeat(200 * 1024),
            images: Vec::new(),
            prompt_index: Some(1),
            skill_invocation: Some(protocol::SkillInvocationDisplay {
                version: 1,
                name: "review".into(),
                source: "project".into(),
                base_directory: "/repo".into(),
                original_input: "/review src".into(),
                args_preview: "src".into(),
                body_preview: "preview-only".into(),
                body_truncated: false,
            }),
            created_at: None,
            interjection: false,
            user_authored_text: None,
        })]);
        assert_eq!(t.entries().len(), 2);
        let painted = render_entry_painted(&t.entries()[0], 80);
        let text = painted
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("/review src"), "{text}");
        assert!(!text.contains("Skill review"), "{text}");
        assert!(!text.contains("preview-only"), "{text}");
        let copied = copy_painted(&painted, 0, 0);
        assert!(copied.contains("/review src"), "{copied}");
        assert!(!copied.contains("preview-only"), "{copied}");
        let skill = render_entry_painted(&t.entries()[1], 80);
        let skill_text = skill
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(skill_text.contains("Skill"), "{skill_text}");
        assert!(skill_text.contains("review"), "{skill_text}");
        assert!(!skill_text.contains("preview-only"), "{skill_text}");
    }

    #[test]
    fn tool_label_bash_is_run() {
        assert_eq!(tool_label("bash"), "Run");
        assert_eq!(tool_label("edit_file"), "Edit");
        assert_eq!(tool_label("read_file"), "Read");
    }

    #[test]
    fn tool_label_todo_write_is_todos() {
        assert_eq!(tool_label("todo_write"), "Todos");
    }

    #[test]
    fn failed_read_and_list_cards_render_path_reason_and_expanded_body() {
        let mut t = TranscriptModel::default();
        let now = chrono::Local::now();
        let tick = std::time::Instant::now();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r1".into(),
                name: "read_file".into(),
                summary: "src/missing.rs".into(),
                display: None,
            },
            now,
            tick,
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r1".into(),
                name: "read_file".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "src/missing.rs (No such file or directory)".into(),
                preview: "failed to read src/missing.rs: No such file or directory (os error 2)"
                    .into(),
                preview_truncated: false,
                display: None,
            },
            now,
            tick,
        );
        let read_id = t.entries()[0].id();
        let collapsed_read: String = render_entry_painted(&t.entries()[0], 80)
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            collapsed_read.contains("Read  missing.rs (No such file or directory) failed"),
            "{collapsed_read}"
        );
        assert!(
            !collapsed_read.contains("read_file failed"),
            "{collapsed_read}"
        );
        assert!(
            !collapsed_read.contains("failed failed"),
            "{collapsed_read}"
        );

        t.set_collapsed(read_id, false);
        let expanded_read: String = render_entry_painted(&t.entries()[0], 80)
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            expanded_read.contains("Read  src/missing.rs (No such file or directory) failed"),
            "{expanded_read}"
        );
        assert!(
            expanded_read.contains("failed to read src/missing.rs: No such file or directory"),
            "{expanded_read}"
        );

        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "l1".into(),
                name: "list_dir".into(),
                summary: "src/nope".into(),
                display: None,
            },
            now,
            tick,
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "l1".into(),
                name: "list_dir".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "src/nope (not a directory)".into(),
                preview: "not a directory: src/nope".into(),
                preview_truncated: false,
                display: None,
            },
            now,
            tick,
        );
        let collapsed_list: String = render_entry_painted(&t.entries()[1], 80)
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            collapsed_list.contains("List  src/nope (not a directory) failed"),
            "{collapsed_list}"
        );
        assert!(
            !collapsed_list.contains("list_dir failed"),
            "{collapsed_list}"
        );
    }

    #[test]
    fn load_skill_label_and_failed_search_header_rendering() {
        assert_eq!(tool_label("load_skill"), "Skill");

        let mut t = TranscriptModel::default();
        let now = chrono::Local::now();
        let tick = std::time::Instant::now();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "g1".into(),
                name: "grep".into(),
                summary: r#""foo (bar)" in src"#.into(),
                display: None,
            },
            now,
            tick,
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "g1".into(),
                name: "grep".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "path not found".into(),
                preview: "path not found: src".into(),
                preview_truncated: false,
                display: None,
            },
            now,
            tick,
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        let text = painted
            .iter()
            .map(painted_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains(r#"Search  "foo (bar)" in src (path not found) failed"#),
            "{text}"
        );
        assert!(!text.contains("grep failed"), "{text}");
        assert!(
            painted[0].spans.iter().any(|span| {
                span.text == " (path not found)" && span.style.role == SpanRole::ToolAuxiliary
            }),
            "{:?}",
            painted[0].spans
        );

        let spans_no_suffix =
            tool_header_spans("grep", r#""foo (bar)""#, ToolStatus::Failed, 80, true);
        assert!(spans_no_suffix.iter().any(|span| {
            span.text == r#""foo (bar)""# && span.style.role == SpanRole::ToolString
        }));
    }
}
