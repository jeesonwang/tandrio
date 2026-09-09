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
    Mcp,
    Skill,
    Generic,
}

impl ToolProfile {
    pub fn for_name(name: &str) -> Self {
        match name {
            "bash" => Self::Execute,
            "search_replace" | "write_file" => Self::Edit,
            "read_file" => Self::Read,
            "grep" => Self::Search,
            "list_dir" => Self::List,
            "get_task_output" | "kill_task" => Self::Task,
            _ => Self::Generic,
        }
    }

    pub fn from_display(name: &str, display: Option<&ToolDisplayData>) -> Self {
        match display {
            Some(ToolDisplayData::Mcp(_)) => Self::Mcp,
            Some(ToolDisplayData::Skill(_)) => Self::Skill,
            _ => Self::for_name(name),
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
            ("grep", ToolProfile::Search),
            ("list_dir", ToolProfile::List),
            ("get_task_output", ToolProfile::Task),
            ("kill_task", ToolProfile::Task),
        ];
        for (name, expected) in cases {
            assert_eq!(ToolProfile::for_name(name), expected);
        }
        assert_eq!(ToolProfile::for_name("future_tool"), ToolProfile::Generic);
        assert_eq!(
            ToolProfile::for_name("docs__search"),
            ToolProfile::Generic,
            "qualified names must not infer MCP without a host display"
        );
        let mcp = ToolDisplayData::Mcp(nanobuild_tools::McpDisplay {
            version: 1,
            server: "docs".into(),
            tool: "search".into(),
            arguments_preview: "{}".into(),
            arguments_truncated: false,
            result_preview: String::new(),
            result_truncated: false,
            result_unknown: false,
        });
        assert_eq!(
            ToolProfile::from_display("docs__search", Some(&mcp)),
            ToolProfile::Mcp
        );
        assert_eq!(
            ToolProfile::from_display("docs__search", None),
            ToolProfile::Generic
        );
        let skill = ToolDisplayData::Skill(nanobuild_tools::SkillDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo/.nanobuild/skills/review".into(),
            args_preview: "src".into(),
            body_preview: String::new(),
            body_truncated: false,
        });
        assert_eq!(
            ToolProfile::from_display("load_skill", Some(&skill)),
            ToolProfile::Skill
        );
        assert_eq!(
            ToolProfile::for_name("load_skill"),
            ToolProfile::Generic,
            "load_skill must not infer Skill without a host display"
        );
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
