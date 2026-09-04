use nanobuild_tools::{TaskDisplay, TaskItem, ToolDisplayData, ToolDisplayStatus};

use super::render_generic;
use crate::tui::terminal_output::{TerminalLimits, TerminalOutput};
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::Task(display)) => {
            let mut lines = render_task(display);
            if ctx.output_truncated {
                lines.push(auxiliary_line("… output truncated"));
            }
            lines
        }
        _ => render_generic(ctx),
    }
}

fn render_task(display: &TaskDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    for (index, item) in display.tasks.iter().enumerate() {
        if index > 0 {
            lines.push(section_separator());
        }
        lines.push(header_line(item));
        lines.extend(output_lines(&item.output));
    }
    lines
}

fn header_line(item: &TaskItem) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![
            styled(&item.id, SpanRole::Plain),
            plain("  "),
            styled(&status_text(&item.status), SpanRole::ToolAuxiliary),
        ],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn status_text(status: &ToolDisplayStatus) -> String {
    match status {
        ToolDisplayStatus::Running => "running".into(),
        ToolDisplayStatus::Completed {
            exit_code: Some(code),
        } => format!("completed  exit {code}"),
        ToolDisplayStatus::Completed { exit_code: None } => "completed".into(),
        ToolDisplayStatus::Failed {
            exit_code: Some(code),
        } => format!("failed  exit {code}"),
        ToolDisplayStatus::Failed { exit_code: None } => "failed".into(),
        ToolDisplayStatus::Signaled { signal } => format!("signaled  {signal}"),
        ToolDisplayStatus::Killed => "killed".into(),
        ToolDisplayStatus::AlreadyExited => "already exited".into(),
        ToolDisplayStatus::NotFound => "not found".into(),
    }
}

fn output_lines(output: &str) -> Vec<ToolLogicalLine> {
    if output.is_empty() {
        return Vec::new();
    }
    let parsed = TerminalOutput::parse(output, TerminalLimits::production());
    let mut styled = parsed.styled_lines();
    while styled
        .last()
        .is_some_and(|line| line.iter().all(|span| span.text.is_empty()))
    {
        styled.pop();
    }
    styled
        .into_iter()
        .map(|spans| ToolLogicalLine {
            spans,
            joiner: SelectionJoiner::Newline,
            auxiliary: false,
            hanging_indent: 0,
        })
        .collect()
}

fn section_separator() -> ToolLogicalLine {
    ToolLogicalLine {
        spans: Vec::new(),
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn auxiliary_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: true,
        hanging_indent: 0,
    }
}

fn styled(text: &str, role: SpanRole) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn plain(text: &str) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle::default(),
        source_range: None,
    }
}

#[cfg(test)]
mod tests {
    use nanobuild_tools::{TaskDisplay, TaskItem, ToolDisplayStatus};

    use super::render_task;
    use crate::tui::tool_display::ToolLogicalLine;

    fn line_text(line: &ToolLogicalLine) -> String {
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    #[test]
    fn multi_task_sections_have_one_header_per_id() {
        let display = TaskDisplay {
            tasks: vec![
                TaskItem {
                    id: "b-a".into(),
                    status: ToolDisplayStatus::Running,
                    output: "10%\r20%\n".into(),
                },
                TaskItem {
                    id: "b-b".into(),
                    status: ToolDisplayStatus::Signaled { signal: 15 },
                    output: String::new(),
                },
            ],
        };
        let lines = render_task(&display);
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("b-a"))));
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("b-b"))));
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("20%"))));
        assert!(!lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("10%"))));
    }

    #[test]
    fn successful_kill_is_compact() {
        let display = TaskDisplay {
            tasks: vec![TaskItem {
                id: "b-1".into(),
                status: ToolDisplayStatus::Killed,
                output: String::new(),
            }],
        };
        let lines = render_task(&display);
        assert!(
            lines
                .iter()
                .filter(|line| !line.auxiliary || !line.spans.is_empty())
                .count()
                <= 3
        );
        assert!(lines.iter().any(|line| {
            line.spans.iter().any(|span| span.text.contains("b-1"))
                && line.spans.iter().any(|span| span.text.contains("killed"))
        }));
    }

    #[test]
    fn task_statuses_are_distinguishable_with_text() {
        let cases = [
            (ToolDisplayStatus::Running, "running"),
            (
                ToolDisplayStatus::Completed { exit_code: Some(0) },
                "completed",
            ),
            (ToolDisplayStatus::Failed { exit_code: Some(2) }, "failed"),
            (ToolDisplayStatus::Signaled { signal: 9 }, "signaled"),
            (ToolDisplayStatus::Killed, "killed"),
        ];
        let mut rendered = Vec::new();
        for (status, needle) in cases {
            let display = TaskDisplay {
                tasks: vec![TaskItem {
                    id: "b-1".into(),
                    status,
                    output: String::new(),
                }],
            };
            let text = render_task(&display)
                .iter()
                .map(line_text)
                .collect::<Vec<_>>()
                .join("\n")
                .to_lowercase();
            assert!(
                text.contains(needle),
                "status {needle} must appear in text, got {text:?}"
            );
            rendered.push(text);
        }
        let mut unique = rendered.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            rendered.len(),
            "status lines must differ by text: {rendered:?}"
        );
    }
}
