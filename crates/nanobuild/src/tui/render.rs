use std::ops::Range;
use std::path::Path;

use nanobuild_tools::workspace_display_path;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::markdown::parse_markdown_lines;
use super::text_selection::{SelectableLine, SelectionJoiner};
use super::{
    content_width, format_thought, format_worked, wrap_spans_with_joiners, AnchorPoint,
    ContentRegion, MdSpan, SpanStyle, SystemKind, ToolStatus, TranscriptEntry, TranscriptModel,
    WrappedRow, TIMESTAMP_COLS,
};

const TOOL_OUTPUT_VISIBLE_LINES: usize = 8;
const SEARCH_OUTPUT_VISIBLE_LINES: usize = 16;
const TOOL_OUTPUT_PREFIX: &str = "  │ ";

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaintedLine {
    pub spans: Vec<PaintedSpan>,
    pub timestamp: Option<String>,
    pub style: LineStyle,
    pub anchor: AnchorPoint,
    pub selectable: Option<SelectableLine>,
}

pub fn fmt_tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{}K", (n as f64 / 1000.0).round() as u64)
    }
}

pub fn permission_label(bypass: bool, accept_edits: bool) -> &'static str {
    if bypass {
        "always-approve"
    } else if accept_edits {
        "accept-edits"
    } else {
        "default"
    }
}

pub fn render_header(
    branch: Option<&str>,
    cwd_disp: &str,
    used: Option<u64>,
    window: u64,
    width: usize,
) -> String {
    let prefix = match branch {
        Some(b) => format!("[{b}]  "),
        None => String::new(),
    };
    let tokens = used.map(|n| format!("{} / {}", fmt_tokens(n), fmt_tokens(window)));

    if let Some(tok) = tokens.as_deref() {
        let tok_w = display_cols(tok);
        if tok_w >= width {
            return truncate_middle(tok, width);
        }
        let left_budget = width - tok_w - 1;
        let left = truncate_middle(&format!("{prefix}{cwd_disp}"), left_budget);
        let left_w = display_cols(&left);
        let pad = width - left_w - tok_w;
        let mut line = left;
        line.push_str(&" ".repeat(pad));
        line.push_str(tok);
        return line;
    }

    let cwd_budget = width.saturating_sub(display_cols(&prefix));
    let cwd = truncate_middle(cwd_disp, cwd_budget);
    let mut line = format!("{prefix}{cwd}");
    if display_cols(&line) > width {
        line = truncate_middle(&line, width);
    }
    line
}

pub fn render_footer(model: &str, bypass: bool, accept_edits: bool, queued: usize) -> String {
    let mut s = format!("{model} · {}", permission_label(bypass, accept_edits));
    if queued > 0 {
        s.push_str(&format!(" · queued {queued}"));
    }
    s
}

#[allow(dead_code)]
pub fn render_transcript(model: &TranscriptModel, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in model.entries() {
        lines.extend(render_entry(entry, width));
    }
    lines
}

pub(crate) fn render_entry(entry: &TranscriptEntry, width: usize) -> Vec<String> {
    render_entry_painted(entry, width)
        .into_iter()
        .map(flatten_painted)
        .collect()
}

pub(crate) fn render_entry_painted(entry: &TranscriptEntry, width: usize) -> Vec<PaintedLine> {
    render_entry_painted_with_cwd(entry, width, None)
}

