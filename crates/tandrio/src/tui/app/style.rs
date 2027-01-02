use super::*;

pub(super) fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

pub(super) fn highlight_selected_line(
    theme: ThemePreference,
    mut line: Line<'static>,
    width: usize,
) -> Line<'static> {
    let used = line.width();
    if used < width {
        line.push_span(Span::raw(" ".repeat(width - used)));
    }
    line.patch_style(Style::default().bg(rgb(theme.colors().select_bg)))
}

#[cfg(test)]
pub(super) fn reset_bg() -> Color {
    match BG_RESET {
        None => Color::Reset,
        Some((r, g, b)) => Color::Rgb(r, g, b),
    }
}

pub(super) fn permission_mode_style(
    theme: ThemePreference,
    bypass: bool,
    accept_edits: bool,
    auto_approve: bool,
) -> Option<Style> {
    let colors = theme.colors();
    let color = if bypass {
        colors.failed
    } else if auto_approve {
        colors.running
    } else if accept_edits {
        colors.writing
    } else {
        return None;
    };
    Some(Style::default().fg(rgb(color)))
}

pub(super) fn paint_toast(theme: ThemePreference, text: &str, kind: ToastKind) -> Line<'static> {
    let colors = theme.colors();
    let color = match kind {
        ToastKind::Info => colors.accent_primary,
        ToastKind::Danger => colors.failed,
        ToastKind::Permission => colors.writing,
    };
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(color)),
    ))
}

#[cfg(test)]
pub(super) fn compose_style(
    line: LineStyle,
    span: &SpanStyle,
    header: Option<HeaderPresentation>,
    selected: bool,
) -> Style {
    compose_style_with_theme(ThemePreference::Oscura, line, span, header, selected)
}

pub(crate) fn compose_style_with_theme(
    theme: ThemePreference,
    line: LineStyle,
    span: &SpanStyle,
    header: Option<HeaderPresentation>,
    selected: bool,
) -> Style {
    match header {
        Some(header) => compose_header_style(theme, line, span, header, selected),
        None => compose_body_style(theme, line, span),
    }
}

pub(super) fn compose_header_style(
    theme: ThemePreference,
    line: LineStyle,
    span: &SpanStyle,
    header: HeaderPresentation,
    selected: bool,
) -> Style {
    let colors = palette(theme);
    if matches!(
        span.role,
        SpanRole::AgentIndicator | SpanRole::AgentReplyIndicator
    ) {
        let color = match line {
            LineStyle::ToolHeader(ToolStatus::Running) => colors.running,
            LineStyle::ToolHeader(ToolStatus::Ok) if header.status_diamond => colors.accent_success,
            LineStyle::ToolHeader(ToolStatus::Failed) => colors.accent_error,
            _ => colors.muted,
        };
        return compose_status_style(theme, rgb(color), span);
    }
    if span.role == SpanRole::AgentLabel {
        return compose_status_style(theme, rgb(colors.fg), span);
    }
    if matches!(span.role, SpanRole::ToolFailed) {
        return compose_status_style(theme, rgb(colors.failed), span);
    }
    if matches!(span.role, SpanRole::ToolRunning) {
        return compose_status_style(theme, rgb(colors.running), span);
    }
    if header.status_diamond && span.role == SpanRole::ToolIndicator {
        if let LineStyle::ToolHeader(status) = line {
            let color = match status {
                ToolStatus::Ok if selected || header.expanded => rgb(colors.accent_success),
                ToolStatus::Ok => dim_accent(theme, colors.accent_success),
                ToolStatus::Failed if selected || header.expanded => rgb(colors.accent_error),
                ToolStatus::Failed => dim_accent(theme, colors.accent_error),
                ToolStatus::AwaitingApproval => rgb(colors.writing),
                ToolStatus::Denied => rgb(colors.muted),
                ToolStatus::Running => rgb(colors.running),
            };
            return compose_status_style(theme, color, span);
        }
    }
    if !matches!(line, LineStyle::ToolHeader(_)) {
        let mut style = compose_body_style(theme, line, span);
        if span.role == SpanRole::ToolIndicator {
            style = style.fg(rgb(colors.dim));
        }
        return style;
    }
    let bright = selected
        || (header.expanded
            && (header.group || header.status_diamond || header.keep_expanded_bright));
    if !bright {
        let mut style = Style::default().fg(rgb(colors.muted));
        if span.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        return style;
    }
    let mut style = compose_body_style(theme, line, span);
    if span.role == SpanRole::ToolIndicator || (header.group && span.role == SpanRole::Plain) {
        style = style.fg(rgb(colors.fg)).add_modifier(Modifier::BOLD);
    } else if span.role == SpanRole::Plain {
        style = style.fg(rgb(colors.fg));
        if span.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
    }
    style
}

