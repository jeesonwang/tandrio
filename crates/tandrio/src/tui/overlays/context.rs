use std::collections::BTreeSet;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::modal_window::{
    render_modal_window, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;
use crate::ui::InputEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    Summary,
    Source(usize),
    SourceItem(usize, usize),
    Prompt(usize),
    Item(usize, usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContextPanel {
    pub(crate) report: Arc<shell::ContextReport>,
    pub(crate) focus: Focus,
    open_sources: BTreeSet<usize>,
    open_prompts: BTreeSet<usize>,
    pub(crate) scroll: usize,
    viewport_height: usize,
}

impl ContextPanel {
    pub(crate) fn new(report: Arc<shell::ContextReport>) -> Self {
        Self {
            report,
            focus: Focus::Summary,
            open_sources: BTreeSet::new(),
            open_prompts: BTreeSet::new(),
            scroll: 0,
            viewport_height: 0,
        }
    }

    pub(crate) fn toggle(&mut self) {
        match self.focus {
            Focus::Summary => {}
            Focus::Source(index) => {
                let Some(source) = self.report.breakdown.sources.get(index) else {
                    return;
                };
                if self.open_sources.remove(&index) {
                    return;
                }
                let next = if source.name == "Messages" && !self.report.breakdown.prompts.is_empty()
                {
                    Focus::Prompt(0)
                } else if !source.items.is_empty() {
                    Focus::SourceItem(index, 0)
                } else {
                    return;
                };
                self.open_sources.insert(index);
                self.focus = next;
            }
            Focus::SourceItem(index, _) => {
                self.open_sources.remove(&index);
                self.focus = Focus::Source(index);
            }
            Focus::Prompt(index) => {
                if self.open_prompts.remove(&index) {
                    return;
                }
                if self
                    .report
                    .breakdown
                    .prompts
                    .get(index)
                    .is_some_and(|prompt| !prompt.items.is_empty())
                {
                    self.open_prompts.insert(index);
                    self.focus = Focus::Item(index, 0);
                }
            }
            Focus::Item(index, _) => {
                self.open_prompts.remove(&index);
                self.focus = Focus::Prompt(index);
            }
        }
    }

    pub(crate) fn visible_focuses(&self) -> Vec<Focus> {
        let mut focuses = Vec::new();
        for (source_index, source) in self.report.breakdown.sources.iter().enumerate() {
            focuses.push(Focus::Source(source_index));
            if !self.open_sources.contains(&source_index) {
                continue;
            }
            if source.name == "Messages" {
                for (prompt_index, prompt) in self.report.breakdown.prompts.iter().enumerate() {
                    focuses.push(Focus::Prompt(prompt_index));
                    if self.open_prompts.contains(&prompt_index) {
                        focuses.extend(
                            (0..prompt.items.len())
                                .map(|item_index| Focus::Item(prompt_index, item_index)),
                        );
                    }
                }
            } else {
                focuses.extend(
                    (0..source.items.len())
                        .map(|item_index| Focus::SourceItem(source_index, item_index)),
                );
            }
        }
        focuses
    }

    pub(crate) fn move_by(&mut self, delta: i32) {
        if self.focus == Focus::Summary || (self.focus == Focus::Source(0) && delta < 0) {
            self.focus = Focus::Summary;
            self.scroll = self.scroll.saturating_add_signed(delta as isize);
            return;
        }
        let focuses = self.visible_focuses();
        if focuses.is_empty() {
            return;
        }
        let current = focuses.iter().position(|focus| *focus == self.focus);
        let current = current.unwrap_or(0) as i32;
        let next = current
            .saturating_add(delta)
            .clamp(0, focuses.len().saturating_sub(1) as i32) as usize;
        self.focus = focuses[next];
    }

    pub(crate) fn page_by(&mut self, delta: i32, page_step: i32) {
        let step = page_step.min(self.viewport_height as i32).max(1);
        self.move_by(delta.saturating_mul(step));
    }

    pub(crate) fn home(&mut self) {
        self.focus = Focus::Summary;
        self.scroll = 0;
    }

    pub(crate) fn end(&mut self) {
        if let Some(focus) = self.visible_focuses().last().copied() {
            self.focus = focus;
        }
        self.scroll = usize::MAX;
    }

    fn render_lines(
        &mut self,
        theme: ThemePreference,
        width: usize,
        height: usize,
    ) -> (Vec<Line<'static>>, Vec<(Focus, usize)>) {
        let report_lines = self.report.lines();
        let details_at = report_lines
            .iter()
            .position(|(label, _)| label == "Context Details")
            .unwrap_or(report_lines.len());
        let cache_at = report_lines
            .iter()
            .position(|(label, _)| label == "Prompt Cache")
            .unwrap_or(report_lines.len());
        let mut lines = Vec::new();
        let mut focus_lines = Vec::new();

        push_title(&mut lines, "Context Usage", theme);
        for (label, value) in report_lines[1..details_at].iter() {
            if label == "Free space" || label == "Autocompact buffer" {
                continue;
            }
            if label == "Model" || label == "Used" {
                push_field(&mut lines, theme, width, label, value);
            }
        }

        if let Some(counts) = grid_counts(&self.report) {
            let usage = report_lines[1..details_at]
                .iter()
                .filter(|(label, _)| label != "Model" && label != "Used")
                .cloned()
                .collect::<Vec<_>>();
            push_grid(&mut lines, theme, width, &counts, &usage, &self.report);
        } else {
            for (label, value) in report_lines[1..details_at].iter() {
                if label != "Model" && label != "Used" {
                    push_field(&mut lines, theme, width, label, value);
                }
            }
        }

        lines.push(Line::default());
        push_title(&mut lines, "Context Details", theme);
        for (label, value) in report_lines[details_at + 1..cache_at].iter() {
            push_field(&mut lines, theme, width, label, value);
        }

        lines.push(Line::default());
        push_title(&mut lines, "Prompt Cache", theme);
        for (label, value) in report_lines[cache_at + 1..].iter() {
            push_field(&mut lines, theme, width, label, value);
        }

        lines.push(Line::default());
        push_title(&mut lines, "Included above", theme);
        lines.push(Line::styled(
            "Sources",
            Style::default().fg(rgb(theme.colors().accent_primary)),
        ));
        // Scroll the wrapped summary by line until the first selectable row enters view.
        // Stop there even on PageDown so the first source is ready to expand.
        if self.focus == Focus::Summary && !self.report.breakdown.sources.is_empty() {
            let first_visible = (lines.len() + 1).saturating_sub(height);
            if self.scroll >= first_visible {
                self.scroll = first_visible;
                self.focus = Focus::Source(0);
            }
        }
        for (source_index, source) in self.report.breakdown.sources.iter().enumerate() {
            let line_index = lines.len();
            focus_lines.push((Focus::Source(source_index), line_index));
            let label = if source.name == "Messages" && !self.report.breakdown.prompts.is_empty() {
                format!(
                    "{} ({} prompts)",
                    source_name(&source.name),
                    self.report.breakdown.prompts.len()
                )
            } else {
                source_name(&source.name).to_owned()
            };
            push_selectable_field(
                &mut lines,
                theme,
                width,
                &self.focus,
                Focus::Source(source_index),
                &label,
                &source_value(&self.report, source.tokens),
            );
            if !self.open_sources.contains(&source_index) {
                continue;
            }
            if source.name == "Messages" {
                for (prompt_index, prompt) in self.report.breakdown.prompts.iter().enumerate() {
                    let line_index = lines.len();
                    focus_lines.push((Focus::Prompt(prompt_index), line_index));
                    push_prompt(
                        &mut lines,
                        theme,
                        width,
                        &self.focus,
                        Focus::Prompt(prompt_index),
                        prompt,
                        &self.report,
                    );
                    if self.open_prompts.contains(&prompt_index) {
                        for (item_index, (name, tokens)) in prompt.items.iter().enumerate() {
                            let line_index = lines.len();
                            focus_lines.push((Focus::Item(prompt_index, item_index), line_index));
                            push_selectable_field(
                                &mut lines,
                                theme,
                                width,
                                &self.focus,
                                Focus::Item(prompt_index, item_index),
                                &format!("  {}", safe_item_name(name)),
                                &format_tokens(*tokens),
                            );
                        }
                    }
                }
            } else {
                for (item_index, (name, tokens)) in source.items.iter().enumerate() {
                    let line_index = lines.len();
                    focus_lines.push((Focus::SourceItem(source_index, item_index), line_index));
                    push_selectable_field(
                        &mut lines,
                        theme,
                        width,
                        &self.focus,
                        Focus::SourceItem(source_index, item_index),
                        &format!("  {}", safe_item_name(name)),
                        &format_tokens(*tokens),
                    );
                }
            }
        }
        if self.report.breakdown.prompts.is_empty() {
            return (lines, focus_lines);
        }
        if !self
            .report
            .breakdown
            .sources
            .iter()
            .any(|source| source.name == "Messages")
        {
            lines.push(Line::default());
            lines.push(Line::styled(
                "By prompt · Included above",
                Style::default().fg(rgb(theme.colors().accent_primary)),
            ));
        }
        (lines, focus_lines)
    }

    fn ensure_visible(
        &mut self,
        theme: ThemePreference,
        width: usize,
        height: usize,
    ) -> Vec<Line<'static>> {
        let height = height.max(1);
        self.viewport_height = height;
        let (lines, focus_lines) = self.render_lines(theme, width, height);
        let max_scroll = lines.len().saturating_sub(height);
        self.scroll = self.scroll.min(max_scroll);
        if let Some((_, line)) = focus_lines.iter().find(|(focus, _)| *focus == self.focus) {
            if *line < self.scroll {
                self.scroll = *line;
            } else {
                let focus_height = match self.focus {
                    Focus::Prompt(_) if width < 34 => 9,
                    Focus::Prompt(_) if width < 58 => 5,
                    _ => 1,
                };
                // An oversized row cannot fit in a single viewport. Anchor
                // its label instead of alternating between its top and bottom.
                let focus_end = line.saturating_add(focus_height.min(height));
                if focus_end > self.scroll.saturating_add(height) {
                    self.scroll = focus_end.saturating_sub(height);
                }
            }
        }
        self.scroll = self.scroll.min(max_scroll);
        lines
    }
}

pub(crate) fn grid_counts(report: &shell::ContextReport) -> Option<Vec<u8>> {
    let window = report.window.filter(|window| *window > 0)?;
    let (used, space) = (report.used?, report.space?);
    let groups = shell::allocate(&[used.min(window), space.free, space.buffer], 100);
    let weights: Vec<_> = report
        .breakdown
        .sources
        .iter()
        .map(|source| source.tokens)
        .collect();
    let mut used_counts = if weights.iter().all(|&tokens| tokens == 0) {
        vec![groups[0]]
    } else {
        shell::allocate(&weights, groups[0])
    };
    used_counts.extend_from_slice(&groups[1..]);
    Some(used_counts)
}

pub(crate) fn handle_key(
    panel: &mut ContextPanel,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Enter | KeyCode::Char(' ') => panel.toggle(),
        KeyCode::Up | KeyCode::Char('k' | 'K') => panel.move_by(-1),
        KeyCode::Down | KeyCode::Char('j' | 'J') => panel.move_by(1),
        KeyCode::PageUp => panel.page_by(-1, ctx.page_step),
        KeyCode::PageDown => panel.page_by(1, ctx.page_step),
        KeyCode::Home => panel.home(),
        KeyCode::End => panel.end(),
        KeyCode::Esc => {}
        _ => {}
    }
    None
}

