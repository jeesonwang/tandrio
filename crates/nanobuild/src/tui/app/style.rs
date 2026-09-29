use super::*;

pub(super) fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

pub(super) fn highlight_selected_line(mut line: Line<'static>, width: usize) -> Line<'static> {
    let used = line.width();
    if used < width {
        line.push_span(Span::raw(" ".repeat(width - used)));
    }
    line.patch_style(Style::default().bg(rgb(SELECT_BG)))
}

#[cfg(test)]
pub(super) fn reset_bg() -> Color {
    match BG_RESET {
        None => Color::Reset,
        Some((r, g, b)) => Color::Rgb(r, g, b),
    }
}

pub(super) fn paint_header(
    header: &str,
    branch: Option<&str>,
    used: Option<u64>,
    window: u64,
    threshold: u8,
) -> Line<'static> {
    let token_color = used.and_then(|used| token_usage_style(used, window, threshold));
    let token_text = used.map(|n| format!("{} / {}", fmt_tokens(n), fmt_tokens(window)));

    let mut spans = Vec::new();
    let mut rest = header;
    if let Some(name) = branch {
        let prefix = format!("[{name}]  ");
        if let Some(after) = rest.strip_prefix(&prefix) {
            spans.push(Span::styled(
                prefix,
                Style::default().fg(rgb(ACCENT_PRIMARY)),
            ));
            rest = after;
        }
    }

    if let Some(tok) = token_text.as_deref() {
        if let Some(idx) = rest.rfind(tok) {
            let before = &rest[..idx];
            let token = &rest[idx..idx + tok.len()];
            let after = &rest[idx + tok.len()..];
            if !before.is_empty() {
                spans.push(Span::styled(
                    before.to_string(),
                    Style::default().fg(rgb(FG)),
                ));
            }
            spans.push(Span::styled(
                token.to_string(),
                Style::default().fg(rgb(token_color.unwrap_or(FG))),
            ));
            if !after.is_empty() {
                spans.push(Span::styled(
                    after.to_string(),
                    Style::default().fg(rgb(FG)),
                ));
            }
            return Line::from(spans);
        }
    }

    if !rest.is_empty() || spans.is_empty() {
        spans.push(Span::styled(rest.to_string(), Style::default().fg(rgb(FG))));
    }
    Line::from(spans)
}

pub(super) fn permission_mode_range(footer: &str, mode: &str) -> Option<(usize, usize)> {
    if let Some(i) = footer.rfind(mode) {
        return Some((i, i + mode.len()));
    }
    let segment = footer.rsplit_once(" · ").map(|(_, s)| s).unwrap_or(footer);
    let stripped = segment.strip_suffix('\u{2026}')?;
    if stripped.is_empty() || !mode.starts_with(stripped) {
        return None;
    }
    let start = footer.len() - segment.len();
    Some((start, footer.len()))
}

pub(super) fn paint_footer(footer: &str, bypass: bool, accept_edits: bool) -> Line<'static> {
    let dim = Style::default().fg(rgb(DIM));
    let accent = if bypass {
        Some(FAILED)
    } else if accept_edits {
        Some(WRITING)
    } else {
        None
    };
    let Some(accent) = accent else {
        return Line::from(Span::styled(footer.to_string(), dim));
    };
    let mode = super::super::permission_label(bypass, accept_edits);
    let Some((start, end)) = permission_mode_range(footer, mode) else {
        return Line::from(Span::styled(footer.to_string(), dim));
    };
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled(footer[..start].to_string(), dim));
    }
    spans.push(Span::styled(
        footer[start..end].to_string(),
        Style::default().fg(rgb(accent)),
    ));
    if end < footer.len() {
        spans.push(Span::styled(footer[end..].to_string(), dim));
    }
    Line::from(spans)
}

pub(super) fn paint_toast(text: &str, kind: ToastKind) -> Line<'static> {
    let color = match kind {
        ToastKind::Info => ACCENT_PRIMARY,
        ToastKind::Danger => FAILED,
        ToastKind::Permission => WRITING,
    };
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(color)),
    ))
}

pub(crate) fn compose_style(
    line: LineStyle,
    span: &SpanStyle,
    header: Option<HeaderPresentation>,
    selected: bool,
) -> Style {
    compose_style_with_theme(ThemePreference::Oscura, line, span, header, selected)
}

