use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{
    content_width, format_thought, format_worked, parse_markdown, wrap_display, Mark, SystemKind,
    ToolStatus, TranscriptEntry, TranscriptModel, TIMESTAMP_COLS,
};

const TOOL_OUTPUT_VISIBLE_LINES: usize = 8;

pub(crate) struct PaintedLine {
    pub text: String,
    pub timestamp: Option<String>,
    pub mark: Mark,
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
    match entry {
        TranscriptEntry::User { text, time, .. } => {
            painted_timed_plain(text, time.as_deref(), width)
        }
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
            output_truncated,
            collapsed,
            status,
            ..
        } => {
            if *collapsed {
                wrap_painted(&tool_line(name, summary, *status), width, Mark::Plain)
            } else {
                painted_tool(name, summary, output, *output_truncated, *status, width)
            }
        }
        TranscriptEntry::Worked { duration, .. } => wrap_painted(
            &format!("Worked {}", format_worked(*duration)),
            width,
            Mark::Dim,
        ),
        TranscriptEntry::System { text, kind, .. } => {
            let mark = match kind {
                SystemKind::Info => Mark::Dim,
                SystemKind::Error => Mark::Plain,
            };
            wrap_painted(text, width, mark)
        }
    }
}

fn flatten_painted(line: PaintedLine) -> String {
    match line.timestamp {
        Some(ts) => format!("{}{}", line.text, ts),
        None => line.text,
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
    let mut lines = wrap_painted(&header, width, Mark::Dim);
    if collapsed {
        return lines;
    }
    match text {
        Some(body) if !body.is_empty() => {
            lines.extend(wrap_painted(body, width, Mark::Dim));
        }
        _ => {
            lines.extend(wrap_painted(
                "Thought details unavailable",
                width,
                Mark::Dim,
            ));
        }
    }
    lines
}

fn wrap_painted(text: &str, width: usize, mark: Mark) -> Vec<PaintedLine> {
    wrap_display(text, width)
        .into_iter()
        .map(|text| PaintedLine {
            text,
            timestamp: None,
            mark,
        })
        .collect()
}

fn tool_line(name: &str, summary: &str, status: ToolStatus) -> String {
    let name = tool_label(name);
    let body = if summary.is_empty() {
        format!("◆ {name}")
    } else {
        format!("◆ {name}  {summary}")
    };
    let suffix = match status {
        ToolStatus::Running => " running",
        ToolStatus::Ok => " ok",
        ToolStatus::Failed => " failed",
    };
    format!("{body}{suffix}")
}

fn tool_label(name: &str) -> &str {
    match name {
        "read_file" => "Read",
        "list_dir" => "List",
        "grep" => "Search",
        "write_file" => "Write",
        "search_replace" => "Edit",
        "bash" => "Bash",
        "get_task_output" => "Wait",
        "kill_task" => "Kill",
        _ => name,
    }
}

fn painted_tool(
    name: &str,
    summary: &str,
    output: &str,
    output_truncated: bool,
    status: ToolStatus,
    width: usize,
) -> Vec<PaintedLine> {
    let mut lines = wrap_painted(&tool_line(name, summary, status), width, Mark::Plain);
    if output.is_empty() {
        return lines;
    }

    let prefix = "  │ ";
    let output_width = width.saturating_sub(display_cols(prefix)).max(1);
    let mut output_lines = wrap_display(output, output_width);
    let hidden = output_lines.len().saturating_sub(TOOL_OUTPUT_VISIBLE_LINES);
    if hidden > 0 {
        output_lines.drain(..hidden);
    }
    if output_truncated || hidden > 0 {
        lines.push(PaintedLine {
            text: "  … earlier output hidden".to_string(),
            timestamp: None,
            mark: Mark::Dim,
        });
    }
    lines.extend(output_lines.into_iter().map(|text| PaintedLine {
        text: format!("{prefix}{text}"),
        timestamp: None,
        mark: Mark::Dim,
    }));
    lines
}

fn painted_timed_plain(text: &str, time: Option<&str>, width: usize) -> Vec<PaintedLine> {
    let show_time = width >= 40 && time.is_some();
    let wrap_w = if show_time {
        content_width(width)
    } else {
        width
    };
    let mut lines = wrap_painted(text, wrap_w, Mark::Plain);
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
    for row in parse_markdown(text) {
        let mark = row
            .iter()
            .find(|s| !s.text.is_empty())
            .map(|s| s.mark)
            .unwrap_or(Mark::Plain);
        let joined: String = row.iter().map(|s| s.text.as_str()).collect();
        let wrapped = if joined.is_empty() {
            vec![String::new()]
        } else {
            wrap_display(&joined, wrap_w)
        };
        lines.extend(wrapped.into_iter().map(|text| PaintedLine {
            text,
            timestamp: None,
            mark,
        }));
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
        lines.push(PaintedLine {
            text: String::new(),
            timestamp: None,
            mark: Mark::Plain,
        });
    }
    pad_display(&mut lines[0].text, content_w);
    lines[0].timestamp = Some(format!("{stamp:>width$}", width = TIMESTAMP_COLS));
}

fn pad_display(s: &mut String, cols: usize) {
    let w = UnicodeWidthStr::width(s.as_str());
    if w < cols {
        s.push_str(&" ".repeat(cols - w));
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
    for (i, c) in s.char_indices() {
        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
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
    for (i, c) in s.char_indices().rev() {
        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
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
    use nanobuild_shell::SessionEvent;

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
                summary: ".".into(),
                preview: "a.rs\nb.rs".into(),
                preview_truncated: false,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let lines = render_transcript(&t, 80);
        assert!(lines.iter().any(|l| l.contains("你是谁？")));
        assert!(lines.iter().any(|l| l.contains("List") && l.contains("ok")));
    }

    #[test]
    fn running_tool_shows_only_the_recent_output_tail() {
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
        assert!(lines
            .iter()
            .any(|line| line.contains("earlier output hidden")));
        assert!(lines.iter().any(|line| line.contains("line-11")));
        assert!(!lines.iter().any(|line| line.contains("line-0")));
    }

    #[test]
    fn read_uses_compact_range_summary_without_file_body() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "read_file".into(),
                summary: "tool.rs".into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "read_file".into(),
                ok: true,
                summary: "tool.rs (131-170 of 195)".into(),
                preview: String::new(),
                preview_truncated: false,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let lines = render_transcript(&t, 80);
        assert_eq!(lines, ["◆ Read  tool.rs (131-170 of 195) ok"]);
    }

    #[test]
    fn list_shows_at_most_eight_recent_entries() {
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
                summary: ".".into(),
                preview: (0..12)
                    .map(|i| format!("dir-{i}/\n"))
                    .collect::<Vec<_>>()
                    .concat(),
                preview_truncated: false,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );

        let lines = render_transcript(&t, 80);
        assert!(lines[0].contains("◆ List  . ok"));
        assert!(lines.iter().any(|line| line.contains("dir-11/")));
        assert!(!lines.iter().any(|line| line.contains("dir-0/")));
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("  │ ")).count(),
            8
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
        assert_eq!(painted[0].mark, Mark::Bold);
        assert!(painted[0].text.contains("hi"));
        assert!(!painted[0].text.contains("**"));
        assert_eq!(painted[1].mark, Mark::Italic);
        assert_eq!(painted[2].mark, Mark::Code);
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
}
