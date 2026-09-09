use nanobuild_tools::{SkillDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};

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
    if !display.source.is_empty() {
        lines.push(labeled("来源", &display.source));
    }
    if !display.base_directory.is_empty() {
        lines.push(labeled("目录", &display.base_directory));
    }
    lines.push(labeled("参数", &display.args_preview));
    if !error.is_empty() {
        lines.push(section_label("错误"));
        for row in error.split('\n') {
            lines.push(plain_line(row));
        }
    }
    let body = clamp_preview(&display.body_preview);
    if !body.is_empty() {
        lines.push(section_label("正文"));
        for row in body.split('\n') {
            lines.push(plain_line(row));
        }
    }
    if display.body_truncated || display.body_preview.len() > MAX_DISPLAY_BYTES {
        lines.push(marker_line("… truncated"));
    }
    lines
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
    use nanobuild_tools::{SkillDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};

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
            body_preview: "Check the diff.".into(),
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
    fn expanded_skill_card_shows_source_dir_args_and_preview() {
        let text = render_skill(&skill_display(), "");
        assert!(text.contains("project"), "{text}");
        assert!(text.contains("/repo/.nanobuild/skills/review"), "{text}");
        assert!(text.contains(r#"a  "b c""#), "{text}");
        assert!(text.contains("Check the diff."), "{text}");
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
            .filter(|line| line.starts_with('B'))
            .map(|line| line.len())
            .sum::<usize>();
        assert!(body_len <= MAX_DISPLAY_BYTES, "{body_len}");
    }

    #[test]
    fn load_error_is_shown_without_claiming_loaded() {
        let text = render_skill(&skill_display(), "permission denied");
        assert!(text.contains("permission denied"), "{text}");
        assert!(text.contains("错误"), "{text}");
    }
}
