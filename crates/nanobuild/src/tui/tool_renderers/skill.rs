use tools::{ReadDisplay, SkillDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};

use super::read;
use super::render_generic;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::Skill(display)) => render_display(display, ctx.output),
        _ => render_generic(ctx),
    }
}

pub(crate) fn render_display(display: &SkillDisplay, error: &str) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    if !error.is_empty() {
        for row in error.split('\n') {
            lines.push(error_line(row));
        }
    }
    let body = clamp_preview(&display.body_preview);
    if body.is_empty() && !display.body_truncated {
        return lines;
    }
    let total_lines = if body.is_empty() {
        0
    } else {
        body.split('\n').count()
    };
    let read = ReadDisplay {
        path: skill_md_path(display),
        start_line: 1,
        total_lines,
        content: body,
        truncated: display.body_truncated,
    };
    lines.extend(read::render_display(&read));
    lines
}

fn skill_md_path(display: &SkillDisplay) -> String {
    if display.base_directory.is_empty() {
        format!("{}/SKILL.md", display.name)
    } else {
        format!("{}/SKILL.md", display.base_directory.trim_end_matches('/'))
    }
}

fn clamp_preview(text: &str) -> String {
    if text.len() <= MAX_DISPLAY_BYTES {
        text.to_string()
    } else {
        let mut end = MAX_DISPLAY_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_string()
    }
}

fn error_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolFailed)],
        joiner: SelectionJoiner::Newline,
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

#[cfg(test)]
mod tests {
    use tools::{SkillDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};

    use super::super::render;
    use super::render_display;
    use crate::tui::tool_display::RenderToolContext;

    fn skill_display() -> SkillDisplay {
        SkillDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo/.nanobuild/skills/review".into(),
            args_preview: r#"a  "b c""#.into(),
            body_preview: "---\nname: review\n---\n\n# Review\nCheck the diff.".into(),
            body_truncated: false,
        }
    }

    fn render_skill(display: &SkillDisplay, error: &str) -> String {
        let data = ToolDisplayData::Skill(display.clone());
        let lines = render(RenderToolContext {
            name: "load_skill",
            display: Some(&data),
            members: &[],
            output: error,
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
    fn expanded_skill_card_shows_highlighted_skill_md() {
        let text = render_skill(&skill_display(), "");
        assert!(text.contains("name: review"), "{text}");
        assert!(text.contains("Check the diff."), "{text}");
        assert!(text.contains("1"), "{text}");
        assert!(!text.contains("来源"), "{text}");
        assert!(!text.contains("参数"), "{text}");
        assert!(!text.contains("正文"), "{text}");
        assert!(!text.contains("… truncated"), "{text}");
    }

    #[test]
    fn truncated_body_is_capped_and_marked() {
        let mut display = skill_display();
        display.body_preview = "B".repeat(MAX_DISPLAY_BYTES + 32);
        display.body_truncated = true;
        let text = render_display(&display, "");
        let joined = text
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("… truncated"), "{joined}");
        let body_len = joined
            .lines()
            .filter(|line| line.contains('B'))
            .map(|line| line.chars().filter(|ch| *ch == 'B').count())
            .sum::<usize>();
        assert!(body_len <= MAX_DISPLAY_BYTES, "{body_len}");
    }

    #[test]
    fn load_error_is_shown_without_claiming_loaded() {
        let text = render_skill(&skill_display(), "permission denied");
        assert!(text.contains("permission denied"), "{text}");
        assert!(!text.contains("已加载"), "{text}");
    }
}