pub(crate) fn draw(
    theme: ThemePreference,
    frame: &mut ratatui::Frame<'_>,
    chrome: &mut ModalWindowState,
    panel: &mut ContextPanel,
) {
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let shortcuts = [
        "↑/↓ select",
        "Enter expand",
        "PgUp/PgDn scroll",
        "Esc close",
    ];
    let config = ModalWindowConfig {
        title: "Context",
        shortcuts: &shortcuts,
        sizing: ModalSizing::large(),
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &config) else {
        let lines = panel.ensure_visible(theme, area.width as usize, area.height as usize);
        Paragraph::new(lines)
            .scroll((panel.scroll as u16, 0))
            .render(area, frame.buffer_mut());
        return;
    };
    chrome.picker_viewport = Some(areas.content);
    let lines = panel.ensure_visible(
        theme,
        areas.content.width as usize,
        areas.content.height as usize,
    );
    Paragraph::new(lines)
        .scroll((panel.scroll as u16, 0))
        .render(areas.content, frame.buffer_mut());
}

fn push_grid(
    lines: &mut Vec<Line<'static>>,
    _theme: ThemePreference,
    width: usize,
    counts: &[u8],
    usage: &[(String, String)],
    report: &shell::ContextReport,
) {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let grid_cell_width = if width >= 60 { 2 } else { 1 };
    let grid_width: usize = 10 * grid_cell_width;
    let mut grid = Vec::new();
    if width >= 10 {
        let mut cells = Vec::new();
        for (index, count) in counts.iter().enumerate() {
            cells.extend(std::iter::repeat_n(
                grid_marker(index, counts.len(), no_color),
                usize::from(*count),
            ));
        }
        cells.resize(
            100,
            grid_marker(counts.len().saturating_sub(1), counts.len(), no_color),
        );
        grid = cells
            .chunks(10)
            .map(|row| {
                let text = if grid_cell_width == 2 {
                    row.iter()
                        .map(|cell| format!("{cell} "))
                        .collect::<String>()
                } else {
                    row.iter().collect::<String>()
                };
                Line::from(text)
            })
            .collect::<Vec<_>>();
    }

    let mut legend = usage.to_vec();
    if legend.iter().all(|(label, _)| {
        !report
            .breakdown
            .sources
            .iter()
            .any(|source| source_name(&source.name) == label)
    }) {
        legend.insert(0, ("Used".into(), used_value(report)));
    }
    if legend.is_empty() {
        legend.push(("Used".into(), used_value(report)));
    }
    let legend = legend
        .into_iter()
        .enumerate()
        .map(|(index, (label, value))| {
            let label = if label == "Messages" && !report.breakdown.prompts.is_empty() {
                format!("{} ({} prompts)", label, report.breakdown.prompts.len())
            } else {
                label
            };
            let label = if width < 34 {
                truncate_width(&label, width.saturating_sub(4))
            } else {
                label
            };
            Line::from(format!(
                "{} {label}  {value}",
                grid_marker(index, counts.len(), no_color)
            ))
        })
        .collect::<Vec<_>>();

    let legend_width = legend
        .iter()
        .map(|line| line.width())
        .max()
        .unwrap_or_default();
    if !grid.is_empty() && width >= grid_width.saturating_add(legend_width).saturating_add(2) {
        for index in 0..grid.len().max(legend.len()) {
            let mut line = grid.get(index).cloned().unwrap_or_default();
            if let Some(legend_line) = legend.get(index) {
                let padding = grid_width.saturating_sub(line.width());
                line.spans.push(Span::raw(" ".repeat(padding + 2)));
                line.spans.extend(legend_line.spans.clone());
            }
            lines.push(line);
        }
    } else {
        lines.extend(grid);
        lines.extend(legend);
    }
}

