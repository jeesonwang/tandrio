use super::*;

pub(super) fn paint_entry_line(
    line: PaintedLine,
    width: usize,
    animation_tick: u64,
    status_tick: u64,
    streaming_reply: bool,
    selected: bool,
    theme: ThemePreference,
) -> Line<'static> {
    let frame = line.frame;
    let background = line.background;
    if matches!(line.style, LineStyle::User) {
        return paint_user_line(line, width);
    }
    let header = line.header;
    let line_style = line.style;
    let running_wave = matches!(line_style, LineStyle::ToolHeader(ToolStatus::Running))
        && header.is_some_and(|header| selected || header.status_diamond);
    let pulse_diamond = header.is_some_and(|header| header.pulse_diamond);
    let mut spans: Vec<Span> = line
        .spans
        .into_iter()
        .map(|span| {
            let text = if span.style.role == SpanRole::ToolIndicator {
                selection_indicator_glyph(header).to_string()
            } else {
                span.text
            };
            let mut style =
                compose_style_with_theme(theme, line_style, &span.style, header, selected);
            if streaming_reply && span.style.role == SpanRole::StreamingCursor {
                style = style.fg(rgb(FG)).bg(cursor_pulse_bg(theme, status_tick));
            } else if streaming_reply && span.style.role == SpanRole::StreamingTail {
                let num = cursor_pulse_intensity(status_tick);
                let peak = (
                    blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
                    blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
                    blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
                );
                style = style.fg(Color::Rgb(
                    blend_channel(FG.0, peak.0, num, 256),
                    blend_channel(FG.1, peak.1, num, 256),
                    blend_channel(FG.2, peak.2, num, 256),
                ));
            }
            if pulse_diamond && span.style.role == SpanRole::ToolIndicator {
                style = style.fg(running_wave_color(animation_tick));
            } else if running_wave
                && span.style.role != SpanRole::ToolFailed
                && matches!(
                    span.style.role,
                    SpanRole::ToolRunning | SpanRole::ToolIndicator
                )
            {
                style = style.fg(running_wave_color(animation_tick));
            }
            Span::styled(text, style)
        })
        .collect();
    if let Some(ts) = line.timestamp {
        spans.push(Span::styled(ts, Style::default().fg(rgb(DIM))));
    }
    let mut painted = Line::from(spans);
    painted.spans = apply_tool_frame(painted.spans, frame, animation_tick);
    painted.spans = apply_line_background(painted.spans, background, frame, width);
    pad_line_to_width(painted, width)
}

pub(super) fn selection_indicator_glyph(header: Option<HeaderPresentation>) -> &'static str {
    match header {
        Some(header) if header.group => {
            if header.expanded {
                "⌄"
            } else {
                "›"
            }
        }
        _ => "◆",
    }
}

pub(super) fn pad_line_to_width(mut line: Line<'static>, width: usize) -> Line<'static> {
    let used = line.width();
    if used < width {
        line.push_span(Span::raw(" ".repeat(width - used)));
    }
    line
}

pub(super) fn follow_cue_label(new_output: bool, width: usize) -> Option<&'static str> {
    let labels: &[&str] = if new_output {
        &[
            " ↓ New messages · esc ",
            " ↓ New messages ",
            " ↓ New · esc ",
            " ↓ New ",
            " ↓ ",
        ]
    } else {
        &[
            " ↓ Jump to bottom · esc ",
            " ↓ Jump to bottom ",
            " ↓ Bottom · esc ",
            " ↓ Bottom ",
            " ↓ ",
        ]
    };
    labels
        .iter()
        .copied()
        .find(|label| UnicodeWidthStr::width(*label) <= width)
}

pub(super) fn follow_cue_style(theme: ThemePreference, hovered: bool) -> Style {
    let colors = cue_palette(theme);
    if hovered {
        Style::default()
            .fg(rgb(colors.hover_fg))
            .bg(rgb(colors.hover_bg))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(rgb(colors.fg)).bg(rgb(colors.bg))
    }
}

