use std::path::Path;

use nanobuild_tools::ToolDisplayData;

use super::markdown::MdSpan;
use super::text_selection::SelectionJoiner;
use super::tool_renderers;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolProfile {
    Execute,
    Edit,
    Read,
    Search,
    List,
    Task,
    Generic,
}

impl ToolProfile {
    pub fn for_name(name: &str) -> Self {
        match name {
            "bash" => Self::Execute,
            "search_replace" | "write_file" => Self::Edit,
            "read_file" | "read_file_group" => Self::Read,
            "grep" => Self::Search,
            "list_dir" | "list_dir_group" => Self::List,
            "get_task_output" | "kill_task" => Self::Task,
            _ => Self::Generic,
        }
    }
}

#[allow(dead_code)]
pub struct RenderToolMember<'a> {
    pub name: &'a str,
    pub summary: &'a str,
    pub display: Option<&'a ToolDisplayData>,
    pub output: &'a str,
    pub output_base_offset: u64,
    pub output_truncated: bool,
}

#[allow(dead_code)]
pub struct RenderToolContext<'a> {
    pub name: &'a str,
    pub display: Option<&'a ToolDisplayData>,
    pub members: &'a [RenderToolMember<'a>],
    pub output: &'a str,
    pub output_base_offset: u64,
    pub output_truncated: bool,
    pub width: usize,
    pub cwd: Option<&'a Path>,
}

pub struct ToolLogicalLine {
    pub spans: Vec<MdSpan>,
    pub joiner: SelectionJoiner,
    pub auxiliary: bool,
    pub hanging_indent: usize,
}

pub struct RenderedToolBody {
    pub lines: Vec<ToolLogicalLine>,
    pub structured: bool,
    pub member_ranges: Vec<std::ops::Range<u64>>,
}

pub fn render_tool_body(ctx: RenderToolContext<'_>) -> RenderedToolBody {
    let grouped = matches!(ctx.name, "read_file_group" | "list_dir_group")
        && ctx
            .members
            .iter()
            .any(|member| member.display.is_some() || !member.output.is_empty());
    if grouped {
        let mut lines = Vec::new();
        let mut member_ranges = Vec::new();
        let mut offset = 0;
        for member in ctx.members {
            let start = offset;
            let mut member_lines = tool_renderers::render(RenderToolContext {
                name: member.name,
                display: member.display,
                members: &[],
                output: if member.output.is_empty() {
                    member.summary
                } else {
                    member.output
                },
                output_base_offset: member.output_base_offset,
                output_truncated: member.output_truncated,
                width: ctx.width,
                cwd: ctx.cwd,
            });
            // The separator belongs to the preceding member, so adding/removing
            // adjacent tools does not change the next member's local offsets.
            member_lines.push(ToolLogicalLine {
                spans: Vec::new(),
                joiner: SelectionJoiner::Boundary,
                auxiliary: false,
                hanging_indent: 0,
            });
            project_display_sources(&mut member_lines, &mut offset);
            // Path headers are chrome: insert after offset assignment so a
            // single-file read can join a group without shifting code anchors.
            if let Some(ToolDisplayData::Read(display)) = member.display {
                member_lines.insert(0, tool_renderers::read_path_line(display));
            }
            member_ranges.push(start..offset);
            lines.extend(member_lines);
        }
        lines.pop();
        return RenderedToolBody {
            lines,
            structured: true,
            member_ranges,
        };
    }
    let structured =
        ctx.display.is_some() && !matches!(ctx.display, Some(ToolDisplayData::Execute(_)));
    let mut lines = tool_renderers::render(ctx);
    if structured {
        project_display_sources(&mut lines, &mut 0);
    }
    RenderedToolBody {
        lines,
        structured,
        member_ranges: Vec::new(),
    }
}

// Structured displays have their own text, independent of the prompt preview.
// Assign byte offsets before wrapping; styles and terminal width cannot change
// the coordinate of a character. Even an empty row gets a distinct position.
fn project_display_sources(lines: &mut [ToolLogicalLine], offset: &mut u64) {
    for line in lines {
        if line.spans.is_empty() {
            line.spans.push(MdSpan {
                text: String::new(),
                style: Default::default(),
                source_range: None,
            });
        }
        for span in &mut line.spans {
            let end = *offset + span.text.len() as u64;
            span.source_range = Some(*offset..end);
            *offset = end;
        }
        *offset += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::markdown::SpanRole;

    #[test]
    fn current_tool_names_have_explicit_profiles() {
        let cases = [
            ("bash", ToolProfile::Execute),
            ("search_replace", ToolProfile::Edit),
            ("write_file", ToolProfile::Edit),
            ("read_file", ToolProfile::Read),
            ("read_file_group", ToolProfile::Read),
            ("grep", ToolProfile::Search),
            ("list_dir", ToolProfile::List),
            ("list_dir_group", ToolProfile::List),
            ("get_task_output", ToolProfile::Task),
            ("kill_task", ToolProfile::Task),
        ];
        for (name, expected) in cases {
            assert_eq!(ToolProfile::for_name(name), expected);
        }
        assert_eq!(ToolProfile::for_name("future_tool"), ToolProfile::Generic);
    }

    #[test]
    fn generic_tool_body_keeps_plain_role_and_source_range() {
        let lines = render_tool_body(RenderToolContext {
            name: "future_tool",
            display: None,
            members: &[],
            output: "hello",
            output_base_offset: 10,
            output_truncated: true,
            width: 80,
            cwd: None,
        });
        assert!(lines.lines.iter().any(|line| {
            line.spans.iter().any(|span| {
                span.text.contains("hello")
                    && span.style.role == SpanRole::Plain
                    && span.source_range == Some(10..15)
            })
        }));
        assert!(lines.lines.iter().any(|line| {
            line.auxiliary
                && line
                    .spans
                    .iter()
                    .any(|span| span.text.contains("output truncated"))
        }));
    }
}
