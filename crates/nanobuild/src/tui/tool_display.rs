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

pub fn render_tool_body(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    tool_renderers::render(ctx)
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
        assert!(lines.iter().any(|line| {
            line.spans.iter().any(|span| {
                span.text.contains("hello")
                    && span.style.role == SpanRole::Plain
                    && span.source_range == Some(10..15)
            })
        }));
        assert!(lines.iter().any(|line| {
            line.auxiliary
                && line
                    .spans
                    .iter()
                    .any(|span| span.text.contains("output truncated"))
        }));
    }
}