pub(super) fn centered_label_line(label: &str, width: usize, style: Style) -> Line<'static> {
    let text = truncate_cols(label, width);
    let used = UnicodeWidthStr::width(text.as_str());
    let left = width.saturating_sub(used) / 2;
    let mut line = Line::default();
    if left > 0 {
        line.push_span(Span::raw(" ".repeat(left)));
    }
    if !text.is_empty() {
        line.push_span(Span::styled(text, style));
    }
    pad_line_to_width(line, width)
}

pub(super) fn apply_tool_frame(
    spans: Vec<Span<'static>>,
    frame: ToolFrame,
    _animation_tick: u64,
) -> Vec<Span<'static>> {
    let ToolFrame::Rail { indent, .. } = frame else {
        return spans;
    };
    let mut out = Vec::with_capacity(spans.len() + 2);
    out.push(Span::styled(
        "│".to_string(),
        Style::default().fg(rgb(BORDER_MUTED)),
    ));
    if indent > 0 {
        out.push(Span::raw(" ".repeat(indent as usize)));
    }
    out.extend(spans);
    out
}

pub(super) fn apply_line_background(
    mut spans: Vec<Span<'static>>,
    background: Option<ToolLineBg>,
    frame: ToolFrame,
    width: usize,
) -> Vec<Span<'static>> {
    let Some(background) = background else {
        return spans;
    };
    let color = rgb(match background {
        ToolLineBg::DiffInsert => DIFF_INSERT_BG,
        ToolLineBg::DiffDelete => DIFF_DELETE_BG,
    });
    let skip_rail = !matches!(frame, ToolFrame::None);
    for (index, span) in spans.iter_mut().enumerate() {
        if skip_rail && index == 0 {
            continue;
        }
        span.style = span.style.bg(color);
    }
    let used = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>();
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(color),
        ));
    }
    spans
}

pub(super) fn render_text_selection(
    frame: &mut Frame<'_>,
    area: Rect,
    highlights: &[(usize, std::ops::Range<usize>)],
) {
    let buffer = frame.buffer_mut();
    for (row, columns) in highlights {
        let Ok(row) = u16::try_from(*row) else {
            continue;
        };
        if row >= area.height {
            continue;
        }
        let y = area.y.saturating_add(row);
        let start = columns.start.min(area.width as usize) as u16;
        let end = columns.end.min(area.width as usize) as u16;
        for column in start..end {
            buffer[(area.x.saturating_add(column), y)]
                .modifier
                .insert(Modifier::REVERSED);
        }
    }
}