fn grid_marker(index: usize, count_len: usize, no_color: bool) -> char {
    if index + 2 == count_len {
        if no_color {
            '+'
        } else {
            '▧'
        }
    } else if index + 1 == count_len {
        if no_color {
            '.'
        } else {
            '□'
        }
    } else if no_color {
        const MARKERS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
        char::from(MARKERS[index % MARKERS.len()])
    } else {
        ['■', '◆', '▲', '●', '◈', '▣'][index % 6]
    }
}

fn push_title(lines: &mut Vec<Line<'static>>, title: &str, theme: ThemePreference) {
    lines.push(Line::styled(
        title.to_owned(),
        Style::default()
            .fg(rgb(theme.colors().accent_primary))
            .add_modifier(Modifier::BOLD),
    ));
}

fn push_field(
    lines: &mut Vec<Line<'static>>,
    theme: ThemePreference,
    width: usize,
    label: &str,
    value: &str,
) {
    if width < 34 {
        lines.push(Line::styled(
            label.to_owned(),
            Style::default().fg(rgb(theme.colors().dim)),
        ));
        for value in wrap_display(value, width.saturating_sub(2).max(1)) {
            lines.push(Line::from(format!("  {value}")));
        }
    } else {
        lines.push(super::status::row(theme, label, value, width));
    }
}