pub(super) fn compose_style_with_theme(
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
    if matches!(span.role, SpanRole::ToolFailed) {
        return compose_status_style(rgb(FAILED), span);
    }
    if matches!(span.role, SpanRole::ToolRunning) {
        return compose_status_style(rgb(RUNNING), span);
    }
    if header.status_diamond && span.role == SpanRole::ToolIndicator {
        if let LineStyle::ToolHeader(status) = line {
            let color = match status {
                ToolStatus::Ok if selected || header.expanded => rgb(ACCENT_SUCCESS),
                ToolStatus::Ok => dim_accent(theme, ACCENT_SUCCESS),
                ToolStatus::Failed if selected || header.expanded => rgb(ACCENT_ERROR),
                ToolStatus::Failed => dim_accent(theme, ACCENT_ERROR),
                ToolStatus::Running => rgb(RUNNING),
            };
            return compose_status_style(color, span);
        }
    }
    if !matches!(line, LineStyle::ToolHeader(_)) {
        let mut style = compose_body_style(theme, line, span);
        if span.role == SpanRole::ToolIndicator {
            style = style.fg(rgb(DIM));
        }
        return style;
    }
    let bright = selected
        || (header.expanded
            && (header.group || header.status_diamond || header.keep_expanded_bright));
    if !bright {
        let mut style = Style::default().fg(rgb(MUTED));
        if span.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        return style;
    }
    let mut style = compose_body_style(theme, line, span);
    if span.role == SpanRole::ToolIndicator || (header.group && span.role == SpanRole::Plain) {
        style = style.fg(rgb(FG)).add_modifier(Modifier::BOLD);
    } else if span.role == SpanRole::Plain {
        style = style.fg(rgb(FG));
        if span.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
    }
    style
}

pub(super) fn compose_status_style(color: Color, span: &SpanStyle) -> Style {
    let mut style = Style::default().fg(color);
    if let Some(bg) = span.bg {
        style = style.bg(terminal_color(bg));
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
    let text_fg = body_text_fg(theme);
    let mut style = match line {
        LineStyle::User => Style::default().fg(rgb(FG)).bg(rgb(USER_BG)),
        LineStyle::Heading => Style::default().fg(text_fg).add_modifier(Modifier::BOLD),
        LineStyle::ToolHeader(_) => Style::default().fg(rgb(FG)),
        LineStyle::ToolOutput => Style::default().fg(rgb(TOOL_OUTPUT)),
        LineStyle::System(SystemKind::Info) => Style::default().fg(rgb(DIM)),
        LineStyle::System(SystemKind::Error) => Style::default().fg(rgb(FAILED)),
        LineStyle::Plain => Style::default().fg(text_fg),
    };
    match span.role {
        SpanRole::InlineCode | SpanRole::CodeBlock => {
            style = style.fg(rgb(ACCENT_PRIMARY));
        }
        SpanRole::ToolPath => {
            style = style.fg(rgb(TOOL_PATH));
        }
        SpanRole::ToolPrompt | SpanRole::ToolAuxiliary => {
            style = style.fg(rgb(DIM));
        }
        SpanRole::ToolDiffMeta => {
            style = style.fg(rgb(DIFF_META));
        }
        SpanRole::ToolDiffHunk => {
            style = style.fg(rgb(DIFF_HUNK));
        }
        SpanRole::ToolDiffInsert => {
            style = style.fg(rgb(DIFF_INSERT));
        }
        SpanRole::ToolDiffDelete => {
            style = style.fg(rgb(DIFF_DELETE));
        }
        SpanRole::ToolNumber | SpanRole::ToolMatch => {
            style = style.fg(rgb(TOOL_NUMBER));
        }
        SpanRole::ToolCommand => {
            style = style.fg(rgb(RUNNING));
        }
        SpanRole::ToolString => {
            style = style.fg(rgb(WRITING));
        }
        SpanRole::ToolVariable => {
            style = style.fg(rgb(ACCENT_PRIMARY));
        }
        SpanRole::ToolRunning => {
            style = style.fg(rgb(RUNNING));
        }
        SpanRole::ToolFailed => {
            style = style.fg(rgb(FAILED));
        }
        SpanRole::ToolArgument
        | SpanRole::ToolOperator
        | SpanRole::Link
        | SpanRole::Plain
        | SpanRole::ToolIndicator
        | SpanRole::StreamingCursor
        | SpanRole::StreamingTail => {}
    }
    if let Some(fg) = span.fg {
        style = style.fg(terminal_color(fg));
    }
    if let Some(bg) = span.bg {
        style = style.bg(terminal_color(bg));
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

pub(super) fn terminal_color(color: TerminalColor) -> Color {
    match color {
        TerminalColor::Indexed(index) => Color::Indexed(index),
        TerminalColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}