#[allow(dead_code)]
pub(super) fn paint_running_tool(text: String, animation_tick: u64) -> Line<'static> {
    let color = running_wave_color(animation_tick);
    let (body, suffix) = text
        .strip_suffix(" running")
        .map_or((text.as_str(), ""), |body| (body, " running"));
    let (bullet, body) = body
        .strip_prefix('◆')
        .map_or(("", body), |rest| ("◆", rest));
    let mut spans = Vec::with_capacity(3);
    if !bullet.is_empty() {
        spans.push(Span::styled(
            bullet.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(body.to_string(), Style::default().fg(rgb(FG))));
    if !suffix.is_empty() {
        spans.push(Span::styled(suffix.to_string(), Style::default().fg(color)));
    }
    Line::from(spans)
}

pub(super) fn dim_accent(theme: ThemePreference, accent: (u8, u8, u8)) -> Color {
    let base = theme_paint(theme).blend_bg;
    Color::Rgb(
        dim_channel(base.0, accent.0),
        dim_channel(base.1, accent.1),
        dim_channel(base.2, accent.2),
    )
}

pub(super) fn dim_channel(base: u8, original: u8) -> u8 {
    (base as f32 * 0.5 + original as f32 * 0.5).round() as u8
}

pub(super) fn running_wave_color(animation_tick: u64) -> Color {
    wave_color(animation_tick, RUNNING)
}

pub(super) fn wave_color(animation_tick: u64, accent: (u8, u8, u8)) -> Color {
    let phase = animation_tick % TOOL_ANIMATION_STEPS;
    let half = TOOL_ANIMATION_STEPS / 2;
    let strength = if phase <= half {
        phase
    } else {
        TOOL_ANIMATION_STEPS - phase
    };
    Color::Rgb(
        blend_channel(DIM.0, accent.0, strength, half),
        blend_channel(DIM.1, accent.1, strength, half),
        blend_channel(DIM.2, accent.2, strength, half),
    )
}

pub(super) fn blend_channel(from: u8, to: u8, numerator: u64, denominator: u64) -> u8 {
    let from = u64::from(from);
    let to = u64::from(to);
    ((from * (denominator - numerator) + to * numerator) / denominator) as u8
}

pub(super) fn cursor_pulse_intensity(status_tick: u64) -> u64 {
    let t = (status_tick % 15) as f64 / 15.0;
    let intensity = 0.5 * (1.0 - (std::f64::consts::PI * 2.0 * t).cos());
    (intensity * 256.0).round().min(256.0) as u64
}

pub(super) fn cursor_pulse_bg(theme: ThemePreference, status_tick: u64) -> Color {
    let paint = theme_paint(theme);
    if !paint.cursor_blends {
        return Color::Reset;
    }
    let from = paint.palette.background;
    let accent = paint.palette.running;
    let num = cursor_pulse_intensity(status_tick);
    let trough = (
        blend_channel(from.0, accent.0, 15, 100),
        blend_channel(from.1, accent.1, 15, 100),
        blend_channel(from.2, accent.2, 15, 100),
    );
    let peak = (
        blend_channel(from.0, accent.0, 55, 100),
        blend_channel(from.1, accent.1, 55, 100),
        blend_channel(from.2, accent.2, 55, 100),
    );
    Color::Rgb(
        blend_channel(trough.0, peak.0, num, 256),
        blend_channel(trough.1, peak.1, num, 256),
        blend_channel(trough.2, peak.2, num, 256),
    )
}

pub(super) fn paint_user_line(line: PaintedLine, width: usize) -> Line<'static> {
    let dim = Style::default().fg(rgb(DIM)).bg(rgb(USER_BG));
    let mut used = 0usize;
    let mut spans = Vec::new();
    for span in line.spans {
        used += UnicodeWidthStr::width(span.text.as_str());
        let style = if span.style.role == SpanRole::ToolIndicator {
            Style::default()
                .fg(rgb(DIM))
                .bg(rgb(USER_BG))
                .add_modifier(Modifier::BOLD | Modifier::DIM)
        } else {
            compose_style(LineStyle::User, &span.style, None, false)
        };
        spans.push(Span::styled(span.text, style));
    }
    if let Some(ts) = line.timestamp {
        used += UnicodeWidthStr::width(ts.as_str());
        spans.push(Span::styled(ts, dim));
    }
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(rgb(USER_BG)),
        ));
    }
    Line::from(spans)
}

#[allow(dead_code)]
pub(super) fn paint_tool_status(text: String, suffix: &str, color: Color) -> Line<'static> {
    let (body, status) = text
        .strip_suffix(suffix)
        .map_or((text.as_str(), ""), |body| (body, suffix));
    let (label, summary) = body
        .split_once("  ")
        .map_or((body, ""), |(label, summary)| (label, summary));
    let mut spans = Vec::with_capacity(4);
    if color == rgb(OK) {
        let (marker, label) = label
            .strip_prefix('◆')
            .map_or(("", label), |label| ("◆", label));
        if !marker.is_empty() {
            spans.push(Span::styled(marker, Style::default().fg(rgb(DIM))));
        }
        if !label.is_empty() {
            spans.push(Span::styled(
                label.to_string(),
                Style::default().fg(rgb(FG)),
            ));
        }
    } else {
        spans.push(Span::styled(
            label.to_string(),
            Style::default().fg(rgb(FG)),
        ));
    }
    if !summary.is_empty() {
        spans.push(Span::styled(
            format!("  {summary}"),
            Style::default().fg(rgb(FG)),
        ));
    }
    if !status.is_empty() {
        spans.push(Span::styled(status.to_string(), Style::default().fg(color)));
    }
    Line::from(spans)
}

pub(crate) fn truncate_cols(text: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if cols.saturating_add(w) > max_cols {
            break;
        }
        out.push(c);
        cols = cols.saturating_add(w);
    }
    out
}
