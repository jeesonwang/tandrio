use std::ops::Range;

use tools::ToolDisplayData;

use crate::tui::render::bash_display_output;
use crate::tui::syntax_highlight::highlight_bash;
use crate::tui::terminal_output::{TerminalLimits, TerminalOutput};
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    let execute = match ctx.display {
        Some(ToolDisplayData::Execute(display)) => Some(display),
        _ => None,
    };

    let mut emitted_command = false;
    if let Some(command) = execute.map(|display| display.command.as_str()) {
        if !command.is_empty() {
            lines.push(command_line(command));
            emitted_command = true;
        }
    }

    let output = bash_display_output(ctx.output);
    if !output.is_empty() {
        let parsed = TerminalOutput::parse(output, TerminalLimits::production());
        let mut styled = parsed.styled_lines();
        while styled
            .last()
            .is_some_and(|line| line.iter().all(|span| span.text.is_empty()))
        {
            styled.pop();
        }
        if !styled.is_empty() {
            if emitted_command {
                lines.push(ToolLogicalLine {
                    spans: Vec::new(),
                    joiner: SelectionJoiner::Boundary,
                    auxiliary: false,
                    hanging_indent: 0,
                });
            }
            for spans in styled {
                lines.push(ToolLogicalLine {
                    spans: offset_spans(spans, ctx.output_base_offset),
                    joiner: SelectionJoiner::Newline,
                    auxiliary: false,
                    hanging_indent: 0,
                });
            }
        }
    }

    if let Some(task_id) = execute.and_then(|display| display.task_id.as_deref()) {
        lines.push(auxiliary_line(task_id, None));
    }

    if ctx.output_truncated {
        lines.push(auxiliary_line(
            "… output truncated",
            Some(ctx.output_base_offset..ctx.output_base_offset),
        ));
    }

    lines
}

pub(crate) fn command_line(command: &str) -> ToolLogicalLine {
    let mut spans = vec![MdSpan {
        text: "$ ".into(),
        style: SpanStyle {
            role: SpanRole::ToolPrompt,
            ..SpanStyle::default()
        },
        source_range: None,
    }];
    spans.extend(highlight_bash(command).into_iter().map(|mut span| {
        span.source_range = None;
        span
    }));
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 2,
    }
}

fn auxiliary_line(text: &str, source_range: Option<Range<u64>>) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![MdSpan {
            text: text.to_string(),
            style: SpanStyle {
                role: SpanRole::ToolAuxiliary,
                ..SpanStyle::default()
            },
            source_range,
        }],
        joiner: SelectionJoiner::Boundary,
        auxiliary: true,
        hanging_indent: 0,
    }
}

fn offset_spans(mut spans: Vec<MdSpan>, base: u64) -> Vec<MdSpan> {
    if base == 0 {
        return spans;
    }
    for span in &mut spans {
        if let Some(range) = &mut span.source_range {
            range.start += base;
            range.end += base;
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use tools::{ExecuteDisplay, ToolDisplayData};

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
    use crate::tui::{SpanRole, TerminalColor};

    const PLAIN_DIFF: &str = "\
diff --git a/card.rs b/card.rs
--- a/card.rs
+++ b/card.rs
@@ -1 +1 @@
-old
+new
";

    const ANSI_DIFF: &str = "\
diff --git a/card.rs b/card.rs
--- a/card.rs
+++ b/card.rs
@@ -1 +1 @@
\x1b[31m-old\x1b[0m
\x1b[32m+new\x1b[0m
";

    fn no_diff_semantic_role(line: &ToolLogicalLine) -> bool {
        line.spans.iter().all(|span| {
            !matches!(
                span.style.role,
                SpanRole::ToolDiffMeta
                    | SpanRole::ToolDiffHunk
                    | SpanRole::ToolDiffInsert
                    | SpanRole::ToolDiffDelete
            )
        })
    }

    fn render_execute(command: &str, output: &str) -> Vec<ToolLogicalLine> {
        let display = ExecuteDisplay {
            command: command.into(),
            task_id: None,
            terminal_id: None,
        };
        render_execute_display(&display, output)
    }

    fn render_execute_display(display: &ExecuteDisplay, output: &str) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::Execute(display.clone());
        render(RenderToolContext {
            name: "bash",
            display: Some(&data),
            members: &[],
            output,
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        })
    }

    #[test]
    fn execute_command_is_highlighted_and_prompt_is_auxiliary() {
        let lines = render_execute("printf '$HOME'", "ok\nexit: 0");
        assert!(lines[0]
            .spans
            .iter()
            .any(|s| s.style.role == SpanRole::ToolPrompt && s.text == "$ "));
        assert_eq!(lines[0].hanging_indent, 2);
        assert!(lines.iter().any(|line| {
            line.spans.iter().any(|span| {
                span.text.contains("printf") && span.style.role == SpanRole::ToolCommand
            })
        }));
    }

    #[test]
    fn plain_git_diff_is_not_semantically_colored() {
        assert!(render_execute("git diff", PLAIN_DIFF)
            .iter()
            .all(no_diff_semantic_role));
    }

    #[test]
    fn ansi_git_diff_keeps_command_colors() {
        assert!(render_execute("git diff --color=always", ANSI_DIFF)
            .iter()
            .any(|line| {
                line.spans
                    .iter()
                    .any(|span| span.style.fg == Some(TerminalColor::Indexed(2)))
            }));
    }

    #[test]
    fn background_task_id_comes_from_display_not_summary() {
        let display = ExecuteDisplay {
            command: "sleep 30".into(),
            task_id: Some("b-123".into()),
            terminal_id: None,
        };
        let lines = render_execute_display(&display, "task_id: b-123\n");
        assert!(lines
            .iter()
            .any(|line| { line.spans.iter().any(|span| span.text.contains("b-123")) }));
    }
}
