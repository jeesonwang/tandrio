use nanobuild_tools::{McpDisplay, ToolDisplayData, MCP_REWIND_NOTE, MCP_UNKNOWN_RESULT};

use super::render_generic;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::Mcp(display)) => render_display(display, ctx.output),
        _ => render_generic(ctx),
    }
}

fn render_display(display: &McpDisplay, output: &str) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    lines.push(labeled("参数", &display.arguments_preview));
    if display.arguments_truncated {
        lines.push(marker_line("… arguments truncated"));
    }

    if display.result_unknown {
        lines.push(aux_line(MCP_UNKNOWN_RESULT));
    } else {
        let result = if display.result_preview.is_empty() {
            output
        } else {
            display.result_preview.as_str()
        };
        if !result.is_empty() {
            lines.push(section_label("结果"));
            for row in result_rows(result) {
                lines.push(plain_line(&row));
            }
        }
        if display.result_truncated {
            lines.push(marker_line("… truncated"));
        }
    }

    lines.push(aux_line(MCP_REWIND_NOTE));
    lines
}

fn result_rows(result: &str) -> Vec<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(result) {
        if let Ok(pretty) = serde_json::to_string_pretty(&value) {
            return pretty.lines().map(str::to_string).collect();
        }
    }
    if result.is_empty() {
        Vec::new()
    } else {
        result.split('\n').map(str::to_string).collect()
    }
}

fn labeled(label: &str, value: &str) -> ToolLogicalLine {
    let mut spans = vec![styled(label, SpanRole::ToolAuxiliary), plain("  ")];
    if value.is_empty() {
        spans.push(styled("{}", SpanRole::Plain));
    } else {
        spans.push(plain(value));
    }
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn section_label(label: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(label, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn plain_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![plain(text)],
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn marker_line(text: &str) -> ToolLogicalLine {
    aux_line(text)
}

fn aux_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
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
    use nanobuild_tools::{McpDisplay, ToolDisplayData, MCP_REWIND_NOTE, MCP_UNKNOWN_RESULT};

    use super::super::render;
    use crate::tui::tool_display::RenderToolContext;

    fn mcp_display() -> McpDisplay {
        McpDisplay {
            version: 1,
            server: "docs".into(),
            tool: "search".into(),
            arguments_preview: r#"{"q":"rust"}"#.into(),
            arguments_truncated: false,
            result_preview: r#"{"hits":1}"#.into(),
            result_truncated: false,
            result_unknown: false,
        }
    }

    fn render_mcp(display: &McpDisplay) -> String {
        let data = ToolDisplayData::Mcp(display.clone());
        let lines = render(RenderToolContext {
            name: "docs__search",
            display: Some(&data),
            members: &[],
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        });
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn expanded_mcp_card_shows_args_json_result_and_rewind_note() {
        let text = render_mcp(&mcp_display());
        assert!(text.contains(r#"{"q":"rust"}"#), "{text}");
        assert!(text.contains("hits"), "{text}");
        assert!(text.contains(MCP_REWIND_NOTE), "{text}");
        assert!(!text.contains(MCP_UNKNOWN_RESULT), "{text}");
    }

    #[test]
    fn unknown_remote_result_is_not_rendered_as_undone() {
        let mut display = mcp_display();
        display.result_unknown = true;
        display.result_preview = "cancelled".into();
        let text = render_mcp(&display);
        assert!(text.contains(MCP_UNKNOWN_RESULT), "{text}");
        assert!(!text.contains("并未撤销本地取消"), "{text}");
        assert!(!text.contains("undone"), "{text}");
        assert!(text.contains(MCP_REWIND_NOTE), "{text}");
    }

    #[test]
    fn truncated_and_empty_results_are_explicit() {
        let mut empty = mcp_display();
        empty.result_preview.clear();
        let text = render_mcp(&empty);
        assert!(text.contains("参数"), "{text}");
        assert!(text.contains(MCP_REWIND_NOTE), "{text}");

        let mut truncated = mcp_display();
        truncated.result_truncated = true;
        truncated.arguments_truncated = true;
        let text = render_mcp(&truncated);
        assert!(text.contains("truncated"), "{text}");
    }
}