fn compose_status_style(theme: ThemePreference, color: Color, span: &SpanStyle) -> Style {
    let mut style = Style::default().fg(color);
    if let Some(bg) = span.bg {
        style = style.bg(terminal_color(theme, bg));
    }
    if span.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if span.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if span.underline {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if span.reverse {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style.remove_modifier(Modifier::DIM)
}

pub(super) fn body_text_fg(theme: ThemePreference) -> Color {
    match theme_paint(theme).body_fg {
        Some(color) => rgb(color),
        None => Color::Reset,
    }
}

pub(super) fn compose_body_style(
    theme: ThemePreference,
    line: LineStyle,
    span: &SpanStyle,
) -> Style {
    let colors = palette(theme);
    let text_fg = body_text_fg(theme);
    let mut style = match line {
        LineStyle::User => Style::default()
            .fg(rgb(theme.user_row().text))
            .bg(rgb(colors.user_bg)),
        LineStyle::Heading => Style::default().fg(text_fg).add_modifier(Modifier::BOLD),
        LineStyle::ToolHeader(_) => Style::default().fg(rgb(colors.fg)),
        LineStyle::ToolOutput => Style::default().fg(rgb(colors.tool_output)),
        LineStyle::System(SystemKind::Info) => Style::default().fg(rgb(colors.fg_secondary)),
        LineStyle::System(SystemKind::Error) => Style::default().fg(rgb(colors.failed)),
        LineStyle::Plain => Style::default().fg(text_fg),
    };
    match span.role {
        SpanRole::InlineCode | SpanRole::CodeBlock => {
            style = style.fg(rgb(colors.accent_primary));
        }
        SpanRole::ToolPath => {
            style = style.fg(rgb(colors.tool_path));
        }
        SpanRole::ToolArgument => {
            style = style.fg(rgb(colors.fg_secondary));
        }
        SpanRole::ToolPrompt | SpanRole::ToolAuxiliary => {
            style = style.fg(rgb(colors.dim));
        }
        SpanRole::ToolDiffMeta => {
            style = style.fg(rgb(colors.diff_meta));
        }
        SpanRole::ToolDiffHunk => {
            style = style.fg(rgb(colors.diff_hunk));
        }
        SpanRole::ToolDiffInsert => {
            style = style.fg(rgb(colors.diff_insert));
        }
        SpanRole::ToolDiffDelete => {
            style = style.fg(rgb(colors.diff_delete));
        }
        SpanRole::ToolNumber | SpanRole::ToolMatch => {
            style = style.fg(rgb(colors.tool_number));
        }
        SpanRole::ToolCommand => {
            style = style.fg(rgb(colors.running));
        }
        SpanRole::ToolString => {
            style = style.fg(rgb(colors.writing));
        }
        SpanRole::ToolVariable => {
            style = style.fg(rgb(colors.accent_primary));
        }
        SpanRole::ToolRunning => {
            style = style.fg(rgb(colors.running));
        }
        SpanRole::ToolFailed => {
            style = style.fg(rgb(colors.failed));
        }
        SpanRole::ToolOperator
        | SpanRole::ToolKeyword
        | SpanRole::ToolComment
        | SpanRole::Link
        | SpanRole::Plain
        | SpanRole::ToolIndicator
        | SpanRole::AgentIndicator
        | SpanRole::AgentReplyIndicator
        | SpanRole::AgentLabel
        | SpanRole::StreamingCursor
        | SpanRole::StreamingTail => {}
    }
    if let Some(fg) = span.fg {
        style = style.fg(terminal_color(theme, fg));
    }
    if let Some(bg) = span.bg {
        style = style.bg(terminal_color(theme, bg));
    }
    if span.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if span.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if span.underline || span.role == SpanRole::Link {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if span.reverse {
        style = style.add_modifier(Modifier::REVERSED);
    }
    if span.dim {
        style = style.add_modifier(Modifier::DIM);
    }
    style
}

fn terminal_color(theme: ThemePreference, color: TerminalColor) -> Color {
    let colors = palette(theme);
    let focus = |from: (u8, u8, u8), to: (u8, u8, u8)| {
        Color::Rgb(
            blend_channel(from.0, to.0, 1, 4),
            blend_channel(from.1, to.1, 1, 4),
            blend_channel(from.2, to.2, 1, 4),
        )
    };
    match color {
        TerminalColor::Indexed(index) => Color::Indexed(index),
        TerminalColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
        TerminalColor::Syntax(r, g, b) => {
            rgb(crate::tui::syntax_highlight::syntax_rgb(theme, (r, g, b)))
        }
        TerminalColor::DiffInsertBg => rgb(colors.diff_insert_bg),
        TerminalColor::DiffDeleteBg => rgb(colors.diff_delete_bg),
        TerminalColor::DiffInsertFocusBg => focus(colors.diff_insert_bg, colors.diff_insert),
        TerminalColor::DiffDeleteFocusBg => focus(colors.diff_delete_bg, colors.diff_delete),
    }
}
