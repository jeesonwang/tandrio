use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{
    content_width, format_thought, format_worked, parse_markdown, wrap_display, Mark, ToolStatus,
    TranscriptEntry, TranscriptModel, TIMESTAMP_COLS,
};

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
        let left = format!("{prefix}{cwd_disp}");
        let left_w = display_cols(&left);
        let tok_w = display_cols(tok);
        if left_w.saturating_add(1).saturating_add(tok_w) <= width {
            let pad = width - left_w - tok_w;
            let mut line = left;
            line.push_str(&" ".repeat(pad));
            line.push_str(tok);
            return line;
        }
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
    match entry {
        TranscriptEntry::User { text, time } => render_timed_plain(text, time.as_deref(), width),
        TranscriptEntry::Assistant { text, time } => render_assistant(text, time.as_deref(), width),
        TranscriptEntry::Thought { duration, live } => {
            let text = if *live {
                "◆ Thinking…".to_string()
            } else if let Some(d) = duration {
                format!("◆ Thought for {}", format_thought(*d))
            } else {
                "◆ Thought".to_string()
            };
            wrap_display(&text, width)
        }
        TranscriptEntry::Tool {
            name,
            summary,
            status,
        } => render_tool(name, summary, *status, width),
        TranscriptEntry::Worked { duration } => {
            wrap_display(&format!("Worked {}", format_worked(*duration)), width)
        }
        TranscriptEntry::System { text, .. } => wrap_display(text, width),
    }
}

fn render_tool(name: &str, summary: &str, status: ToolStatus, width: usize) -> Vec<String> {
    let body = if summary.is_empty() {
        format!("◆ {name}")
    } else {
        format!("◆ {name}  {summary}")
    };
    let suffix = match status {
        ToolStatus::Running => "",
        ToolStatus::Ok => " ok",
        ToolStatus::Failed => " failed",
    };
    wrap_display(&format!("{body}{suffix}"), width)
}

fn render_timed_plain(text: &str, time: Option<&str>, width: usize) -> Vec<String> {
    let show_time = width >= 40 && time.is_some();
    let wrap_w = if show_time {
        content_width(width)
    } else {
        width
    };
    let mut lines = wrap_display(text, wrap_w);
    if show_time {
        if let Some(stamp) = time {
            apply_timestamp(&mut lines, stamp, wrap_w);
        }
    }
    lines
}

fn render_assistant(text: &str, time: Option<&str>, width: usize) -> Vec<String> {
    let show_time = width >= 40 && time.is_some();
    let wrap_w = if show_time {
        content_width(width)
    } else {
        width
    };
    let mut painted: Vec<(String, Mark)> = Vec::new();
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
        painted.extend(wrapped.into_iter().map(|text| (text, mark)));
    }
    let mut lines: Vec<String> = painted.into_iter().map(|(text, _mark)| text).collect();
    if show_time {
        if let Some(stamp) = time {
            apply_timestamp(&mut lines, stamp, wrap_w);
        }
    }
    lines
}

fn apply_timestamp(lines: &mut Vec<String>, stamp: &str, content_w: usize) {
    if lines.is_empty() {
        lines.push(String::new());
    }
    pad_display(&mut lines[0], content_w);
    lines[0].push_str(&format!("{stamp:>width$}", width = TIMESTAMP_COLS));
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
                name: "list_dir".into(),
                ok: true,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        let lines = render_transcript(&t, 80);
        assert!(lines.iter().any(|l| l.contains("你是谁？")));
        assert!(lines
            .iter()
            .any(|l| l.contains("list_dir") && l.contains("ok")));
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
}
