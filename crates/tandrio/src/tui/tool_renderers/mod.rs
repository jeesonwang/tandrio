mod edit;
pub(crate) use edit::{layout_update, render_display as edit_lines};
mod execute;
pub(crate) use execute::command_line;
mod list;
mod mcp;
mod read;
pub(crate) use read::range_text as read_range_text;
mod search;
pub(crate) mod skill;
mod task;

use super::render::{prepare_tool_display_output, tool_output_spans};
use super::text_selection::SelectionJoiner;
use super::tool_display::{RenderToolContext, ToolLogicalLine, ToolProfile};
use super::{MdSpan, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ToolProfile::from_display(ctx.name, ctx.display) {
        ToolProfile::Execute => execute::render(ctx),
        ToolProfile::Edit => edit::render(ctx),
        ToolProfile::Read => read::render(ctx),
        ToolProfile::Search => search::render(ctx),
        ToolProfile::List => list::render(ctx),
        ToolProfile::Task => task::render(ctx),
        ToolProfile::Mcp => mcp::render(ctx),
        ToolProfile::Skill => skill::render(ctx),
        ToolProfile::Generic => render_generic(ctx),
    }
}

pub(super) fn render_generic(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    if ctx.output_truncated {
        lines.push(ToolLogicalLine {
            spans: vec![MdSpan {
                text: "… output truncated".into(),
                style: SpanStyle {
                    dim: true,
                    ..SpanStyle::default()
                },
                source_range: Some(ctx.output_base_offset..ctx.output_base_offset),
            }],
            joiner: SelectionJoiner::Boundary,
            auxiliary: true,
            hanging_indent: 0,
        });
    }
    let display_output = prepare_tool_display_output(ctx.name, ctx.output, ctx.cwd);
    if display_output.is_empty() {
        return lines;
    }
    lines.push(ToolLogicalLine {
        spans: tool_output_spans(ctx.name, &display_output, ctx.output_base_offset),
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    });
    lines
}