fn push_selectable_field(
    lines: &mut Vec<Line<'static>>,
    theme: ThemePreference,
    width: usize,
    focus: &Focus,
    row_focus: Focus,
    label: &str,
    value: &str,
) {
    let selected = *focus == row_focus;
    let prefix = if selected { "› " } else { "  " };
    let mut rendered = Vec::new();
    if width < 34 {
        let label_width = width.saturating_sub(prefix.width()).max(1);
        for (index, text) in wrap_display(label, label_width).into_iter().enumerate() {
            let line_prefix = if index == 0 { prefix } else { "  " };
            rendered.push(Line::from(format!("{line_prefix}{text}")));
        }
        if !value.is_empty() {
            for text in wrap_display(value, width.saturating_sub(2).max(1)) {
                rendered.push(Line::from(format!("  {text}")));
            }
        }
    } else {
        let mut line = super::status::row(theme, label, value, width.saturating_sub(2));
        line.spans.insert(0, Span::raw(prefix));
        rendered.push(line);
    }
    if selected {
        let style = Style::default()
            .bg(rgb(theme.colors().select_bg))
            .add_modifier(Modifier::BOLD);
        for line in &mut rendered {
            *line = line.clone().style(style);
        }
    }
    lines.extend(rendered);
}

fn push_prompt(
    lines: &mut Vec<Line<'static>>,
    theme: ThemePreference,
    width: usize,
    focus: &Focus,
    row_focus: Focus,
    prompt: &shell::PromptRow,
    report: &shell::ContextReport,
) {
    let label = prompt_label(prompt);
    let input = format_tokens(prompt.input);
    let total = format_tokens(prompt.total());
    if width < 58 {
        push_selectable_field(lines, theme, width, focus, row_focus, &label, "");
        push_field(lines, theme, width, "Input", &input);
        push_field(lines, theme, width, "Total", &total);
        push_field(lines, theme, width, "Reply", &format_tokens(prompt.reply));
        push_field(lines, theme, width, "Tools", &format_tokens(prompt.tools));
        return;
    }
    let value = if width >= 58 {
        format!(
            "Input {input}  Reply {}  Tools {}  Total {total}{}",
            format_tokens(prompt.reply),
            format_tokens(prompt.tools),
            window_percent(report.window, prompt.total()),
        )
    } else {
        format!("Input {input}  Total {total}")
    };
    push_selectable_field(lines, theme, width, focus, row_focus, &label, &value);
}