pub(crate) fn render_entry_painted_with_cwd(
    entry: &TranscriptEntry,
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine> {
    let mut lines = match entry {
        TranscriptEntry::User { text, time, .. } => painted_timed(
            text,
            time.as_deref(),
            width,
            LineStyle::User,
            SpanStyle::default(),
            Some(0),
            true,
        ),
        TranscriptEntry::Assistant { text, time, .. } => {
            painted_assistant(text, time.as_deref(), width)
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
            ..
        } => {
            if *collapsed {
                let (header, _) = split_tool_header(name, summary);
                wrap_plain(
                    &tool_line(name, header, *status, true, width),
                    width,
                    SpanStyle::default(),
                    LineStyle::ToolHeader(*status),
                    None,
                    false,
                )
            } else {
                painted_tool(
                    name,
                    summary,
                    output,
                    *output_base_offset,
                    *output_truncated,
                    *status,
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
            if matches!(kind, SystemKind::Info) {
                dim_style()
            } else {
                SpanStyle::default()
            },
            LineStyle::System(*kind),
            Some(0),
            false,
        ),
    };
    normalize_entry_selection_joiners(&mut lines);
    lines
}

fn flatten_painted(line: PaintedLine) -> String {
    let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
    match line.timestamp {
        Some(ts) => format!("{text}{ts}"),
        None => text,
    }
}

fn dim_style() -> SpanStyle {
    SpanStyle {
        dim: true,
        ..SpanStyle::default()
    }
}

fn painted_thought(
    text: Option<&str>,
    duration: Option<std::time::Duration>,
    live: bool,
    collapsed: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let header = if live {
        "◆ Thinking…".to_string()
    } else if let Some(d) = duration {
        format!("◆ Thought: {}", format_thought(d))
    } else {
        "◆ Thought".to_string()
    };
    let mut lines = wrap_plain(&header, width, dim_style(), LineStyle::Plain, None, false);
    if collapsed {
        return lines;
    }
    match text {
        Some(body) if !body.is_empty() => {
            lines.extend(wrap_plain(
                body,
                width,
                dim_style(),
                LineStyle::Plain,
                Some(0),
                true,
            ));
        }
        _ => {
            lines.extend(wrap_plain(
                "Thought details unavailable",
                width,
                dim_style(),
                LineStyle::Plain,
                Some(0),
                false,
            ));
        }
    }
    lines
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
    let rows = if spans.iter().all(|s| s.text.is_empty()) {
        vec![WrappedRow {
            spans: spans.to_vec(),
            joiner: SelectionJoiner::Boundary,
        }]
    } else {
        let wrapped = wrap_spans_with_joiners(spans, width);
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
            let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
            let spans: Vec<PaintedSpan> = row.spans.into_iter().map(PaintedSpan::from).collect();
            let mut line = painted_line(spans, line_style);
            if selectable {
                line.selectable = Some(SelectableLine {
                    text,
                    display_start: 0,
                    joiner: row.joiner,
                });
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
        selectable: None,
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
        LineStyle::ToolOutput => AnchorPoint::Content {
            region: ContentRegion::ToolOutput,
            source_offset: 0,
        },
        LineStyle::User | LineStyle::Heading => AnchorPoint::Content {
            region: ContentRegion::Body,
            source_offset: 0,
        },
        _ => AnchorPoint::Header,
    }
}

fn tool_line(
    name: &str,
    summary: &str,
    status: ToolStatus,
    collapsed: bool,
    width: usize,
) -> String {
    let mut summary = if collapsed && name == "read_file" {
        collapsed_read_summary(summary)
    } else {
        summary.to_string()
    };
    let label = tool_label(name);
    let suffix = match status {
        ToolStatus::Running => " running",
        ToolStatus::Ok => "",
        ToolStatus::Failed => " failed",
    };
    let prefix = format!("◆ {label}");
    if name == "grep" && !summary.is_empty() {
        let summary_budget = width.saturating_sub(
            display_cols(&prefix)
                .saturating_add(2)
                .saturating_add(display_cols(suffix)),
        );
        summary = compact_search_summary(&summary, summary_budget);
    }
    let body = if summary.is_empty() {
        prefix
    } else {
        format!("{prefix}  {summary}")
    };
    format!("{body}{suffix}")
}

fn compact_search_summary(summary: &str, max_cols: usize) -> String {
    if display_cols(summary) <= max_cols {
        return summary.to_string();
    }
    let (body, result_suffix) = split_match_suffix(summary);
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

fn collapsed_read_summary(summary: &str) -> String {
    let (path, suffix) = summary
        .rsplit_once(" (")
        .map_or((summary, ""), |(path, suffix)| (path, suffix));
    let basename = path
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path);
    if suffix.is_empty() {
        basename.to_string()
    } else {
        format!("{basename} ({suffix}")
    }
}

pub(crate) fn tool_label(name: &str) -> &str {
    match name {
        "read_file" => "Read",
        "read_file_group" => "Read",
        "list_dir" => "List",
        "list_dir_group" => "List",
        "grep" => "Search",
        "write_file" => "Write",
        "search_replace" => "Edit",
        "bash" => "Bash",
        "get_task_output" => "Wait",
        "kill_task" => "Kill",
        _ => name,
    }
}

fn split_tool_header<'a>(name: &str, summary: &'a str) -> (&'a str, Option<&'a str>) {
    if name != "bash" {
        return (summary, None);
    }
    match summary.split_once("\n$ ") {
        Some((title, command)) if !title.is_empty() && !command.is_empty() => {
            (title.lines().next().unwrap_or(title), Some(command))
        }
        _ => (summary, None),
    }
}

/// Drop the trailing `exit: 0` that bash prompt_text appends on success.
/// Success is implied by the header; keep nonzero / signal outcomes visible.
fn bash_display_output(output: &str) -> &str {
    let body = output.strip_suffix('\n').unwrap_or(output);
    let Some((rest, last)) = body.rsplit_once('\n') else {
        return if body == "exit: 0" { "" } else { output };
    };
    if last != "exit: 0" {
        return output;
    }
    rest.strip_suffix('\n').unwrap_or(rest)
}

fn painted_tool(
    name: &str,
    summary: &str,
    output: &str,
    output_base_offset: u64,
    output_truncated: bool,
    status: ToolStatus,
    context: RenderContext<'_>,
) -> Vec<PaintedLine> {
    let RenderContext { width, cwd } = context;
    let (header, command) = split_tool_header(name, summary);
    let mut lines = wrap_plain(
        &tool_line(name, header, status, false, width),
        width,
        SpanStyle::default(),
        LineStyle::ToolHeader(status),
        None,
        false,
    );
    if let Some(command) = command {
        lines.extend(prefixed_output_lines(&format!("$ {command}"), width, None));
    }

    let display_output = match name {
        "grep" => cwd.map_or_else(
            || output.to_string(),
            |cwd| display_search_output(output, cwd),
        ),
        "bash" => bash_display_output(output).to_string(),
        _ => output.to_string(),
    };
    if display_output.is_empty() {
        return lines;
    }

    let output_width = width
        .saturating_sub(display_cols(TOOL_OUTPUT_PREFIX))
        .max(1);
    let output_span = MdSpan {
        text: display_output.clone(),
        style: dim_style(),
        source_range: Some(output_base_offset..output_base_offset + display_output.len() as u64),
    };
    let mut output_rows = wrap_spans_with_joiners(&[output_span], output_width);
    let visible_lines = if name == "grep" {
        SEARCH_OUTPUT_VISIBLE_LINES
    } else {
        TOOL_OUTPUT_VISIBLE_LINES
    };
    let mut hidden_marker_offset = None;
    let hidden = if matches!(name, "list_dir" | "read_file_group" | "list_dir_group") {
        0
    } else {
        let hidden = output_rows.len().saturating_sub(visible_lines);
        if hidden > 0 {
            let first = visible_lines / 2;
            let last = visible_lines.saturating_sub(first);
            let tail = output_rows.split_off(output_rows.len().saturating_sub(last));
            output_rows.truncate(first);
            output_rows.extend(tail);
            hidden_marker_offset = output_rows.get(first).and_then(|row| {
                row.spans
                    .iter()
                    .filter_map(|span| span.source_range.as_ref().map(|range| range.start))
                    .min()
            });
        }
        hidden
    };
    let mut painted_rows = output_rows
        .into_iter()
        .map(|row| {
            let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
            let mut spans = vec![PaintedSpan {
                text: TOOL_OUTPUT_PREFIX.to_string(),
                style: dim_style(),
                source_range: None,
            }];
            spans.extend(row.spans.into_iter().map(PaintedSpan::from));
            let mut line = painted_line(spans, LineStyle::ToolOutput);
            line.selectable = Some(SelectableLine {
                text,
                display_start: display_cols(TOOL_OUTPUT_PREFIX),
                joiner: row.joiner,
            });
            line
        })
        .collect::<Vec<_>>();
    if hidden > 0 {
        let marker_index = visible_lines / 2;
        let marker_offset = hidden_marker_offset.unwrap_or(output_base_offset);
        painted_rows.insert(
            marker_index.min(painted_rows.len()),
            painted_line(
                vec![PaintedSpan {
                    text: format!("  … +{hidden} lines"),
                    style: dim_style(),
                    source_range: Some(marker_offset..marker_offset),
                }],
                LineStyle::ToolOutput,
            ),
        );
    }
    if output_truncated {
        painted_rows.insert(
            0,
            painted_line(
                vec![PaintedSpan {
                    text: "  … output truncated".to_string(),
                    style: dim_style(),
                    source_range: Some(output_base_offset..output_base_offset),
                }],
                LineStyle::ToolOutput,
            ),
        );
    }
    lines.extend(painted_rows);
    lines
}

fn prefixed_output_lines(text: &str, width: usize, source_base: Option<u64>) -> Vec<PaintedLine> {
    let output_width = width
        .saturating_sub(display_cols(TOOL_OUTPUT_PREFIX))
        .max(1);
    let source_range = source_base.map(|base| base..base + text.len() as u64);
    let span = MdSpan {
        text: text.to_string(),
        style: dim_style(),
        source_range,
    };
    wrap_spans_with_joiners(&[span], output_width)
        .into_iter()
        .map(|row| {
            let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
            let mut spans = vec![PaintedSpan {
                text: TOOL_OUTPUT_PREFIX.to_string(),
                style: dim_style(),
                source_range: None,
            }];
            spans.extend(row.spans.into_iter().map(PaintedSpan::from));
            let mut line = painted_line(spans, LineStyle::ToolOutput);
            line.selectable = Some(SelectableLine {
                text,
                display_start: display_cols(TOOL_OUTPUT_PREFIX),
                joiner: row.joiner,
            });
            line
        })
        .collect()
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

fn painted_timed(
    text: &str,
    time: Option<&str>,
    width: usize,
    line_style: LineStyle,
    style: SpanStyle,
    source_base: Option<u64>,
    selectable: bool,
) -> Vec<PaintedLine> {
    let show_time = width >= 40 && time.is_some();
    let wrap_w = if show_time {
        content_width(width)
    } else {
        width
    };
    let mut lines = wrap_plain(text, wrap_w, style, line_style, source_base, selectable);
    if show_time {
        if let Some(stamp) = time {
            apply_timestamp(&mut lines, stamp, wrap_w);
        }
    }
    lines
}

fn painted_assistant(text: &str, time: Option<&str>, width: usize) -> Vec<PaintedLine> {
    let show_time = width >= 40 && time.is_some();
    let wrap_w = if show_time {
        content_width(width)
    } else {
        width
    };
    let mut lines: Vec<PaintedLine> = Vec::new();
    for row in parse_markdown_lines(text) {
        let line_style = if row.heading {
            LineStyle::Heading
        } else {
            LineStyle::Plain
        };
        lines.extend(wrap_span_rows(&row.spans, wrap_w, line_style, true));
    }
    if show_time {
        if let Some(stamp) = time {
            apply_timestamp(&mut lines, stamp, wrap_w);
        }
    }
    lines
}

fn apply_timestamp(lines: &mut Vec<PaintedLine>, stamp: &str, content_w: usize) {
    if lines.is_empty() {
        lines.push(painted_line(Vec::new(), LineStyle::Plain));
    }
    pad_line(&mut lines[0], content_w);
    lines[0].timestamp = Some(format!("{stamp:>width$}", width = TIMESTAMP_COLS));
}

fn pad_line(line: &mut PaintedLine, cols: usize) {
    let w = line
        .spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
        .sum::<usize>();
    if w < cols {
        line.spans.push(PaintedSpan {
            text: " ".repeat(cols - w),
            style: SpanStyle::default(),
            source_range: None,
        });
    }
}

fn display_cols(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

fn truncate_middle(s: &str, max_cols: usize) -> String {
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
mod tests {
    use super::*;
    use crate::tui::SpanRole;
    use nanobuild_shell::SessionEvent;

    fn painted_text(line: &PaintedLine) -> String {
        line.spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn fmt_tokens_and_header_omits_zero_usage() {
        assert_eq!(fmt_tokens(12), "12");
        assert_eq!(fmt_tokens(12_000), "12K");
        let h = render_header(
            Some("nanobuild-mvp"),
            "~/work/ossp/nanobuild",
            None,
            256_000,
            80,
        );
        assert!(h.contains("nanobuild-mvp"));
        assert!(!h.contains("0 /"));
        let h2 = render_header(None, "~/x", Some(12_000), 256_000, 80);
        assert!(h2.contains("12K / 256K"));
    }

    #[test]
    fn header_keeps_context_when_left_side_needs_truncation() {
        let h = render_header(
            Some("nanobuild-mvp"),
            "~/work/ossp/nanobuild/crates/nanobuild/src/tui",
            Some(12_000),
            256_000,
            32,
        );
        assert!(h.ends_with("12K / 256K"), "context disappeared: {h:?}");
        assert!(h.contains('…'), "left side should be truncated: {h:?}");
        assert_eq!(display_cols(&h), 32);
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
    fn footer_queued_and_modes() {
        assert_eq!(render_footer("grok-4", false, false, 0), "grok-4 · default");
        assert_eq!(
            render_footer("grok-4", false, true, 2),
            "grok-4 · accept-edits · queued 2"
        );
        assert_eq!(
            render_footer("grok-4", true, true, 0),
            "grok-4 · always-approve"
        );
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
                summary: ". (2 entries)".into(),
                preview: "a.rs\nb.rs".into(),
                preview_truncated: false,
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
        assert!(lines[0].contains("Bash") && lines[0].ends_with(" running"));
        assert!(lines.iter().any(|line| line.trim() == "… +4 lines"));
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
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "read_file".into(),
                ok: true,
                summary: "src/tui/tool.rs (131-170 of 195)".into(),
                preview: String::new(),
                preview_truncated: false,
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
                summary: r#""fn span_style|fn code_style|fn link_style|SpanRole::" in crates/nanobuild/src/tui/markdown.rs"#.into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "grep".into(),
                ok: true,
                summary: "19 matches".into(),
                preview: String::new(),
                preview_truncated: false,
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
            lines[0].contains("crates/nanobuild/src/tui/markdown.rs"),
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
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "list_dir".into(),
                ok: true,
                summary: ". (12 entries)".into(),
                preview: (0..12)
                    .map(|i| format!("dir-{i}/\n"))
                    .collect::<Vec<_>>()
                    .concat(),
                preview_truncated: false,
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
            lines.iter().filter(|line| line.starts_with("  │ ")).count(),
            12
        );
    }

    #[test]
    fn cjk_user_line_keeps_timestamp_in_right_column() {
        let mut t = TranscriptModel::default();
        let ts = chrono::Local::now();
        t.echo_user(
            "我是 **nanobuild**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。",
            ts,
        );
        let stamp = ts.format("%-I:%M %p").to_string();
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
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thought: 3.2s"]);
        assert!(!render_transcript(&t, 80)
            .iter()
            .any(|line| line.contains("secret plan")));

        let id = match &t.entries()[0] {
            TranscriptEntry::Thought { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        t.toggle_collapsed(id);
        let lines = render_entry(&t.entries()[0], 80);
        assert_eq!(lines[0], "◆ Thought: 3.2s");
        assert!(lines.iter().any(|line| line.contains("secret plan")));
    }

    #[test]
    fn expanded_thought_without_text_is_unavailable() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[nanobuild_types::ConversationItem::Reasoning(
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
        let id = match &t.entries()[0] {
            TranscriptEntry::Thought { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        t.toggle_collapsed(id);
        assert_eq!(
            render_entry(&t.entries()[0], 80),
            ["◆ Thought", "Thought details unavailable"]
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
        assert!(lines[0].contains("Bash") && lines[0].ends_with(" running"));
        assert!(!lines.iter().any(|line| line.contains("line-0")));
    }

    #[test]
    fn bash_description_stays_on_header_and_command_goes_to_dim_output() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "查看最近提交，了解提交风格\n$ git log --oneline -3".into(),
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
                summary: "查看最近提交，了解提交风格\n$ git log --oneline -3".into(),
                preview: String::new(),
                preview_truncated: false,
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
            header_text.contains("Bash") && !header_text.contains(" ok"),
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
        let command_text = painted_text(command);
        assert!(
            command_text.starts_with("  │ "),
            "command should use the dim output prefix: {command_text:?}"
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
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok,
                summary: summary.into(),
                preview: preview.into(),
                preview_truncated: false,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t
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
                .any(|line| line.contains("Bash") && !line.contains(" ok")),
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
    fn expanded_bash_keeps_nonzero_exit_line() {
        let t = bash_entry("fail\n$ false", "exit: 1", false);
        let lines = render_entry(&t.entries()[0], 80);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Bash") && line.ends_with(" failed")),
            "failed bash should keep the failed suffix: {lines:?}"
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
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                summary: "暂存所有更改并提交\n$ git add -A && git commit -m \"feat: x\"".into(),
                preview: String::new(),
                preview_truncated: false,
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
        assert_eq!(lines, ["◆ Bash  暂存所有更改并提交"]);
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
        assert_eq!(output.spans[0].text, "  │ ");
        assert_eq!(output.spans[0].source_range, None);
        let body = output
            .spans
            .iter()
            .find(|s| s.text.contains("hello"))
            .expect("output body");
        assert_eq!(body.source_range, Some(0..5));
    }

    #[test]
    fn timestamp_padding_does_not_inherit_markdown_style() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "**bold**".into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let painted = render_entry_painted(&t.entries()[0], 80);
        assert!(painted[0].timestamp.is_some());
        assert!(painted[0]
            .spans
            .iter()
            .any(|s| s.style.bold && s.text.contains("bold")));
        let pad = painted[0]
            .spans
            .iter()
            .find(|s| s.text.chars().all(|c| c == ' ') && !s.text.is_empty());
        if let Some(pad) = pad {
            assert!(!pad.style.bold);
            assert!(!pad.style.italic);
            assert_eq!(pad.style.role, SpanRole::Plain);
            assert_eq!(pad.source_range, None);
        }
    }
}