fn source_name(name: &str) -> &str {
    match name {
        "System prompt"
        | "Project instructions"
        | "Skills / Extensions"
        | "Environment"
        | "Built-in tools"
        | "MCP tools"
        | "Other tools"
        | "Compaction summary"
        | "Messages" => name,
        _ => "Other context",
    }
}

fn format_tokens(tokens: u64) -> String {
    let raw = tokens.to_string();
    let first = raw.len() % 3;
    let mut out = String::new();
    if first != 0 {
        out.push_str(&raw[..first]);
    }
    for (index, chunk) in raw.as_bytes()[first..].chunks(3).enumerate() {
        if first != 0 || index > 0 {
            out.push(',');
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or("0"));
    }
    format!("~{out}")
}

fn used_value(report: &shell::ContextReport) -> String {
    report
        .used
        .or(report.estimate)
        .map(format_tokens)
        .unwrap_or_else(|| "—".into())
}

fn source_value(report: &shell::ContextReport, tokens: u64) -> String {
    let mut value = format_tokens(tokens);
    if let Some(window) = report.window.filter(|window| *window > 0) {
        value.push_str(&format!(" ({})", percent(tokens, window)));
    }
    value
}

fn prompt_label(prompt: &shell::PromptRow) -> String {
    prompt.index.map_or_else(
        || format!("Prompt (snapshot #{})", prompt.ordinal + 1),
        |index| format!("Prompt #{index}"),
    )
}

fn safe_item_name(name: &str) -> &'static str {
    if name.starts_with("image") || name.starts_with("Image") {
        "Image"
    } else if name.starts_with("Input") {
        "Input"
    } else if name.starts_with("Reply") {
        "Reply"
    } else if name.starts_with("Reasoning") {
        "Reasoning"
    } else if name.starts_with("Call ") {
        "Tool call"
    } else if name.starts_with("Tool result") {
        "Tool result"
    } else if name.starts_with("Backend tool") {
        "Backend tool"
    } else {
        "Item"
    }
}

fn window_percent(window: Option<u64>, value: u64) -> String {
    window
        .filter(|window| *window > 0)
        .map(|window| format!("  Window {}", percent(value, window)))
        .unwrap_or_default()
}

fn percent(value: u64, window: u64) -> String {
    let scaled = (u128::from(value) * 1000 + u128::from(window) / 2) / u128::from(window);
    format!("{}.{:01}%", scaled / 10, scaled % 10)
}

fn truncate_width(value: &str, width: usize) -> String {
    if value.width() <= width {
        return value.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in value.chars() {
        let ch_width = ch.to_string().width();
        if used + ch_width > width.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::{Mutex, OnceLock};

    fn with_no_color<T>(enabled: bool, render: impl FnOnce() -> T) -> T {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
        let previous = std::env::var_os("NO_COLOR");
        if enabled {
            std::env::set_var("NO_COLOR", "1");
        } else {
            std::env::remove_var("NO_COLOR");
        }
        let result = render();
        match previous {
            Some(value) => std::env::set_var("NO_COLOR", value),
            None => std::env::remove_var("NO_COLOR"),
        }
        result
    }

    fn test_report(prompt_count: usize) -> shell::ContextReport {
        shell::ContextReport {
            model: "test-model".into(),
            window: Some(128_000),
            used: Some(64_000),
            estimate: Some(64_000),
            conservative: Some(64_000),
            provider: true,
            threshold: 80,
            space: Some(shell::Space {
                remaining: 64_000,
                free: 38_400,
                buffer: 25_600,
                at: 102_400,
                until: 38_400,
            }),
            breakdown: shell::Breakdown {
                sources: vec![
                    shell::SourceRow {
                        name: "System prompt".into(),
                        tokens: 20_000,
                        items: vec![("private source sentinel".into(), 20_000)],
                    },
                    shell::SourceRow {
                        name: "Project instructions".into(),
                        tokens: 12_000,
                        items: vec![],
                    },
                    shell::SourceRow {
                        name: "Messages".into(),
                        tokens: 32_000,
                        items: vec![],
                    },
                ],
                prompts: (0..prompt_count)
                    .map(|ordinal| shell::PromptRow {
                        index: Some((ordinal as u64) * 3 + 7),
                        ordinal,
                        input: 100,
                        reply: 60,
                        tools: 40,
                        items: vec![("private prompt sentinel".into(), 40)],
                    })
                    .collect(),
            },
            cache_enabled: true,
            cache: shell::CacheUsageSnapshot {
                last_input_tokens: Some(60_000),
                last_cached_input_tokens: Some(48_000),
                total_input_tokens: 400_000,
                total_cached_input_tokens: 320_000,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area().height)
            .map(|y| {
                (0..buffer.area().width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render_test_backend(panel: &mut ContextPanel, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let mut chrome = ModalWindowState::new();
        terminal
            .draw(|frame| draw(ThemePreference::Oscura, frame, &mut chrome, panel))
            .expect("draw context panel");
        buffer_text(&terminal)
    }

    fn press(panel: &mut ContextPanel, code: KeyCode, width: u16, height: u16) -> String {
        let ctx = OverlayCtx {
            width,
            height,
            page_step: i32::from(height),
            queued: &[],
            cwd: std::path::Path::new("."),
            subagents: &[],
        };
        let key = KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        assert!(handle_key(panel, key, ctx).is_none());
        render_test_backend(panel, width, height)
    }

    #[test]
    fn context_panel_expands_without_requery() {
        let mut report = shell::ContextReport::default();
        report.breakdown.sources.push(shell::SourceRow {
            name: "Messages".into(),
            tokens: 16_000,
            items: vec![],
        });
        report.breakdown.prompts.push(shell::PromptRow {
            index: Some(18),
            ordinal: 1,
            input: 6_500,
            reply: 1_500,
            tools: 8_000,
            items: vec![("Image ×1".into(), 6_000)],
        });
        let report = Arc::new(report);
        let mut panel = ContextPanel::new(report.clone());
        render_test_backend(&mut panel, 120, 60);
        assert_eq!(panel.focus, Focus::Source(0));
        panel.toggle();
        assert_eq!(panel.focus, Focus::Prompt(0));
        panel.toggle();
        assert_eq!(panel.focus, Focus::Item(0, 0));
        panel.toggle();
        assert_eq!(panel.focus, Focus::Prompt(0));
        assert_eq!(report.breakdown.prompts[0].total(), 16_000);
        assert!(Arc::ptr_eq(&report, &panel.report));
    }

    #[test]
    fn unknown_window_keeps_categories_without_a_grid() {
        let mut report = shell::ContextReport {
            used: Some(63_500),
            estimate: Some(63_500),
            conservative: Some(71_200),
            ..Default::default()
        };
        report.breakdown.sources.push(shell::SourceRow {
            name: "Messages".into(),
            tokens: 63_500,
            items: vec![("private sentinel".into(), 1)],
        });
        let report = Arc::new(report);
        let mut panel = ContextPanel::new(report);
        let lines = panel.ensure_visible(ThemePreference::Oscura, 80, 40);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains('■') && !text.contains('□') && !text.contains('▧'));
        assert!(text.contains("Messages"));
        assert!(text.contains("Budget estimate  ~71,200"), "{text}");
        assert!(!text.contains("%"));
    }

    #[test]
    fn context_test_backend_sizes_keep_rows_and_focus_visible() {
        for (width, height) in [(120u16, 40u16), (60u16, 20u16), (18u16, 12u16)] {
            let mut panel = ContextPanel::new(Arc::new(test_report(4)));
            let opening = render_test_backend(&mut panel, width, height);
            assert!(opening.contains("Context Usage"), "{opening}");
            assert_eq!(panel.scroll, 0);
            let mut seen = opening;
            while panel.focus == Focus::Summary {
                let before = panel.scroll;
                let page = press(&mut panel, KeyCode::PageDown, width, height);
                assert!(panel.scroll > before && panel.scroll <= before + panel.viewport_height);
                seen.push_str(&page);
            }
            for needle in [
                "Context Details",
                "Budget estimate",
                "Prompt Cache",
                "Cache total",
            ] {
                assert!(
                    seen.contains(needle),
                    "{width}x{height} missing {needle}\n{seen}"
                );
            }
            assert!(!seen.contains("private source sentinel"));
            assert!(!seen.contains("private prompt sentinel"));

            assert_eq!(panel.focus, Focus::Source(0));
            press(&mut panel, KeyCode::Down, width, height);
            press(&mut panel, KeyCode::Down, width, height);
            let focused = press(&mut panel, KeyCode::Enter, width, height);
            assert_eq!(panel.focus, Focus::Prompt(0));
            assert!(focused.contains("Prompt #7"), "{width}x{height}\n{focused}");
            assert!(focused.contains("Input"), "{width}x{height}\n{focused}");
            assert!(focused.contains("Total"), "{width}x{height}\n{focused}");
            let top = press(&mut panel, KeyCode::Home, width, height);
            assert_eq!(panel.scroll, 0);
            assert!(top.contains("Context Usage"), "{top}");
            press(&mut panel, KeyCode::End, width, height);
            assert_eq!(panel.focus, Focus::Prompt(3));
        }
    }

    #[test]
    fn short_context_panel_scrolls_each_summary_line_and_returns_from_first_source() {
        let mut panel = ContextPanel::new(Arc::new(test_report(1)));
        let opening = render_test_backend(&mut panel, 60, 12);
        assert!(opening.contains("Context Usage"), "{opening}");
        assert_eq!(panel.focus, Focus::Summary);
        while panel.focus == Focus::Summary {
            let before = panel.scroll;
            press(&mut panel, KeyCode::Down, 60, 12);
            assert_eq!(panel.scroll, before + 1);
        }
        assert_eq!(panel.focus, Focus::Source(0));
        press(&mut panel, KeyCode::Enter, 60, 12);
        assert_eq!(panel.focus, Focus::SourceItem(0, 0));
        press(&mut panel, KeyCode::Enter, 60, 12);
        assert_eq!(panel.focus, Focus::Source(0));
        let mut frame = press(&mut panel, KeyCode::Up, 60, 12);
        while panel.scroll > 0 {
            let before = panel.scroll;
            frame = press(&mut panel, KeyCode::Up, 60, 12);
            assert_eq!(panel.scroll, before - 1);
        }
        assert_eq!(panel.focus, Focus::Summary);
        assert!(frame.contains("Context Usage"), "{frame}");
    }

    #[test]
    fn short_context_panel_pages_without_selectable_sources() {
        let mut report = test_report(0);
        report.breakdown.sources.clear();
        let mut panel = ContextPanel::new(Arc::new(report));
        let opening = render_test_backend(&mut panel, 60, 12);
        assert!(opening.contains("Context Usage"), "{opening}");
        press(&mut panel, KeyCode::PageDown, 60, 12);
        assert!(panel.scroll > 0);
        let bottom = press(&mut panel, KeyCode::End, 60, 12);
        assert!(bottom.contains("Cache total"), "{bottom}");
        let before = panel.scroll;
        press(&mut panel, KeyCode::PageUp, 60, 12);
        assert!(panel.scroll < before);
        let top = press(&mut panel, KeyCode::Home, 60, 12);
        assert!(top.contains("Context Usage"), "{top}");
        assert_eq!(panel.scroll, 0);
    }

    #[test]
    fn context_test_backend_wide_layout_places_grid_and_legend_together() {
        let rendered = with_no_color(false, || {
            let mut report = test_report(1);
            report.conservative = Some(80_000);
            let mut panel = ContextPanel::new(Arc::new(report));
            render_test_backend(&mut panel, 120, 40)
        });
        assert!(
            rendered.contains("Budget estimate  ~80,000 (62.5%)"),
            "{rendered}"
        );
        assert!(
            rendered
                .lines()
                .any(|line| line.contains("System prompt") && line.contains('■')),
            "{rendered}"
        );
    }

    #[test]
    fn context_test_backend_no_color_keeps_source_markers_distinct() {
        let rendered = with_no_color(true, || {
            let mut panel = ContextPanel::new(Arc::new(test_report(1)));
            render_test_backend(&mut panel, 120, 40)
        });
        assert!(rendered.contains("A System prompt"), "{rendered}");
        assert!(rendered.contains("B Project instructions"), "{rendered}");
        assert!(!rendered.contains("#"), "{rendered}");
    }

    #[test]
    fn zero_window_matches_unknown_window_and_preserves_cache_rates() {
        let mut report = test_report(1);
        report.window = Some(0);
        report.used = Some(63_500);
        report.estimate = Some(63_500);
        report.conservative = Some(71_200);
        assert!(grid_counts(&report).is_none());
        let mut panel = ContextPanel::new(Arc::new(report));
        let lines = panel.ensure_visible(ThemePreference::Oscura, 120, 40);
        let rendered = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.matches("80%").count() >= 2, "{rendered}");
        assert!(!rendered.contains("Window 49.6%"), "{rendered}");
        assert!(!rendered.contains("System prompt  ~20,000 ("), "{rendered}");
    }

    #[test]
    fn oversized_prompt_stays_at_the_same_position_across_redraws() {
        let mut panel = ContextPanel::new(Arc::new(test_report(2)));
        panel.focus = Focus::Source(2);
        panel.toggle();
        let first = render_test_backend(&mut panel, 30, 8);
        assert!(first.contains("Prompt #"), "{first}");
        for _ in 0..3 {
            assert_eq!(render_test_backend(&mut panel, 30, 8), first);
        }
    }

    #[test]
    fn long_session_focus_reaches_first_and_last_prompt_with_gapped_numbers() {
        let mut panel = ContextPanel::new(Arc::new(test_report(200)));
        panel.focus = Focus::Source(2);
        panel.toggle();
        assert_eq!(panel.focus, Focus::Prompt(0));
        panel.move_by(199);
        assert_eq!(panel.focus, Focus::Prompt(199));
        let last = render_test_backend(&mut panel, 18, 12);
        assert!(last.contains("Prompt #604"), "{last}");
        assert!(last.contains("Input"), "{last}");
        assert!(last.contains("Total"), "{last}");
        panel.home();
        panel.focus = Focus::Source(2);
        panel.move_by(1);
        assert_eq!(panel.focus, Focus::Prompt(0));
        let first = render_test_backend(&mut panel, 18, 12);
        assert!(first.contains("Prompt #7"), "{first}");
        assert!(!first.contains("private prompt sentinel"), "{first}");
    }
}
