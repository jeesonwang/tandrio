use std::ops::Range;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::overlays::permission::ApprovalAnchor;
use super::wrap_display;
use crate::config::ThemePreference;
#[cfg(test)]
use crate::tui::SLASH_SEL;

pub(crate) const MAX_BODY_ROWS: usize = 8;
pub(crate) const MAX_QUESTION_BODY_ROWS: usize = 16;

/// Clear whole wide glyphs intersecting either edge before painting an overlay.
/// A surviving glyph just outside the left edge would make terminal diffing
/// skip the overlay's first cell as its continuation.
pub(crate) fn clear_overlay_area(buf: &mut Buffer, area: Rect) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    for y in area.y..area.bottom() {
        for x in buf.area.x..area.right() {
            let width = UnicodeWidthStr::width(buf[(x, y)].symbol()) as u16;
            let end = x.saturating_add(width);
            if width > 1 && ((x < area.x && end > area.x) || end > area.right()) {
                let bg = buf[(x, y)].bg;
                for col in x..end.min(buf.area.right()) {
                    buf[(col, y)].reset();
                    buf[(col, y)].set_bg(bg);
                }
            }
        }
    }
    Clear.render(area, buf);
}
pub(crate) const PERMISSION_DOUBLE_CLICK_MS: u128 = 300;
const SCROLLBAR_THUMB_BLOCK: &str = "█";

pub(crate) fn scrollbar_thumb(offset: usize, n: usize, view: usize) -> Option<(usize, usize)> {
    if view == 0 || n <= view {
        return None;
    }
    let thumb_h = view.saturating_mul(view).saturating_div(n).max(1).min(view);
    let max_scroll = n - view;
    let thumb_y = offset.min(max_scroll).saturating_mul(view - thumb_h) / max_scroll;
    Some((thumb_y, thumb_h))
}

pub(crate) fn paint_overlay_scrollbar(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    body: Rect,
    thumb: (usize, usize),
) {
    let colors = theme.colors();
    if body.width == 0 || body.height == 0 {
        return;
    }
    let x = body.right().saturating_sub(1);
    let (thumb_y, thumb_h) = thumb;
    let thumb_end = thumb_y.saturating_add(thumb_h);
    let buf = frame.buffer_mut();
    for row in 0..body.height as usize {
        let y = body.y.saturating_add(row as u16);
        let on_thumb = row >= thumb_y && row < thumb_end;
        if let Some(cell) = buf.cell_mut((x, y)) {
            if on_thumb {
                // Background matches the glyph so the thumb stays a flat bar across the cell.
                cell.set_symbol(SCROLLBAR_THUMB_BLOCK);
                cell.set_style(
                    Style::default()
                        .fg(rgb(colors.scrollbar_thumb))
                        .bg(rgb(colors.scrollbar_thumb)),
                );
            } else {
                cell.set_symbol(" ");
                cell.set_style(
                    Style::default()
                        .fg(rgb(colors.fg))
                        .bg(rgb(colors.background)),
                );
            }
        }
    }
}

pub(crate) fn outer_hpad(width: u16) -> u16 {
    if width >= 40 {
        2
    } else if width >= 8 {
        1
    } else {
        0
    }
}

pub(crate) fn outer_vpad(height: u16) -> u16 {
    if height >= 16 {
        1
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PermissionChoice {
    pub key: char,
    pub submit: &'static str,
    pub label: &'static str,
}

impl PermissionChoice {
    pub(crate) fn requires_content(self) -> bool {
        self.key != 'n'
    }

    pub(crate) fn action(self) -> crate::ui::PermissionAction {
        match self.key {
            'y' => crate::ui::PermissionAction::AllowOnce,
            'a' => crate::ui::PermissionAction::AllowSession,
            'c' => crate::ui::PermissionAction::EditGuidance,
            _ => crate::ui::PermissionAction::Deny,
        }
    }
}

const CHOICE_ALLOW_ONCE: PermissionChoice = PermissionChoice {
    key: 'y',
    submit: "y",
    label: "Allow once",
};
const CHOICE_ALLOW_SESSION: PermissionChoice = PermissionChoice {
    key: 'a',
    submit: "a",
    label: "Allow for this session",
};
const CHOICE_DENY: PermissionChoice = PermissionChoice {
    key: 'n',
    submit: "n",
    label: "Deny",
};
const CHOICE_EDIT_GUIDANCE: PermissionChoice = PermissionChoice {
    key: 'c',
    submit: "c",
    label: "Deny and guide",
};

pub(crate) const PERMISSION_CHOICES: [PermissionChoice; 4] = [
    CHOICE_ALLOW_ONCE,
    CHOICE_ALLOW_SESSION,
    CHOICE_DENY,
    CHOICE_EDIT_GUIDANCE,
];

const SESSION_NO_GUIDE_CHOICES: [PermissionChoice; 3] =
    [CHOICE_ALLOW_ONCE, CHOICE_ALLOW_SESSION, CHOICE_DENY];

const ONCE_GUIDE_CHOICES: [PermissionChoice; 3] =
    [CHOICE_ALLOW_ONCE, CHOICE_DENY, CHOICE_EDIT_GUIDANCE];

const ONCE_CHOICES: [PermissionChoice; 2] = [CHOICE_ALLOW_ONCE, CHOICE_DENY];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermissionFocus {
    Queue,
    Composer,
    Overlay,
    Review,
}

pub(crate) struct PermissionCardState {
    pub(crate) prompt_id: Option<uuid::Uuid>,
    pub(crate) requirement: tools::PermissionRequirement,
    pub(crate) can_allow_session: bool,
    pub(crate) can_guide: bool,
    pub(crate) grant_label: Option<String>,
    pub(crate) mcp_display: Option<tools::McpDisplay>,
    /// Input captured before the active card's first usable frame is stale.
    pub(crate) actions_presented_at: Option<std::time::Instant>,
    /// Latched for this prompt until the user explicitly enters review.
    pub(crate) focus: PermissionFocus,
    pub(crate) guidance_active: bool,
    pub(crate) guidance_editor: super::overlays::rename::RenameState,
    pub(crate) tool_name: String,
    pub(crate) summary: String,
    pub(crate) source_agent_id: Option<String>,
    pub(crate) source_agent_path: Option<String>,
    pub(crate) source_session_id: Option<String>,
    pub(crate) root_session_id: String,
    pub(crate) pending_count: usize,
    pub(crate) root_edit_entry: Option<super::EntryId>,
    /// Only Some(true) replaces the inline preview with a fully visible root diff.
    /// None means the current transcript cannot supply the preview.
    pub(crate) root_edit_visible: Option<bool>,
    pub(crate) classifier_reason: Option<String>,
    /// The plain text SessionView entry has no preview or grant metadata.
    pub(crate) plain_ask: bool,
    pub(crate) command: Option<String>,
    pub(crate) details: Option<String>,
    pub(crate) expanded: bool,
    pub(crate) edit_preview: bool,
    /// Diff carried by this prompt when the visible transcript does not own the edit.
    pub(crate) inline_edit: Vec<super::tool_display::ToolLogicalLine>,
    pub(crate) body_scroll: usize,
    pub(crate) body_anchor: Option<ApprovalAnchor>,
    pub(crate) collapsed_anchor: Option<ApprovalAnchor>,
    pub(crate) selected: usize,
    pub(crate) hovered: Option<usize>,
}

impl PermissionCardState {
    pub(crate) fn new(tool_name: &str, summary: &str) -> Self {
        Self {
            prompt_id: None,
            requirement: Default::default(),
            can_allow_session: true,
            can_guide: false,
            grant_label: None,
            mcp_display: None,
            actions_presented_at: None,
            focus: PermissionFocus::Review,
            guidance_active: false,
            guidance_editor: super::overlays::rename::RenameState {
                buffer: String::new(),
                cursor: 0,
            },
            tool_name: tool_name.to_string(),
            summary: summary.to_string(),
            source_agent_id: None,
            source_agent_path: None,
            source_session_id: None,
            root_session_id: String::new(),
            pending_count: 0,
            root_edit_entry: None,
            root_edit_visible: None,
            classifier_reason: None,
            plain_ask: false,
            command: (tool_name == "bash").then(|| summary.to_string()),
            details: None,
            expanded: false,
            edit_preview: false,
            inline_edit: Vec::new(),
            body_scroll: 0,
            body_anchor: None,
            collapsed_anchor: None,
            selected: 0,
            hovered: None,
        }
    }

    pub(crate) fn uses_approval_layout(&self) -> bool {
        self.mcp_display.is_none()
            && (self.tool_name == "bash" || (self.tool_name == "edit_file" && self.edit_preview))
    }

    pub(crate) fn approval_source(&self) -> Option<&str> {
        self.source_agent_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.source_session_id
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                self.source_agent_id
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| self.source_agent_id.is_some().then_some("Subagent"))
    }

    pub(crate) fn header_tool_line(&self) -> String {
        self.header_tool_line_in(usize::MAX, false)
    }

    pub(crate) fn header_tool_line_in(&self, width: usize, in_child: bool) -> String {
        let mcp_label;
        let tool = match self.mcp_display.as_ref() {
            Some(mcp) => {
                mcp_label = format!("{} / {}", mcp.server, mcp.tool);
                mcp_label.as_str()
            }
            None => crate::tui::tool_label(&self.tool_name),
        };
        match self
            .approval_source()
            .or_else(|| (in_child && self.source_agent_id.is_none()).then_some("/root"))
        {
            Some(agent) => {
                let tag;
                let agent = if agent.width() > width {
                    tag = requester_tag(agent);
                    &tag
                } else {
                    agent
                };
                let reserved = " · ".width() + agent.width();
                if reserved >= width {
                    return truncate_width(agent, width);
                }
                let budget = width - reserved;
                if tool.width() <= budget {
                    format!("{tool} · {agent}")
                } else {
                    format!("{}… · {agent}", truncate_width(tool, budget - 1))
                }
            }
            None if tool.width() > width => truncate_width(tool, width),
            None => tool.to_string(),
        }
    }

    pub(crate) fn choices(&self) -> &'static [PermissionChoice] {
        match (
            self.can_allow_session && self.requirement.allows_reusable(),
            self.can_guide,
        ) {
            (true, true) => &PERMISSION_CHOICES,
            (true, false) => &SESSION_NO_GUIDE_CHOICES,
            (false, true) => &ONCE_GUIDE_CHOICES,
            (false, false) => &ONCE_CHOICES,
        }
    }

    pub(crate) fn option_count(&self) -> usize {
        self.choices().len()
    }

    pub(crate) fn footer_rows(
        &self,
        theme: ThemePreference,
        inner_width: usize,
        content_unavailable: bool,
    ) -> Vec<PermissionOptionRenderRow> {
        let colors = theme.colors();
        if self.guidance_active {
            if inner_width == 0 {
                return Vec::new();
            }
            let prompt = truncate_width("Tell it what to do differently:", inner_width);
            let prompt_pad =
                " ".repeat(inner_width.saturating_sub(UnicodeWidthStr::width(prompt.as_str())));
            let prompt_row = PermissionOptionRenderRow {
                option_index: 0,
                text: format!("{prompt}{prompt_pad}"),
                line: Line::from(Span::styled(
                    format!("{prompt}{prompt_pad}"),
                    Style::default()
                        .fg(rgb(colors.accent_primary))
                        .bg(rgb(colors.permission_bg)),
                )),
                bg: rgb(colors.permission_bg),
            };
            let prefix = "> ";
            let budget = inner_width.saturating_sub(2);
            let (shown, _) = super::input_box::edit_window(
                &self.guidance_editor.buffer,
                self.guidance_editor.cursor,
                budget,
            );
            let shown = truncate_width(&shown, budget);
            let used = 2usize.saturating_add(UnicodeWidthStr::width(shown.as_str()));
            let pad = " ".repeat(inner_width.saturating_sub(used));
            let text = format!("{prefix}{shown}{pad}");
            let input_row = PermissionOptionRenderRow {
                option_index: 1,
                text: text.clone(),
                line: Line::from(vec![
                    Span::styled(
                        prefix,
                        Style::default()
                            .fg(rgb(theme.user_row().accent))
                            .bg(rgb(colors.user_bg))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{shown}{pad}"),
                        Style::default()
                            .fg(rgb(theme.user_row().text))
                            .bg(rgb(colors.user_bg)),
                    ),
                ]),
                bg: rgb(colors.user_bg),
            };
            return vec![prompt_row, input_row];
        }
        permission_option_rows(
            theme,
            self,
            inner_width,
            (self.focus == PermissionFocus::Review).then_some(self.selected),
            self.hovered,
            content_unavailable,
        )
    }

    pub(crate) fn footer_row_owners(
        &self,
        theme: ThemePreference,
        inner_width: usize,
    ) -> Vec<usize> {
        // The blocked marker has the same width. Measuring owners must not
        // depend on the review hint, which itself needs the measured layout.
        self.footer_rows(theme, inner_width, false)
            .into_iter()
            .map(|row| row.option_index)
            .collect()
    }

    pub(crate) fn move_selection(&mut self, delta: i32) {
        let last = self.option_count().saturating_sub(1) as i32;
        let next = (self.selected as i32).saturating_add(delta).clamp(0, last);
        self.selected = next as usize;
    }

    pub(crate) fn select(&mut self, idx: usize) {
        if idx < self.option_count() {
            self.selected = idx;
        }
    }

    pub(crate) fn scroll_body_to(&mut self, next: usize) {
        if self.body_scroll != next {
            self.body_scroll = next;
            self.body_anchor = None;
        }
    }

    pub(crate) fn scroll_by(&mut self, delta: i32, visible: usize, body_len: usize) {
        let max = body_len.saturating_sub(visible);
        self.scroll_body_to(
            self.body_scroll
                .saturating_add_signed(delta as isize)
                .min(max),
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardLayout {
    pub outer: Rect,
    pub header: Rect,
    pub body: Rect,
    pub footer: Rect,
    pub visible_body: Range<usize>,
    pub visible_footer: Range<usize>,
    pub row_hits: Vec<(usize, Rect)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayoutMode {
    Normal,
    PermissionTiny,
    SlashTiny,
}

#[derive(Clone, Debug)]
pub(crate) struct LayoutRequest {
    pub width: u16,
    pub height: u16,
    pub permission: bool,
    pub permission_metrics: PermissionMetrics,
    pub permission_footer_lines: u16,
    /// Keep a scrollable row below the title and tool name for MCP arguments.
    pub reserve_permission_body: bool,
    pub question: bool,
    pub slash_rows: usize,
    /// Completion menus retain a row of the measured transcript.
    pub completion: bool,
    /// Rows drawn above the capped list (for example, a search bar + divider).
    pub card_header_rows: u16,
    /// Rows drawn under the capped list, such as the model name. They do not
    /// consume `MAX_BODY_ROWS`.
    pub card_footer_rows: u16,
    pub confirmation: bool,
    pub cue: bool,
    /// One base row participates in compaction. Continuations use spare rows only.
    pub toast_rows: u16,
    pub toast_urgent: bool,
    pub status: bool,
    pub todo_list_rows: u16,
    pub queue_list_rows: u16,
    pub queue_focused: bool,
    pub input_content_rows: u16,
    /// Right-rail columns. `0` keeps the full inner width.
    pub rail_cols: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenLayout {
    pub mode: LayoutMode,
    pub header: Rect,
    pub transcript: Rect,
    pub card: Rect,
    pub confirmation: Rect,
    pub cue: Rect,
    pub toast: Rect,
    pub status: Rect,
    pub todo_list: Rect,
    pub queue_list: Rect,
    pub input: Rect,
    pub footer: Rect,
    /// Right rail beside the left stack. Not included in `heights_sum`.
    pub rail: Rect,
}

impl ScreenLayout {
    pub(crate) fn heights_sum(&self) -> u16 {
        // The rail sits beside the stack, so its rows are not part of the sum.
        let stacked = self
            .header
            .height
            .saturating_add(self.transcript.height)
            .saturating_add(self.confirmation.height)
            .saturating_add(self.cue.height)
            .saturating_add(self.toast.height)
            .saturating_add(self.status.height)
            .saturating_add(self.todo_list.height)
            .saturating_add(self.queue_list.height)
            .saturating_add(self.input.height)
            .saturating_add(self.footer.height);
        if self.mode == LayoutMode::Normal {
            stacked
        } else {
            stacked.saturating_add(self.card.height)
        }
    }
}

pub(super) fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn truncate_width(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut cols = 0usize;
    for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text, true) {
        let w = UnicodeWidthStr::width(grapheme);
        if cols.saturating_add(w) > max {
            break;
        }
        out.push_str(grapheme);
        cols = cols.saturating_add(w);
    }
    out
}

/// A local visual hint for an overlong requester. Never used for identity,
/// navigation or authorization. The full requester remains in the body.
pub(super) fn requester_tag(source: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    source.hash(&mut hash);
    format!("#{:06x}", hash.finish() & 0xffffff)
}

pub(crate) fn permission_title(width: u16) -> &'static str {
    const FULL: &str = "Permission required";
    const SHORT: &str = "Permission";
    let budget = (width as usize).saturating_sub(4);
    if UnicodeWidthStr::width(FULL) <= budget {
        FULL
    } else {
        SHORT
    }
}

pub(crate) fn permission_digit_index(key: char) -> Option<usize> {
    Some(key.to_digit(10)?.checked_sub(1)? as usize)
}

pub(crate) fn permission_content_width(width: usize) -> usize {
    let inset = if width >= 5 {
        4 // One border and one padding cell on each side.
    } else if width >= 3 {
        2
    } else {
        0
    };
    width.saturating_sub(inset)
}

fn permission_content_origin(area: Rect) -> (u16, u16) {
    let width = permission_content_width(area.width as usize) as u16;
    let pad = area.width.saturating_sub(width) / 2;
    (area.x.saturating_add(pad), width)
}

#[derive(Clone, Debug)]
pub(crate) struct PermissionOptionRenderRow {
    pub(crate) option_index: usize,
    pub(crate) text: String,
    pub(crate) line: Line<'static>,
    pub(crate) bg: Color,
}

fn wrap_option_label(label: &str, first_budget: usize, cont_budget: usize) -> Vec<String> {
    if first_budget == cont_budget {
        return wrap_display(label, first_budget);
    }
    let first_pass = wrap_display(label, first_budget);
    let Some(first) = first_pass.first().cloned() else {
        return Vec::new();
    };
    if first_pass.len() == 1 {
        return first_pass;
    }
    let rest = label
        .trim_start()
        .strip_prefix(first.as_str())
        .map(str::trim_start)
        .map(str::to_string)
        .unwrap_or_else(|| first_pass[1..].join(" "));
    let mut out = vec![first];
    if !rest.is_empty() {
        out.extend(wrap_display(&rest, cont_budget));
    }
    out
}

fn option_label(choice: PermissionChoice, child: bool, width: usize) -> &'static str {
    if choice.key != 'a' {
        return choice.label;
    }
    let (long, short) = if child {
        ("Allow for agent session", "Allow agent session")
    } else {
        (choice.label, "Allow for session")
    };
    // Session is always the second choice. Keep the key before choosing a longer label.
    if "(○) 2. ".width() + long.width() + " [a]".width() <= width {
        long
    } else {
        short
    }
}

fn permission_option_rows(
    theme: ThemePreference,
    state: &PermissionCardState,
    inner_width: usize,
    selected: Option<usize>,
    hovered: Option<usize>,
    content_unavailable: bool,
) -> Vec<PermissionOptionRenderRow> {
    let colors = theme.colors();
    if inner_width == 0 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let child = state.approval_source().is_some();
    for (index, &choice) in state.choices().iter().enumerate() {
        let blocked = content_unavailable && choice.requires_content();
        let is_selected = !blocked && selected == Some(index);
        let is_hovered = !blocked && hovered == Some(index);
        let row_bg = if is_selected {
            rgb(colors.slash_sel)
        } else if is_hovered {
            rgb(colors.permission_hover)
        } else {
            rgb(colors.permission_bg)
        };
        let mark = if blocked {
            "[-] "
        } else if is_selected {
            "(●) "
        } else {
            "(○) "
        };
        let num = format!("{}. ", index + 1);
        let prefix_cols = UnicodeWidthStr::width(num.as_str()) + UnicodeWidthStr::width(mark);
        let cont_indent = if inner_width > prefix_cols + 3 {
            prefix_cols
        } else {
            2.min(inner_width.saturating_sub(2))
        };
        let first_budget = inner_width.saturating_sub(prefix_cols).max(1);
        let cont_budget = inner_width.saturating_sub(cont_indent).max(1);
        let label = option_label(choice, child, inner_width);
        let show_key = !blocked && prefix_cols + label.width() + " [x]".width() <= inner_width;
        let segments = wrap_option_label(label, first_budget, cont_budget);
        let muted = Style::default().fg(rgb(colors.muted)).bg(row_bg);
        let num_style = if blocked && selected == Some(index) {
            muted.add_modifier(Modifier::UNDERLINED)
        } else if blocked {
            muted
        } else {
            Style::default().fg(rgb(colors.accent_primary)).bg(row_bg)
        };
        let marker_style = if blocked {
            muted
        } else if is_selected {
            Style::default()
                .fg(rgb(colors.fg))
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(rgb(colors.dim)).bg(row_bg)
        };
        let mut label_style = Style::default().fg(rgb(colors.fg)).bg(row_bg);
        if blocked {
            label_style = muted;
        } else if is_selected {
            label_style = label_style.add_modifier(Modifier::BOLD);
        }
        for (seg_idx, segment) in segments.into_iter().enumerate() {
            let budget = if seg_idx == 0 {
                first_budget
            } else {
                cont_budget
            };
            let segment = truncate_width(&segment, budget);
            let first = seg_idx == 0;
            let text = if first {
                format!("{mark}{num}{segment}")
            } else {
                format!("{}{segment}", " ".repeat(cont_indent))
            };
            let mut line = if first {
                Line::from(vec![
                    Span::styled(mark, marker_style),
                    Span::styled(num.clone(), num_style),
                    Span::styled(segment, label_style),
                ])
            } else {
                Line::from(Span::styled(text.clone(), label_style))
            };
            // Only the painted line owns the padding and shortcut.
            let pad = inner_width.saturating_sub(text.width());
            if first && show_key {
                let key_style = if is_selected { label_style } else { muted };
                line.push_span(Span::styled(" ".repeat(pad - 3), label_style));
                line.push_span(Span::styled(format!("[{}]", choice.key), key_style));
            } else {
                line.push_span(Span::styled(" ".repeat(pad), label_style));
            }
            rows.push(PermissionOptionRenderRow {
                option_index: index,
                text,
                line,
                bg: row_bg,
            });
        }
    }
    rows
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PermissionMetrics {
    pub(crate) header_rows: u16,
    pub(crate) body_lines: usize,
    pub(crate) min_body_rows: u16,
}

const PERMISSION_MIN_OPTION_ROWS: u16 = 4;

pub(crate) fn layout_permission_card(
    area: Rect,
    metrics: PermissionMetrics,
    option_row_owners: &[usize],
    body_scroll: usize,
    selected: usize,
    clickable_footer: bool,
) -> CardLayout {
    if area.width == 0 || area.height == 0 {
        let empty = Rect::new(area.x, area.y, area.width, 0);
        return CardLayout {
            outer: area,
            header: empty,
            body: empty,
            footer: empty,
            visible_body: 0..0,
            visible_footer: 0..0,
            row_hits: Vec::new(),
        };
    }

    let total_footer_rows = u16::try_from(option_row_owners.len()).unwrap_or(u16::MAX);
    let PermissionMetrics {
        header_rows,
        body_lines,
        min_body_rows,
    } = metrics;
    // Reclaim the gap first, then horizontal borders, then scroll choices.
    // The old two-line tools keep their minimum option viewport.
    let needed = header_rows.saturating_add(min_body_rows);
    let framed = area.width >= 3
        && area.height >= needed.saturating_add(total_footer_rows).saturating_add(2);
    let edge = u16::from(framed);
    let content = Rect::new(area.x, area.y + edge, area.width, area.height - edge * 2);
    let min_options = if !clickable_footer {
        2
    } else if header_rows == 2 && (min_body_rows <= 1 || area.height < 7) {
        PERMISSION_MIN_OPTION_ROWS
    } else {
        1
    };
    let options_h = total_footer_rows
        .min(content.height)
        .min(content.height.saturating_sub(needed).max(min_options));
    let remaining = content.height - options_h;
    let header_h = header_rows.min(remaining);
    let body_h = body_lines.min(usize::from(remaining - header_h)) as u16;
    let (inner_x, inner_w) = permission_content_origin(area);
    let mut y = content.y;
    let header = Rect::new(inner_x, y, inner_w, header_h);
    y = y.saturating_add(header_h);
    let body = Rect::new(inner_x, y, inner_w, body_h);
    let footer = Rect::new(
        inner_x,
        content.bottom().saturating_sub(options_h),
        inner_w,
        options_h,
    );

    let vis = body_h as usize;
    let max_scroll = body_lines.saturating_sub(vis);
    let scroll = body_scroll.min(max_scroll);
    let end = scroll.saturating_add(vis).min(body_lines);
    let visible_body = scroll..end;

    let total_rows = option_row_owners.len();
    let vis_opts = (options_h as usize).min(total_rows);
    let (sel_start, sel_end) = if total_rows == 0 {
        (0, 0)
    } else {
        let max_owner = *option_row_owners.iter().max().unwrap_or(&0);
        let target_owner = selected.min(max_owner);
        let start = option_row_owners
            .iter()
            .position(|&owner| owner == target_owner)
            .unwrap_or(0);
        let end = option_row_owners
            .iter()
            .rposition(|&owner| owner == target_owner)
            .map(|idx| idx.saturating_add(1))
            .unwrap_or(start);
        (start, end)
    };
    let max_opt_start = total_rows.saturating_sub(vis_opts);
    let option_start = sel_end
        .saturating_sub(vis_opts)
        .min(sel_start)
        .min(max_opt_start);
    let visible_footer = option_start..option_start.saturating_add(vis_opts).min(total_rows);
    let side = u16::from(area.width >= 3);
    let row_hits = if clickable_footer {
        option_row_owners[visible_footer.clone()]
            .iter()
            .enumerate()
            .map(|(row, &owner)| {
                (
                    owner,
                    Rect::new(
                        area.x.saturating_add(side),
                        footer.y.saturating_add(row as u16),
                        area.width.saturating_sub(side * 2),
                        1,
                    ),
                )
            })
            .collect()
    } else {
        Vec::new()
    };

    CardLayout {
        outer: area,
        header,
        body,
        footer,
        visible_body,
        visible_footer,
        row_hits,
    }
}

pub(crate) fn wrap_card_lines(text: &str, inner_width: usize) -> Vec<String> {
    if inner_width == 0 {
        return Vec::new();
    }
    wrap_display(text, inner_width)
}

pub(crate) fn mention_row(
    theme: ThemePreference,
    path: &str,
    match_indices: &[usize],
    selected: bool,
    inner_width: usize,
) -> Line<'static> {
    let colors = theme.colors();
    if inner_width == 0 {
        return Line::default();
    }
    let marker = if selected { "› " } else { "  " };
    let mut spans = Vec::new();
    let mut used = 0usize;
    let marker_shown = truncate_width(marker, inner_width);
    used = used.saturating_add(UnicodeWidthStr::width(marker_shown.as_str()));
    push_styled_span(
        &mut spans,
        marker_shown,
        Style::default().fg(rgb(colors.fg)),
    );
    if used >= inner_width {
        return Line::from(spans);
    }
    for (char_i, ch) in path.chars().enumerate() {
        let mut utf8 = [0u8; 4];
        let grapheme = ch.encode_utf8(&mut utf8);
        let w = UnicodeWidthStr::width(grapheme);
        if used.saturating_add(w) > inner_width {
            break;
        }
        used = used.saturating_add(w);
        let mut style = Style::default().fg(rgb(colors.fg));
        if match_indices.contains(&char_i) {
            style = style
                .fg(rgb(colors.accent_primary))
                .add_modifier(Modifier::BOLD);
        }
        push_styled_span(&mut spans, grapheme.to_string(), style);
    }
    Line::from(spans)
}

fn push_styled_span(spans: &mut Vec<Span<'static>>, text: String, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.style == style {
            last.content.to_mut().push_str(&text);
            return;
        }
    }
    spans.push(Span::styled(text, style));
}

pub(super) const SELECTED_MARKER: &str = "(●) ";

pub(crate) fn selection_row(
    theme: ThemePreference,
    label: &str,
    detail: &str,
    selected: bool,
    inner_width: usize,
    show_detail: bool,
) -> Line<'static> {
    let colors = theme.colors();
    if inner_width == 0 {
        return Line::default();
    }
    let marker = if selected { SELECTED_MARKER } else { "(○) " };
    let marker = truncate_width(marker, inner_width);
    let marker_width = UnicodeWidthStr::width(marker.as_str());
    let label = truncate_width(label, inner_width.saturating_sub(marker_width));
    let mut spans = vec![
        Span::styled(
            marker,
            if selected {
                Style::default()
                    .fg(rgb(colors.fg))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(rgb(colors.dim))
            },
        ),
        Span::styled(
            label.clone(),
            Style::default().fg(rgb(colors.accent_primary)),
        ),
    ];
    if show_detail && !detail.is_empty() {
        let used = marker_width.saturating_add(UnicodeWidthStr::width(label.as_str()));
        let budget = inner_width.saturating_sub(used.saturating_add(1));
        if budget > 0 {
            let detail = truncate_width(detail, budget);
            if !detail.is_empty() {
                spans.push(Span::styled(
                    format!(" {detail}"),
                    Style::default().fg(rgb(colors.dim)),
                ));
            }
        }
    }
    Line::from(spans)
}

pub(crate) fn plain_selection_row(
    theme: ThemePreference,
    label: &str,
    inner_width: usize,
) -> Line<'static> {
    plain_selection_row_with_detail(theme, label, "", inner_width, false)
}

pub(crate) fn plain_selection_row_with_detail(
    theme: ThemePreference,
    label: &str,
    detail: &str,
    inner_width: usize,
    show_detail: bool,
) -> Line<'static> {
    let colors = theme.colors();
    selection_row_with_styles(
        label,
        detail,
        inner_width,
        show_detail,
        Style::default().fg(rgb(colors.accent_primary)),
        Style::default().fg(rgb(colors.dim)),
    )
}

pub(crate) fn selection_row_with_styles(
    label: &str,
    detail: &str,
    inner_width: usize,
    show_detail: bool,
    label_style: Style,
    detail_style: Style,
) -> Line<'static> {
    if inner_width == 0 {
        return Line::default();
    }
    let label = truncate_width(label, inner_width);
    let mut spans = vec![Span::styled(label.clone(), label_style)];
    if show_detail && !detail.is_empty() {
        let budget = inner_width.saturating_sub(UnicodeWidthStr::width(label.as_str()));
        if budget > 1 {
            let detail = truncate_width(detail, budget.saturating_sub(1));
            if !detail.is_empty() {
                spans.push(Span::styled(format!(" {detail}"), detail_style));
            }
        }
    }
    Line::from(spans)
}

pub(crate) fn borderless_card(area: Rect, body_lines: usize, body_scroll: usize) -> CardLayout {
    let visible = body_lines.min(area.height as usize);
    let scroll = body_scroll.min(body_lines.saturating_sub(visible));
    let body = Rect::new(
        area.x,
        area.bottom() - visible as u16,
        area.width,
        visible as u16,
    );
    let empty = Rect::new(area.x, body.bottom(), area.width, 0);
    CardLayout {
        outer: body,
        header: Rect::new(body.x, body.y, body.width, 0),
        body,
        footer: empty,
        visible_body: scroll..scroll + visible,
        visible_footer: 0..0,
        row_hits: (0..visible)
            .map(|row| {
                (
                    scroll + row,
                    Rect::new(body.x, body.y + row as u16, body.width, 1),
                )
            })
            .collect(),
    }
}

pub(crate) fn layout_card(
    area: Rect,
    header_lines: u16,
    body_lines: usize,
    footer_lines: u16,
    body_scroll: usize,
) -> CardLayout {
    layout_card_with_max_body(
        area,
        header_lines,
        body_lines,
        footer_lines,
        body_scroll,
        MAX_BODY_ROWS,
    )
}

pub(crate) fn layout_card_with_max_body(
    area: Rect,
    header_lines: u16,
    body_lines: usize,
    footer_lines: u16,
    body_scroll: usize,
    max_body_rows: usize,
) -> CardLayout {
    if area.width == 0 || area.height == 0 {
        let empty = Rect::new(area.x, area.y, area.width, 0);
        return CardLayout {
            outer: area,
            header: empty,
            body: empty,
            footer: empty,
            visible_body: 0..0,
            visible_footer: 0..0,
            row_hits: Vec::new(),
        };
    }

    // A popup may have only one or two rows without resizing its backdrop.
    // Spend those rows on selectable items, not borders or a name footer.
    if area.height < 3 && body_lines > 0 {
        return borderless_card(area, body_lines, body_scroll);
    }

    let mut top = 1u16;
    let mut bottom = 1u16;
    let mut footer_h = footer_lines;
    let mut header_h = header_lines;
    let mut body_h = (body_lines.min(max_body_rows) as u16).min(area.height);

    let fits = |top: u16, bottom: u16, header_h: u16, body_h: u16, footer_h: u16| {
        top.saturating_add(bottom)
            .saturating_add(header_h)
            .saturating_add(body_h)
            .saturating_add(footer_h)
            <= area.height
    };

    // Keep a selectable row before the footer, including `Model Name`.
    while !fits(top, bottom, header_h, body_h, footer_h) && body_h > 1 {
        body_h -= 1;
    }
    while !fits(top, bottom, header_h, body_h, footer_h) && footer_h > 0 {
        footer_h -= 1;
    }
    while !fits(top, bottom, header_h, body_h, footer_h) && body_h > 0 {
        body_h -= 1;
    }
    while !fits(top, bottom, header_h, body_h, footer_h) && header_h > 0 {
        header_h -= 1;
    }
    if !fits(top, bottom, header_h, body_h, footer_h) && bottom > 0 {
        bottom = 0;
    }
    while !fits(top, bottom, header_h, body_h, footer_h) && footer_h > 1 {
        footer_h -= 1;
    }
    if !fits(top, bottom, header_h, body_h, footer_h) {
        if footer_h > 0 && area.height >= 2 {
            top = 1;
            bottom = 0;
            header_h = 0;
            body_h = 0;
            footer_h = area.height.saturating_sub(1);
        } else if footer_h > 0 {
            top = 0;
            bottom = 0;
            header_h = 0;
            body_h = 0;
            footer_h = area.height;
        } else {
            top = area.height.min(1);
            bottom = 0;
            header_h = 0;
            body_h = area.height.saturating_sub(top);
        }
    }

    let used = top
        .saturating_add(bottom)
        .saturating_add(header_h)
        .saturating_add(body_h)
        .saturating_add(footer_h);
    let mut extra = area.height.saturating_sub(used);
    let max_body = (body_lines.min(max_body_rows) as u16).min(area.height);
    let grow_body = max_body.saturating_sub(body_h).min(extra);
    body_h = body_h.saturating_add(grow_body);
    extra = extra.saturating_sub(grow_body);
    let grow_header = header_lines.saturating_sub(header_h).min(extra);
    header_h = header_h.saturating_add(grow_header);

    let inner_x = if area.width >= 2 {
        area.x.saturating_add(1)
    } else {
        area.x
    };
    let inner_w = area
        .width
        .saturating_sub(if area.width >= 2 { 2 } else { 0 });
    let mut y = area.y.saturating_add(top);
    let header = Rect::new(inner_x, y, inner_w, header_h);
    y = y.saturating_add(header_h);
    let body = Rect::new(inner_x, y, inner_w, body_h);
    let footer_y = area
        .y
        .saturating_add(area.height.saturating_sub(bottom).saturating_sub(footer_h));
    let footer = Rect::new(inner_x, footer_y, inner_w, footer_h);

    let vis = body_h as usize;
    let max_scroll = body_lines.saturating_sub(vis);
    let scroll = body_scroll.min(max_scroll);
    let end = scroll.saturating_add(vis).min(body_lines);
    let visible_body = scroll..end;
    let row_hits = visible_body
        .clone()
        .enumerate()
        .map(|(row, idx)| {
            (
                idx,
                Rect::new(body.x, body.y.saturating_add(row as u16), body.width, 1),
            )
        })
        .collect();

    CardLayout {
        outer: area,
        header,
        body,
        footer,
        visible_body,
        visible_footer: 0..0,
        row_hits,
    }
}

fn preferred_card_height(req: &LayoutRequest) -> u16 {
    if req.permission {
        let foot = req.permission_footer_lines.max(1);
        let body = u16::try_from(req.permission_metrics.body_lines).unwrap_or(u16::MAX);
        let gap = u16::from(body > 0);
        req.permission_metrics
            .header_rows
            .saturating_add(2)
            .saturating_add(body)
            .saturating_add(gap)
            .saturating_add(foot)
    } else if req.slash_rows > 0 {
        let cap = if req.question {
            MAX_QUESTION_BODY_ROWS
        } else {
            MAX_BODY_ROWS
        };
        2u16.saturating_add(req.card_header_rows)
            .saturating_add(req.slash_rows.min(cap) as u16)
            .saturating_add(req.card_footer_rows)
    } else {
        0
    }
}

fn useful_card_height(req: &LayoutRequest) -> u16 {
    if req.permission {
        let foot = req
            .permission_footer_lines
            .clamp(1, PERMISSION_MIN_OPTION_ROWS);
        let body = req
            .permission_metrics
            .min_body_rows
            .max(u16::from(req.permission_metrics.body_lines > 0));
        let header: u16 = if req.reserve_permission_body {
            req.permission_metrics.header_rows
        } else {
            0
        };
        header.saturating_add(body).saturating_add(foot)
    } else if req.slash_rows > 0 {
        3
    } else {
        0
    }
}

fn rail_split_width(mode: LayoutMode, inner_w: u16, rail_cols: u16) -> u16 {
    // Tiny modes stay full width. A left stack under 44 columns is not split.
    if mode != LayoutMode::Normal || rail_cols == 0 {
        return 0;
    }
    if inner_w.saturating_sub(rail_cols) < 44 {
        return 0;
    }
    rail_cols
}

fn stack_screen(
    mode: LayoutMode,
    width: u16,
    height: u16,
    mut parts: [u16; 11],
    rail_cols: u16,
) -> ScreenLayout {
    // Tall screens keep a one-row top inset. The footer occupies the last row.
    let top = if mode == LayoutMode::Normal {
        outer_vpad(height)
    } else {
        0
    };
    let pack_h = height.saturating_sub(top);
    let mut total = parts
        .iter()
        .fold(0u16, |acc, part| acc.saturating_add(*part));
    if total > pack_h {
        let mut extra = total.saturating_sub(pack_h);
        for part in parts.iter_mut().rev() {
            let cut = (*part).min(extra);
            *part = part.saturating_sub(cut);
            extra = extra.saturating_sub(cut);
            if extra == 0 {
                break;
            }
        }
    }
    total = parts
        .iter()
        .fold(0u16, |acc, part| acc.saturating_add(*part));
    if total > pack_h {
        parts = [0; 11];
    }
    let pad = outer_hpad(width);
    let inner_w = width.saturating_sub(pad.saturating_mul(2));
    let x = if inner_w == 0 { 0 } else { pad };
    let rail_w = rail_split_width(mode, inner_w, rail_cols);
    let stack_w = inner_w.saturating_sub(rail_w);
    let mut y = top;
    let mut rects = [Rect::default(); 11];
    for (i, part) in parts.into_iter().enumerate() {
        let h = part.min(height.saturating_sub(y));
        // Band 10 is the footer. It keeps the full inner width under both columns.
        let band_w = if i == 10 { inner_w } else { stack_w };
        rects[i] = Rect::new(x, y, band_w, h);
        y = y.saturating_add(h);
    }
    let rail_top = rects[1].y;
    let input_bottom = rects[9].y.saturating_add(rects[9].height);
    let rail = if rail_w == 0 {
        Rect::default()
    } else {
        Rect::new(
            x.saturating_add(stack_w),
            rail_top,
            rail_w,
            input_bottom.saturating_sub(rail_top),
        )
    };
    ScreenLayout {
        mode,
        header: rects[0],
        transcript: rects[1],
        card: rects[2],
        confirmation: rects[3],
        cue: rects[4],
        toast: rects[5],
        status: rects[6],
        todo_list: rects[7],
        queue_list: rects[8],
        input: rects[9],
        footer: rects[10],
        rail,
    }
}

fn readable_transcript_rows(height: u16) -> u16 {
    match height {
        24.. => 6,
        16.. => 4,
        _ => 2,
    }
}

fn compact_request(mut req: LayoutRequest) -> LayoutRequest {
    if req.permission || req.slash_rows > 0 || req.height < 10 {
        return req;
    }
    let transcript = readable_transcript_rows(req.height);
    let packed = req.height.saturating_sub(outer_vpad(req.height));
    // Header, footer, header gap, input borders, and a readable transcript.
    let fixed = 5 + transcript + u16::from(req.status) + req.toast_rows.min(1) + u16::from(req.cue);
    let budget = packed.saturating_sub(fixed);
    let mut input = req.input_content_rows.clamp(1, 6);
    let fits = |todo: u16, queue: u16, input: u16| {
        todo.saturating_add(queue).saturating_add(input) <= budget
    };
    if !fits(req.todo_list_rows, req.queue_list_rows, input) {
        req.todo_list_rows = req.todo_list_rows.min(3);
    }
    if !fits(req.todo_list_rows, req.queue_list_rows, input) {
        req.queue_list_rows = req
            .queue_list_rows
            .min(if req.queue_focused { 3 } else { 1 });
    }
    if !fits(req.todo_list_rows, req.queue_list_rows, input) {
        req.todo_list_rows = req.todo_list_rows.min(1);
    }
    while input > 1 && !fits(req.todo_list_rows, req.queue_list_rows, input) {
        input -= 1;
    }
    if !fits(req.todo_list_rows, req.queue_list_rows, input) {
        req.todo_list_rows = 0;
    }
    if !fits(req.todo_list_rows, req.queue_list_rows, input) {
        req.queue_list_rows = req.queue_list_rows.min(1);
    }
    req.input_content_rows = input;
    req
}

fn allocate_stacked_screen(req: LayoutRequest) -> ScreenLayout {
    allocate_stacked_screen_inner(compact_request(req))
}

fn allocate_stacked_screen_inner(req: LayoutRequest) -> ScreenLayout {
    let h = req.height;
    let w = req.width;
    if h == 0 {
        return stack_screen(LayoutMode::Normal, w, h, [0; 11], req.rail_cols);
    }

    let has_perm = req.permission;
    let has_slash = !has_perm && req.slash_rows > 0;
    let preferred_card = preferred_card_height(&req);
    let useful_card = useful_card_height(&req);
    let pack_h = h.saturating_sub(outer_vpad(h)).max(1);

    let mut header = 1u16;
    let mut footer = 1u16;
    let mut status = u16::from(req.status);
    let mut toast = req.toast_rows.min(1);
    let mut cue = u16::from(req.cue && !has_perm && !has_slash);
    let mut confirmation = if req.confirmation { 2u16 } else { 0 }.min(pack_h);
    let desired_input = req.input_content_rows.clamp(1, 6).saturating_add(2);
    let mut input = desired_input;
    let mut card = preferred_card;
    let mut todo_list = req.todo_list_rows;
    let mut queue_list = req.queue_list_rows;

    let chrome = |header: u16,
                  card: u16,
                  confirmation: u16,
                  cue: u16,
                  toast: u16,
                  status: u16,
                  todo_list: u16,
                  queue_list: u16,
                  input: u16,
                  footer: u16| {
        header
            .saturating_add(card)
            .saturating_add(confirmation)
            .saturating_add(cue)
            .saturating_add(toast)
            .saturating_add(status)
            .saturating_add(todo_list)
            .saturating_add(queue_list)
            .saturating_add(input)
            .saturating_add(footer)
    };
    let refresh = |header: u16,
                   card: u16,
                   confirmation: u16,
                   cue: u16,
                   toast: u16,
                   status: u16,
                   todo_list: u16,
                   queue_list: u16,
                   input: u16,
                   footer: u16| {
        chrome(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        )
        .saturating_add(1)
            <= pack_h
    };
    let mut fits_with_trans = refresh(
        header,
        card,
        confirmation,
        cue,
        toast,
        status,
        todo_list,
        queue_list,
        input,
        footer,
    );

    if !fits_with_trans && !req.toast_urgent {
        toast = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        cue = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    while !fits_with_trans && card > useful_card {
        card -= 1;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    while !fits_with_trans && todo_list > 0 {
        todo_list -= 1;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    while !fits_with_trans && queue_list > 0 {
        queue_list -= 1;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    while !fits_with_trans && input > 3 {
        input -= 1;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        status = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        header = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }
    if !fits_with_trans {
        footer = 0;
        fits_with_trans = refresh(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        );
    }

    if !fits_with_trans && has_perm {
        let card_h = h.saturating_sub(confirmation);
        return stack_screen(
            LayoutMode::PermissionTiny,
            w,
            h,
            [0, 0, card_h, confirmation, 0, 0, 0, 0, 0, 0, 0],
            req.rail_cols,
        );
    }

    if !fits_with_trans && has_slash {
        input = 3.min(h);
        let remain = h.saturating_sub(input);
        if remain < 3 {
            confirmation = 0;
        }
        let mut card_h = h.saturating_sub(input).saturating_sub(confirmation);
        if card_h == 0 && h >= 1 {
            card_h = 1.min(h);
            input = h.saturating_sub(card_h).saturating_sub(confirmation);
        }
        return stack_screen(
            LayoutMode::SlashTiny,
            w,
            h,
            [0, 0, card_h, confirmation, 0, 0, 0, 0, 0, input, 0],
            req.rail_cols,
        );
    }

    if !fits_with_trans
        && chrome(
            header,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        ) > pack_h
    {
        confirmation = confirmation.min(h.saturating_sub(input.min(h)));
        input = input.min(h);
        card = card.min(h.saturating_sub(input).saturating_sub(confirmation));
        header = 0;
        footer = 0;
        status = 0;
        toast = 0;
        cue = 0;
    }

    let mut extra = pack_h.saturating_sub(chrome(
        header,
        card,
        confirmation,
        cue,
        toast,
        status,
        todo_list,
        queue_list,
        input,
        footer,
    ));
    let mut trans = 0u16;
    if extra > 0 {
        trans = 1;
        extra -= 1;
    }
    if extra > 0 && card > 0 {
        let grow = extra.min(preferred_card.saturating_sub(card));
        card = card.saturating_add(grow);
        extra = extra.saturating_sub(grow);
    }
    if extra > 0 && input < desired_input {
        let grow = extra.min(desired_input.saturating_sub(input));
        input = input.saturating_add(grow);
        extra = extra.saturating_sub(grow);
    }
    trans = trans.saturating_add(extra);
    // Never shrink the composer, queue, status or a readable transcript for
    // additional error text. The cue pass uses the same budget.
    if toast > 0 && req.toast_urgent && h >= 10 {
        let spare = trans.saturating_sub(readable_transcript_rows(h));
        let grow = req.toast_rows.saturating_sub(toast).min(spare);
        toast += grow;
        trans -= grow;
    }

    fold_header_into_status_row(stack_screen(
        LayoutMode::Normal,
        w,
        h,
        [
            header,
            trans,
            card,
            confirmation,
            cue,
            toast,
            status,
            todo_list,
            queue_list,
            input,
            footer,
        ],
        req.rail_cols,
    ))
}

fn fold_header_into_status_row(mut screen: ScreenLayout) -> ScreenLayout {
    if screen.mode != LayoutMode::Normal || screen.header.height == 0 {
        return screen;
    }
    if screen.transcript.y != screen.header.bottom() {
        return screen;
    }
    let lift = screen.header.height;
    let header_bottom = screen.header.bottom();
    for band in [
        &mut screen.transcript,
        &mut screen.card,
        &mut screen.confirmation,
        &mut screen.cue,
        &mut screen.toast,
        &mut screen.status,
        &mut screen.todo_list,
        &mut screen.queue_list,
        &mut screen.input,
        &mut screen.footer,
        &mut screen.rail,
    ] {
        if band.y >= header_bottom {
            band.y = band.y.saturating_sub(lift);
        }
    }
    screen.header.height = 0;
    screen.footer.height = screen.footer.height.saturating_add(lift);
    screen
}

fn restack_overlay_fallback_as_tiny(req: &LayoutRequest, stacked: ScreenLayout) -> ScreenLayout {
    let mode = if req.permission {
        LayoutMode::PermissionTiny
    } else {
        LayoutMode::SlashTiny
    };
    let extra = outer_vpad(req.height);
    let mut parts = [
        stacked.header.height,
        stacked.transcript.height,
        stacked.card.height,
        stacked.confirmation.height,
        stacked.cue.height,
        stacked.toast.height,
        stacked.status.height,
        stacked.todo_list.height,
        stacked.queue_list.height,
        stacked.input.height,
        stacked.footer.height,
    ];
    if extra > 0 {
        if parts[2] > 0 {
            parts[2] = parts[2].saturating_add(extra);
        } else if parts[1] > 0 {
            parts[1] = parts[1].saturating_add(extra);
        } else {
            parts[2] = extra;
        }
    }
    stack_screen(mode, req.width, req.height, parts, req.rail_cols)
}

// Room for a pinned question and gap, the tool heading and separator,
// and the deleted and inserted lines of a one-line replacement.
pub(super) const EDIT_PREVIEW_ROWS: u16 = 6;

/// Share the space above the action footer between the diff and the card.
/// Keep all options, both borders and at least one reviewable body row.
pub(super) fn edit_preview_rows(req: &LayoutRequest, available: u16) -> Option<u16> {
    let min_card =
        (req.permission_metrics.header_rows + 2 + 1).saturating_add(req.permission_footer_lines);
    let preview = available.checked_sub(min_card)?.min(EDIT_PREVIEW_ROWS);
    (preview >= 4).then_some(preview)
}

/// An empty composer can yield to the diff during review.
pub(super) fn compact_edit_review(req: &LayoutRequest) -> Option<ScreenLayout> {
    let available = req.height.checked_sub(1)?;
    let preview = edit_preview_rows(req, available)?;
    Some(stack_screen(
        LayoutMode::PermissionTiny,
        req.width,
        req.height,
        [0, preview, available - preview, 0, 0, 0, 0, 0, 0, 0, 1],
        0,
    ))
}

pub(crate) fn allocate_screen(req: LayoutRequest) -> ScreenLayout {
    let has_card = req.permission || req.slash_rows > 0;
    if !has_card {
        return allocate_stacked_screen(req);
    }

    if !req.permission {
        // Measure the backdrop exactly as if the popup were closed. In
        // particular, retain compacted panels and the scrollback cue row.
        let mut base_req = req.clone();
        base_req.slash_rows = 0;
        let mut base = allocate_stacked_screen(base_req);
        let available = if base.transcript.height > 0 {
            base.transcript
        } else {
            // At extreme sizes even a single selectable row overlays the
            // backdrop rather than resizing the input or transcript.
            Rect::new(base.input.x, 0, base.input.width, req.height.min(1))
        };
        let reserve = u16::from(req.completion && available.height > 1);
        let height = preferred_card_height(&req).min(available.height.saturating_sub(reserve));
        base.card = Rect::new(
            available.x,
            available.bottom().saturating_sub(height),
            available.width,
            height,
        );
        return base;
    }

    let mut fallback = allocate_stacked_screen(req.clone());
    let mut base_req = req.clone();
    base_req.permission = false;
    base_req.permission_metrics = PermissionMetrics::default();
    base_req.slash_rows = 0;
    // Keep the composer's existing size when measuring space for an overlay.
    let mut base = allocate_stacked_screen_inner(base_req);
    let useful = useful_card_height(&req);
    if base.transcript.height < useful {
        if fallback.mode == LayoutMode::Normal {
            fallback = restack_overlay_fallback_as_tiny(&req, fallback);
        }
        return fallback;
    }

    let height = preferred_card_height(&req).min(base.transcript.height);
    base.card = Rect::new(
        base.transcript.x,
        base.transcript.bottom().saturating_sub(height),
        base.transcript.width,
        height,
    );
    base
}

pub(super) struct CardPresentation {
    pub(super) layout: Option<CardLayout>,
    pub(super) title: String,
    pub(super) header_lines: Vec<String>,
    pub(super) body_lines: Vec<Line<'static>>,
    pub(super) footer_lines: Vec<Line<'static>>,
    pub(super) permission_footer_rows: Vec<PermissionOptionRenderRow>,
    pub(super) selected: Option<usize>,
    pub(super) is_permission: bool,
    pub(super) rename_cursor_col: Option<u16>,
    pub(super) body_cursor_pos: Option<(u16, u16)>,
    pub(super) search_query: Option<String>,
    pub(super) scrollbar: Option<(usize, usize)>,
}

pub(super) fn render_card(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    layout: &CardLayout,
    card: &CardPresentation,
) {
    let title = &card.title;
    let colors = theme.colors();
    if layout.outer.width == 0 || layout.outer.height == 0 {
        return;
    }

    clear_overlay_area(frame.buffer_mut(), layout.outer);

    let first_inner_y = if layout.header.height > 0 {
        layout.header.y
    } else if layout.body.height > 0 {
        layout.body.y
    } else {
        layout.footer.y
    };
    let has_top = first_inner_y > layout.outer.y;
    let last_end = layout
        .footer
        .y
        .saturating_add(layout.footer.height)
        .max(layout.body.y.saturating_add(layout.body.height))
        .max(layout.header.y.saturating_add(layout.header.height));
    let has_bottom = last_end < layout.outer.y.saturating_add(layout.outer.height);

    let mut borders = Borders::NONE;
    if has_top || has_bottom {
        borders |= Borders::LEFT | Borders::RIGHT;
    }
    if has_top {
        borders |= Borders::TOP;
    }
    if has_bottom {
        borders |= Borders::BOTTOM;
    }

    let mut block = Block::default()
        .style(
            Style::default()
                .fg(rgb(colors.fg))
                .bg(rgb(colors.background)),
        )
        .borders(borders)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(colors.border_focus)));
    if has_top && !title.is_empty() {
        block = block.title(Span::styled(
            format!(" {title} "),
            Style::default().fg(rgb(colors.fg)),
        ));
    }
    frame.render_widget(block, layout.outer);

    let paint_plain = |frame: &mut Frame<'_>, lines: &[String], area: Rect, start: usize| {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let width = area.width as usize;
        let rows: Vec<Line> = (0..area.height as usize)
            .map(|row| {
                let idx = start.saturating_add(row);
                let text = lines
                    .get(idx)
                    .map(|line| truncate_width(line, width))
                    .unwrap_or_default();
                Line::from(Span::styled(text, Style::default().fg(rgb(colors.fg))))
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), area);
    };

    let paint_body = |frame: &mut Frame<'_>,
                      lines: &[Line<'static>],
                      area: Rect,
                      start: usize,
                      selected: Option<usize>| {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let width = area.width as usize;
        let rows: Vec<Line> = (0..area.height as usize)
            .map(|row| {
                let idx = start.saturating_add(row);
                let mut line = lines.get(idx).cloned().unwrap_or_default();
                if selected == Some(idx) {
                    let used = line.width();
                    if used < width {
                        line.push_span(Span::raw(" ".repeat(width - used)));
                    }
                    line = line.patch_style(Style::default().bg(rgb(colors.slash_sel)));
                }
                line
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), area);
    };

    paint_plain(frame, &card.header_lines, layout.header, 0);
    paint_body(
        frame,
        &card.body_lines,
        layout.body,
        layout.visible_body.start,
        card.selected,
    );
    paint_footer(frame, &card.footer_lines, layout.footer);
}

fn paint_footer(frame: &mut Frame<'_>, lines: &[Line<'static>], area: Rect) {
    if area.height == 0 || area.width == 0 || lines.is_empty() {
        return;
    }
    let count = area.height as usize;
    let start = lines.len().saturating_sub(count);
    let rows: Vec<Line> = (0..count)
        .map(|row| {
            lines
                .get(start.saturating_add(row))
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), area);
}

pub(crate) fn render_permission_card(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    layout: &CardLayout,
    header_lines: &[String],
    body_lines: &[Line<'static>],
    footer_rows: &[PermissionOptionRenderRow],
    title: &str,
) {
    let colors = theme.colors();
    if layout.outer.width == 0 || layout.outer.height == 0 {
        return;
    }

    clear_overlay_area(frame.buffer_mut(), layout.outer);
    let mut borders = Borders::NONE;
    if layout.outer.width >= 3 {
        borders |= Borders::LEFT | Borders::RIGHT;
        if layout.header.y > layout.outer.y {
            borders |= Borders::TOP;
        }
        if layout.footer.bottom() < layout.outer.bottom() {
            borders |= Borders::BOTTOM;
        }
    }
    frame.render_widget(
        Block::default()
            .style(
                Style::default()
                    .fg(rgb(colors.fg))
                    .bg(rgb(colors.permission_bg)),
            )
            .borders(borders)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(rgb(colors.border_focus))),
        layout.outer,
    );

    if layout.header.height > 0 && layout.header.width > 0 {
        let mut rows = Vec::with_capacity(layout.header.height as usize);
        if layout.header.height >= 1 {
            rows.push(Line::from(Span::styled(
                truncate_width(title, layout.header.width as usize),
                Style::default()
                    .fg(rgb(colors.fg))
                    .bg(rgb(colors.permission_bg))
                    .add_modifier(Modifier::BOLD),
            )));
        }
        if layout.header.height >= 2 {
            let tool = header_lines.first().cloned().unwrap_or_default();
            rows.push(Line::from(Span::styled(
                truncate_width(&tool, layout.header.width as usize),
                Style::default()
                    .fg(rgb(colors.accent_primary))
                    .bg(rgb(colors.permission_bg)),
            )));
        }
        while rows.len() < layout.header.height as usize {
            rows.push(Line::default());
        }
        frame.render_widget(Paragraph::new(rows), layout.header);
    }

    if layout.body.height > 0 && layout.body.width > 0 {
        let start = layout.visible_body.start;
        let width = layout.body.width as usize;
        let rows: Vec<Line> = (0..layout.body.height as usize)
            .map(|row| {
                let mut line = body_lines
                    .get(start.saturating_add(row))
                    .cloned()
                    .unwrap_or_default();
                line = line.patch_style(Style::default().bg(rgb(colors.permission_bg)));
                let used = line.width();
                if used < width {
                    line.push_span(Span::styled(
                        " ".repeat(width - used),
                        Style::default().bg(rgb(colors.permission_bg)),
                    ));
                }
                line
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), layout.body);
    }

    if layout.footer.height > 0 && layout.footer.width > 0 {
        let start = layout.visible_footer.start;
        let visible_count = layout
            .visible_footer
            .len()
            .min(layout.footer.height as usize);
        let mut rows = Vec::with_capacity(visible_count);
        let mut row_bgs = Vec::with_capacity(visible_count);
        for row in 0..visible_count {
            if let Some(entry) = footer_rows.get(start.saturating_add(row)) {
                rows.push(entry.line.clone());
                row_bgs.push(entry.bg);
            }
        }
        frame.render_widget(Paragraph::new(rows), layout.footer);
        let buf = frame.buffer_mut();
        for (idx, row_bg) in row_bgs.into_iter().enumerate() {
            let y = layout.footer.y.saturating_add(idx as u16);
            let side = u16::from(layout.outer.width >= 3);
            for x in layout.outer.x.saturating_add(side)..layout.outer.right().saturating_sub(side)
            {
                if x >= layout.footer.x && x < layout.footer.right() {
                    continue;
                }
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_style(Style::default().bg(row_bg));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(w: u16, h: u16) -> Rect {
        Rect::new(0, 0, w, h)
    }

    fn req(width: u16, height: u16) -> LayoutRequest {
        LayoutRequest {
            width,
            height,
            permission: false,
            permission_metrics: test_metrics(0),
            permission_footer_lines: 1,
            reserve_permission_body: false,
            question: false,
            slash_rows: 0,
            completion: false,
            card_header_rows: 0,
            card_footer_rows: 0,
            confirmation: false,
            cue: false,
            toast_rows: 0,
            toast_urgent: false,
            status: false,
            queue_list_rows: 0,
            queue_focused: false,
            todo_list_rows: 0,
            input_content_rows: 1,
            rail_cols: 0,
        }
    }

    fn assert_inset(screen: &ScreenLayout, pad: u16, term_width: u16) {
        let inner = term_width.saturating_sub(pad.saturating_mul(2));
        for (name, rect) in [
            ("header", screen.header),
            ("transcript", screen.transcript),
            ("input", screen.input),
            ("footer", screen.footer),
            ("queue_list", screen.queue_list),
            ("todo_list", screen.todo_list),
        ] {
            if rect.height == 0 {
                continue;
            }
            assert_eq!(rect.x, pad, "{name} x");
            assert_eq!(rect.width, inner, "{name} width");
        }
    }

    #[test]
    fn outer_hpad_uses_two_cols_on_wide_terminals() {
        assert_eq!(outer_hpad(80), 2);
        assert_eq!(outer_hpad(40), 2);
        assert_eq!(outer_hpad(39), 1);
        assert_eq!(outer_hpad(20), 1);
        assert_eq!(outer_hpad(8), 1);
        assert_eq!(outer_hpad(7), 0);
        assert_eq!(outer_hpad(1), 0);
    }

    #[test]
    fn outer_vpad_uses_one_row_when_tall_enough() {
        assert_eq!(outer_vpad(24), 1);
        assert_eq!(outer_vpad(16), 1);
        assert_eq!(outer_vpad(15), 0);
        assert_eq!(outer_vpad(10), 0);
        assert_eq!(outer_vpad(6), 0);
    }

    fn next_band_y(screen: &ScreenLayout) -> u16 {
        for band in [
            screen.status,
            screen.todo_list,
            screen.queue_list,
            screen.input,
            screen.footer,
        ] {
            if band.height > 0 {
                return band.y;
            }
        }
        panic!("no band after the transcript: {screen:?}");
    }

    #[test]
    fn allocate_screen_folds_the_header_into_a_second_footer_row() {
        let wide = allocate_screen(req(80, 24));
        assert_eq!(wide.header.height, 0);
        assert_eq!(wide.footer.height, 2);
        assert_eq!(wide.transcript.y, 1);
        assert_eq!(wide.footer.bottom(), 24);
        assert_eq!(next_band_y(&wide), wide.transcript.bottom());

        let short = allocate_screen(req(20, 12));
        assert_eq!(short.header.height, 0);
        assert_eq!(short.footer.height, 2);
        assert_eq!(next_band_y(&short), short.transcript.bottom());
    }

    #[test]
    fn allocate_screen_keeps_only_the_action_row_when_the_header_would_drop() {
        let screen = allocate_screen(req(20, 5));
        assert_eq!(screen.mode, LayoutMode::Normal);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.footer.height, 1);
        assert_eq!(screen.transcript.height, 1);
        assert_eq!(screen.input.height, 3);
    }

    #[test]
    fn tiny_permission_hides_footer_while_completions_preserve_it() {
        let mut perm = req(20, 6);
        perm.permission = true;
        perm.permission_metrics = test_metrics(8);
        perm.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.footer.height, 0);

        let mut slash = req(20, 6);
        slash.slash_rows = 8;
        let screen = allocate_screen(slash);
        assert_eq!(screen.mode, LayoutMode::Normal);
        assert_eq!(screen.transcript, allocate_screen(req(20, 6)).transcript);
        assert_eq!(screen.footer, allocate_screen(req(20, 6)).footer);
    }

    #[test]
    fn allocate_screen_adds_vertical_pad_when_tall() {
        let wide = allocate_screen(req(80, 24));
        assert_eq!(wide.transcript.y, 1);
        assert_eq!(wide.footer.bottom(), 24);
        let above_input = if wide.status.height > 0 {
            wide.status.bottom()
        } else {
            wide.transcript.bottom()
        };
        assert_eq!(
            wide.input.y, above_input,
            "status sits directly on the input top border, not separated by a blank row"
        );
        let short = allocate_screen(req(20, 6));
        let first = [short.transcript, short.input, short.footer]
            .into_iter()
            .find(|part| part.height > 0)
            .expect("short screen has a content band");
        assert_eq!(first.y, 0);
    }

    #[test]
    fn allocate_screen_keeps_status_flush_with_input_when_status_shown() {
        let mut r = req(80, 24);
        r.status = true;
        let screen = allocate_screen(r);
        assert_eq!(screen.status.height, 1);
        assert_eq!(
            screen.input.y,
            screen.status.bottom(),
            "Thinking/status must sit against ╭, not a spacer row"
        );
    }

    #[test]
    fn allocate_screen_places_todo_list_between_status_and_queue() {
        let mut r = req(80, 24);
        r.status = true;
        r.todo_list_rows = 2;
        r.queue_list_rows = 3;
        let screen = allocate_screen(r);
        assert_eq!(screen.todo_list.height, 2);
        assert_eq!(screen.todo_list.y, screen.status.bottom());
        assert_eq!(screen.queue_list.y, screen.todo_list.bottom());
        assert_eq!(screen.input.y, screen.queue_list.bottom());
    }

    #[test]
    fn allocate_screen_compacts_cards_to_keep_transcript_readable() {
        let mut r = req(80, 10);
        r.status = true;
        r.todo_list_rows = 4;
        r.queue_list_rows = 3;
        r.input_content_rows = 1;
        let screen = allocate_screen(r);
        assert_eq!(screen.todo_list.height, 0);
        assert_eq!(screen.queue_list.height, 1);
        assert!(screen.transcript.height >= 2);
    }

    #[test]
    fn allocate_screen_places_queue_list_between_status_and_input() {
        let mut r = req(80, 24);
        r.status = true;
        r.queue_list_rows = 3;
        let screen = allocate_screen(r);
        assert_eq!(screen.status.height, 1);
        assert_eq!(screen.queue_list.height, 3);
        assert_eq!(screen.queue_list.y, screen.status.bottom());
        assert_eq!(screen.input.y, screen.queue_list.bottom());
    }

    #[test]
    fn allocate_screen_status_stays_flush_when_queue_list_hidden() {
        let mut r = req(80, 24);
        r.status = true;
        r.queue_list_rows = 0;
        let screen = allocate_screen(r);
        assert_eq!(screen.queue_list.height, 0);
        assert_eq!(screen.input.y, screen.status.bottom());
    }

    #[test]
    fn allocate_screen_shrinks_queue_list_before_composer() {
        let mut r = req(80, 16);
        r.status = true;
        r.queue_list_rows = 10;
        r.input_content_rows = 4;
        let screen = allocate_screen(r);
        assert!(
            screen.input.height >= 3,
            "composer must keep at least 3 rows, got {}",
            screen.input.height
        );
        assert!(
            screen.queue_list.height < 10,
            "queue list must shrink before the composer; height {}",
            screen.queue_list.height
        );
    }

    #[test]
    fn allocate_screen_insets_wide_and_narrow_stacks() {
        let wide = allocate_screen(req(80, 24));
        assert_inset(&wide, 2, 80);
        let narrow = allocate_screen(req(20, 6));
        assert_inset(&narrow, 1, 20);
        let tiny = allocate_screen(req(1, 1));
        assert_eq!(tiny.header.x, 0);
        if tiny.header.height > 0 {
            assert_eq!(tiny.header.width, 1);
        }
    }

    fn left_stack_bands(screen: &ScreenLayout) -> [(&'static str, Rect); 9] {
        [
            ("transcript", screen.transcript),
            ("card", screen.card),
            ("confirmation", screen.confirmation),
            ("cue", screen.cue),
            ("toast", screen.toast),
            ("status", screen.status),
            ("todo_list", screen.todo_list),
            ("queue_list", screen.queue_list),
            ("input", screen.input),
        ]
    }

    #[test]
    fn allocate_screen_opens_a_30_col_rail_at_80() {
        let mut open = req(80, 24);
        open.rail_cols = 30;
        let screen = allocate_screen(open);
        let pad = outer_hpad(80);
        assert_eq!(pad, 2);
        assert_eq!(outer_vpad(24), 1);
        assert_eq!(
            screen.transcript.y, 1,
            "rail starts under the one-row blank"
        );
        for (name, rect) in left_stack_bands(&screen) {
            assert_eq!(rect.x, pad, "{name} keeps the single outer pad");
            assert_eq!(rect.width, 46, "{name} uses the left stack");
        }
        assert_eq!(screen.rail.x, screen.transcript.right());
        assert_eq!(screen.rail.width, 30);
        assert_eq!(screen.rail.y, screen.transcript.y);
        assert_eq!(screen.rail.bottom(), screen.input.bottom());
        assert!(screen.footer.height > 0);
        assert_eq!(screen.rail.bottom(), screen.footer.y);

        let closed = allocate_screen(req(80, 24));
        assert_eq!(closed.rail.width, 0);
        assert_eq!(closed.rail.height, 0);
        assert_eq!(closed.transcript.width, 76);
    }

    #[test]
    fn allocate_screen_keeps_the_footer_on_the_full_inner_width() {
        let mut open = req(80, 24);
        open.rail_cols = 30;
        let screen = allocate_screen(open);
        assert_eq!(screen.footer.x, outer_hpad(80));
        assert_eq!(screen.footer.width, 76);
        assert_eq!(screen.footer.right(), screen.rail.right());
        assert!(screen.transcript.width < screen.footer.width);
        assert_eq!(
            screen.footer.height,
            allocate_screen(req(80, 24)).footer.height
        );
    }

    #[test]
    fn allocate_screen_hides_the_rail_when_the_left_stack_would_be_under_44() {
        for width in 1..=77 {
            let mut squeezed = req(width, 24);
            squeezed.rail_cols = 30;
            let screen = allocate_screen(squeezed);
            assert_eq!(screen.rail.width, 0, "width {width}");
            assert_eq!(screen.rail.height, 0, "width {width}");
            let plain = allocate_screen(req(width, 24));
            assert_eq!(screen.transcript, plain.transcript, "width {width}");
            assert_eq!(screen.input, plain.input, "width {width}");
            assert_eq!(screen.footer, plain.footer, "width {width}");
            assert_eq!(screen.card, plain.card, "width {width}");
        }

        let mut fits = req(78, 24);
        fits.rail_cols = 30;
        let screen = allocate_screen(fits);
        let pad = outer_hpad(78);
        let inner = 78u16.saturating_sub(pad.saturating_mul(2));
        assert_eq!(pad, 2);
        assert_eq!(inner, 74);
        assert_eq!(screen.transcript.x, pad);
        assert_eq!(screen.transcript.width, 44);
        assert_eq!(screen.input.width, 44);
        assert_eq!(screen.footer.x, pad);
        assert_eq!(screen.footer.width, inner);
        assert_eq!(screen.rail.x, screen.transcript.right());
        assert_eq!(screen.rail.width, 30);
        assert!(screen.rail.height > 0);
        assert_eq!(screen.rail.y, screen.transcript.y);
        assert_eq!(screen.rail.bottom(), screen.input.bottom());
        assert_eq!(screen.rail.bottom(), screen.footer.y);
    }

    #[test]
    fn allocate_screen_rail_is_outside_heights_sum() {
        let mut open = req(80, 24);
        open.rail_cols = 30;
        let screen = allocate_screen(open);
        let plain = allocate_screen(req(80, 24));
        assert!(screen.rail.height > 0);
        assert_eq!(screen.heights_sum(), plain.heights_sum());
        assert_eq!(screen.transcript.height, plain.transcript.height);
        assert_eq!(screen.input.height, plain.input.height);
        assert_eq!(screen.footer.height, plain.footer.height);
        assert_eq!(screen.transcript.y, plain.transcript.y);
        assert_eq!(screen.input.y, plain.input.y);
        assert_eq!(screen.footer.y, plain.footer.y);
        let stacked = screen
            .header
            .height
            .saturating_add(screen.transcript.height)
            .saturating_add(screen.confirmation.height)
            .saturating_add(screen.cue.height)
            .saturating_add(screen.toast.height)
            .saturating_add(screen.status.height)
            .saturating_add(screen.todo_list.height)
            .saturating_add(screen.queue_list.height)
            .saturating_add(screen.input.height)
            .saturating_add(screen.footer.height);
        assert_eq!(screen.heights_sum(), stacked);
        assert!(stacked.saturating_add(screen.rail.height) > stacked);
        assert!(screen.heights_sum() <= 24);
    }

    #[test]
    fn tiny_permission_hides_rail_while_completions_preserve_it() {
        let mut perm = req(80, 16);
        perm.rail_cols = 30;
        perm.permission = true;
        perm.permission_metrics = test_metrics(8);
        perm.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        perm.cue = true;
        perm.toast_rows = 1;
        perm.status = true;
        perm.input_content_rows = 6;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert_eq!(screen.rail.width, 0);
        assert_eq!(screen.rail.height, 0);
        assert_eq!(screen.card.width, 76);

        let mut slash = req(80, 16);
        slash.rail_cols = 30;
        slash.slash_rows = 8;
        slash.cue = true;
        slash.toast_rows = 1;
        slash.status = true;
        slash.input_content_rows = 6;
        let screen = allocate_screen(slash);
        assert_eq!(screen.mode, LayoutMode::Normal);
        assert_eq!(screen.rail.width, 30);
        assert_eq!(screen.input.width, 46);

        let mut normal = req(80, 24);
        normal.rail_cols = 30;
        normal.permission = true;
        normal.permission_metrics = test_metrics(4);
        normal.permission_footer_lines = 4;
        let screen = allocate_screen(normal);
        assert_eq!(screen.mode, LayoutMode::Normal);
        assert_eq!(screen.rail.width, 30);
        assert_eq!(screen.transcript.width, 46);
        assert_eq!(screen.card.width, 46);
        assert!(screen.card.bottom() <= screen.transcript.bottom());
    }

    #[test]
    fn body_max_eight_rows_header_and_footer_fixed() {
        let area = area(80, 24);
        let layout = layout_card(area, 1, 20, 1, 0);
        assert_eq!(layout.visible_body.len(), 8);
        assert_eq!(layout.body.height, 8);
        assert_eq!(layout.header.height, 1);
        assert_eq!(layout.footer.height, 1);
        assert!(
            layout
                .header
                .height
                .saturating_add(layout.body.height)
                .saturating_add(layout.footer.height)
                <= area.height
        );

        let scrolled = layout_card(area, 1, 20, 1, 5);
        assert_eq!(scrolled.header, layout.header);
        assert_eq!(scrolled.body, layout.body);
        assert_eq!(scrolled.footer, layout.footer);
        assert_eq!(scrolled.visible_body, 5..13);
        assert_eq!(scrolled.row_hits.len(), 8);
        assert_eq!(scrolled.row_hits[0].0, 5);
        assert_eq!(scrolled.row_hits[0].1.y, scrolled.body.y);
    }

    #[test]
    fn page_up_page_down_clamp_body_scroll() {
        let area = area(80, 24);
        let overflow = layout_card(area, 1, 20, 1, 10_000);
        assert_eq!(overflow.visible_body, 12..20);

        let mut state = PermissionCardState::new("bash", "x");
        state.body_scroll = 0;
        state.scroll_by(-8, 8, 20);
        assert_eq!(state.body_scroll, 0);
        state.scroll_by(8, 8, 20);
        assert_eq!(state.body_scroll, 8);
        state.scroll_by(8, 8, 20);
        assert_eq!(state.body_scroll, 12);
        state.scroll_by(8, 8, 20);
        assert_eq!(state.body_scroll, 12);
        state.scroll_by(-8, 8, 20);
        assert_eq!(state.body_scroll, 4);
    }

    #[test]
    fn approval8b_key_column_boundary() {
        let mut state = PermissionCardState::new("bash", "echo ok");
        state.can_guide = true;
        let theme = ThemePreference::Oscura;
        for width in [33, 32, 28, 27] {
            let rows = state.footer_rows(theme, width, false);
            let row = &rows[1];
            let rendered = row.line.to_string();
            let label = if width == 33 {
                "Allow for this session"
            } else {
                "Allow for session"
            };
            assert_eq!(row.text.trim_end(), format!("(○) 2. {label}"));
            assert_eq!(row.line.width(), width);
            assert_eq!(
                rendered.trim_end().ends_with("[a]"),
                width >= 28,
                "{rendered}"
            );
            assert_eq!(row.text, row.text.trim_end());
        }
        let owners = state.footer_row_owners(theme, 12);
        let layout = layout_permission_card(area(16, 30), test_metrics(1), &owners, 0, 1, true);
        assert_eq!(layout.footer.width, 12);
        for (i, &owner) in owners.iter().enumerate() {
            let (index, rect) = layout.row_hits[i];
            assert_eq!(owner, index);
            assert_eq!(rect.y, layout.footer.y + i as u16);
        }
        state.hovered = Some(1);
        for blocked in [false, true] {
            let rows = state.footer_rows(theme, 12, blocked);
            assert_eq!(
                rows.iter().map(|r| r.option_index).collect::<Vec<_>>(),
                owners
            );
            let session: Vec<_> = rows.iter().filter(|r| r.option_index == 1).collect();
            assert!(session.len() > 1);
            assert_eq!(session[0].text.starts_with("[-]"), blocked);
            assert!(session[1..]
                .iter()
                .all(|row| row.text.starts_with("       ")));
            assert!(rows.iter().all(|row| row.line.width() == 12));
        }
        let rows = state.footer_rows(theme, 40, true);
        assert!(!rows[0].line.to_string().contains("[y]"));
        assert!(rows[2].line.to_string().ends_with("[n]"));
    }

    #[test]
    fn permission_option_lines_put_selection_marker_before_number() {
        let mut state = PermissionCardState::new("bash", "echo ok");
        state.can_guide = true;
        let rows =
            permission_option_rows(ThemePreference::Oscura, &state, 40, Some(0), None, false);
        assert_eq!(rows[0].option_index, 0);
        assert!(rows[0].text.starts_with("(●) 1. Allow once"));

        assert_eq!(rows[1].option_index, 1);
        assert!(rows[1].text.starts_with("(○) 2. Allow for this session"));
        assert_eq!(rows[2].option_index, 2);
        assert!(rows[2].text.starts_with("(○) 3. Deny"));
        assert_eq!(rows[3].option_index, 3);
        assert!(rows[3].text.starts_with("(○) 4. Deny and guide"));
        let panel = Color::Rgb(0x1B, 0x1F, 0x27);
        assert!(
            rows[1]
                .line
                .spans
                .iter()
                .any(|span| span.style.bg == Some(panel)),
            "unselected permission option keeps the original panel fill, not USER_BG"
        );
        assert!(
            rows[1]
                .line
                .spans
                .iter()
                .all(|span| span.style.bg != Some(Color::Rgb(0x2A, 0x2F, 0x38))),
            "permission options must not pick up the lifted user-bar fill"
        );
    }

    #[test]
    fn permission_option_lines_wrap_full_labels_when_narrow() {
        let mut state = PermissionCardState::new("bash", "echo ok");
        state.can_guide = true;
        let wide =
            permission_option_rows(ThemePreference::Oscura, &state, 40, Some(0), None, false);
        assert!(wide[0].text.contains("1. ") && wide[0].text.contains("Allow once"));
        assert!(wide[0].text.contains('●'));

        let mid = permission_option_rows(ThemePreference::Oscura, &state, 20, Some(1), None, false);
        let session_rows: Vec<_> = mid.iter().filter(|r| r.option_index == 1).collect();
        assert!(
            session_rows.len() >= 2,
            "Allow for session must wrap on 20 cols"
        );
        let joined: String = session_rows
            .iter()
            .map(|r| r.text.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("Allow for session"), "joined={joined}");
        assert!(session_rows.iter().all(|r| r.bg == rgb(SLASH_SEL)));
        for row in &mid {
            assert!(UnicodeWidthStr::width(row.text.trim_end()) <= 20);
        }

        let narrow_guide: Vec<_> = mid
            .iter()
            .filter(|r| r.option_index == 3)
            .map(|r| r.text.trim())
            .collect();
        let guide_joined = narrow_guide.join(" ");
        assert!(
            guide_joined.contains("Deny and guide"),
            "guide_joined={guide_joined}"
        );

        let tight =
            permission_option_rows(ThemePreference::Oscura, &state, 16, Some(0), None, false);
        for row in &tight {
            assert!(UnicodeWidthStr::width(row.text.trim_end()) <= 16);
        }
    }

    #[test]
    fn permission_title_shortens_when_narrow() {
        assert_eq!(permission_title(80), "Permission required");
        assert_eq!(permission_title(20), "Permission");
    }

    fn test_metrics(body_lines: usize) -> PermissionMetrics {
        PermissionMetrics {
            header_rows: 2,
            body_lines,
            min_body_rows: u16::from(body_lines > 0),
        }
    }

    #[test]
    fn approval8a_edit_gap_budget() {
        let owners = [0, 1, 2];
        let metrics = PermissionMetrics {
            header_rows: 1,
            body_lines: 2,
            min_body_rows: 2,
        };
        let full = layout_permission_card(area(80, 9), metrics, &owners, 0, 0, true);
        assert_eq!(full.footer.y, full.body.bottom() + 1);
        let short = layout_permission_card(area(80, 8), metrics, &owners, 0, 0, true);
        assert_eq!(short.footer.y, short.body.bottom());
        assert_eq!(short.visible_body, 0..2);
    }

    #[test]
    fn permission_layout_keeps_options_and_click_hits() {
        let owners = [0, 1, 2, 3];
        let layout = layout_permission_card(area(80, 12), test_metrics(8), &owners, 0, 0, true);
        assert_eq!(layout.header.height, 2);
        assert_eq!(layout.body.height, 4);
        assert_eq!(layout.footer.height, 4);
        assert_eq!(layout.row_hits.len(), 4);
        assert_eq!(layout.row_hits[0].0, 0);
        assert_eq!(layout.row_hits[0].1.y, layout.footer.y);
        assert_eq!(layout.row_hits[3].1.y, layout.footer.y + 3);
        assert!(layout.header.y > layout.outer.y);
        assert!(layout.footer.bottom() < layout.outer.bottom());
        for (_, hit) in &layout.row_hits {
            assert!(hit.x > layout.outer.x);
            assert!(hit.right() < layout.outer.right());
        }
        assert_eq!(
            layout.footer.y,
            layout.body.bottom(),
            "scrolling content uses the optional blank row"
        );

        let wrapped_owners = [0, 1, 1, 2, 3, 3, 3];
        let tiny =
            layout_permission_card(area(20, 6), test_metrics(8), &wrapped_owners, 0, 3, true);
        assert_eq!(tiny.header.height, 2);
        assert_eq!(tiny.body.height, 0);
        assert_eq!(tiny.footer.height, 4);
        assert_eq!(tiny.row_hits.len(), 4);
        assert_eq!(tiny.footer.y, tiny.body.bottom());
        assert!(
            tiny.row_hits
                .iter()
                .all(|(owner, _)| *owner == 2 || *owner == 3)
                && tiny
                    .row_hits
                    .iter()
                    .filter(|(owner, _)| *owner == 3)
                    .count()
                    == 3,
            "scrolled wrapped options must keep selected option 3 rows visible"
        );

        let seven =
            layout_permission_card(area(20, 7), test_metrics(8), &wrapped_owners, 0, 3, true);
        assert_eq!(seven.header.height, 2);
        assert!(seven.body.height >= 1, "20x7 must retain >= 1 body row");
        assert_eq!(seven.footer.height, 4);
    }

    #[test]
    fn permission_overlay_fits_two_body_lines_and_option_gap() {
        let mut r = req(80, 24);
        r.permission = true;
        r.permission_metrics = test_metrics(2);
        r.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        let screen = allocate_screen(r);
        let owners = [0, 1, 2, 3];
        let layout = layout_permission_card(screen.card, test_metrics(2), &owners, 0, 0, true);
        assert_eq!(
            layout.body.height, 2,
            "two-line summaries must not be squeezed to one row; card height={}",
            screen.card.height
        );
        assert_eq!(layout.footer.height, 4);
        assert_eq!(
            layout.footer.y,
            layout.body.bottom() + 1,
            "gap before choices must stay when both body lines are visible"
        );
    }

    #[test]
    fn model_card_keeps_eight_list_rows_and_the_name_footer() {
        let mut r = req(80, 24);
        r.slash_rows = 20;
        r.card_footer_rows = 2;
        let screen = allocate_screen(r);
        assert_eq!(screen.card.height, 12);
        let card = layout_card(screen.card, 0, 20, 2, 0);
        assert_eq!(card.body.height, 8);
        assert_eq!(card.footer.height, 2);
    }

    #[test]
    fn search_card_keeps_two_header_rows_and_eight_list_rows() {
        let mut r = req(80, 24);
        r.slash_rows = 20;
        r.card_header_rows = 2;
        let screen = allocate_screen(r);
        assert_eq!(screen.card.height, 12);
        let card = layout_card(screen.card, 2, 20, 0, 0);
        assert_eq!(card.header.height, 2);
        assert_eq!(card.body.height, 8);
        assert_eq!(card.footer.height, 0);
    }

    #[test]
    fn short_card_keeps_a_list_row_before_the_model_name_gap() {
        let tight = layout_card(area(40, 4), 0, 20, 2, 0);
        assert_eq!(tight.body.height, 1);
        assert_eq!(tight.footer.height, 1);

        let roomy = layout_card(area(40, 5), 0, 1, 2, 0);
        assert_eq!(roomy.body.height, 1);
        assert_eq!(roomy.footer.height, 2);
        assert_eq!(roomy.footer.y, roomy.body.bottom());
    }

    #[test]
    fn layout_card_constraints_fit_area() {
        for (w, h) in [
            (20, 6),
            (40, 10),
            (80, 24),
            (20, 3),
            (12, 4),
            (1, 1),
            (8, 2),
        ] {
            let area = area(w, h);
            let layout = layout_card(area, 1, 12, 2, 0);
            assert_eq!(layout.outer, area);
            let inner = layout
                .header
                .height
                .saturating_add(layout.body.height)
                .saturating_add(layout.footer.height);
            assert!(
                inner <= area.height,
                "{w}x{h}: inner {inner} exceeds {}",
                area.height
            );
            if layout.body.height > 8 {
                panic!("body taller than 8 at {w}x{h}");
            }
        }
    }

    #[test]
    fn screen_constraint_sum_never_exceeds_area() {
        let sizes = [
            (20, 6),
            (40, 10),
            (80, 24),
            (20, 3),
            (10, 5),
            (1, 1),
            (80, 12),
            (80, 16),
        ];
        for (w, h) in sizes {
            for permission in [false, true] {
                for (slash, panels) in [(0usize, false), (8, false), (8, true)] {
                    for confirmation in [false, true] {
                        for cue in [false, true] {
                            for toast in [0, 1, 3] {
                                for status in [false, true] {
                                    let mut r = req(w, h);
                                    r.permission = permission;
                                    r.permission_metrics =
                                        test_metrics(if permission { 20 } else { 0 });
                                    r.permission_footer_lines = if permission {
                                        PERMISSION_CHOICES.len() as u16
                                    } else {
                                        1
                                    };
                                    r.slash_rows = if permission { 0 } else { slash };
                                    if panels {
                                        r.todo_list_rows = 3;
                                        r.queue_list_rows = 4;
                                    }
                                    r.confirmation = confirmation;
                                    r.cue = cue;
                                    r.toast_rows = toast;
                                    r.toast_urgent = toast > 1;
                                    r.status = status;
                                    r.input_content_rows = 6;
                                    let screen = allocate_screen(r);
                                    assert!(
                                        screen.heights_sum() <= h,
                                        "{w}x{h} perm={permission} slash={slash} conf={confirmation} cue={cue} toast={toast} status={status}: sum {} > {h} mode={:?}",
                                        screen.heights_sum(),
                                        screen.mode
                                    );
                                    if screen.mode == LayoutMode::Normal
                                        && screen.card.height > 0
                                        && screen.transcript.height > 0
                                    {
                                        assert!(
                                            screen.card.y >= screen.transcript.y
                                                && screen.card.bottom()
                                                    <= screen.transcript.bottom(),
                                            "normal card must overlay the transcript at {w}x{h}"
                                        );
                                    }
                                    let mut parts = vec![screen.header, screen.transcript];
                                    if screen.mode != LayoutMode::Normal {
                                        parts.push(screen.card);
                                    }
                                    parts.extend([
                                        screen.confirmation,
                                        screen.cue,
                                        screen.toast,
                                        screen.status,
                                        screen.todo_list,
                                        screen.queue_list,
                                    ]);
                                    parts.extend([screen.input, screen.footer]);
                                    let vpad = if screen.mode == LayoutMode::Normal {
                                        outer_vpad(h)
                                    } else {
                                        0
                                    };
                                    let mut y = vpad;
                                    let mut after_header = false;
                                    for part in parts {
                                        if part.height == 0 {
                                            continue;
                                        }
                                        if after_header
                                            && screen.header.height > 0
                                            && part.y == y.saturating_add(1)
                                        {
                                            y = y.saturating_add(1);
                                        }
                                        after_header = false;
                                        assert_eq!(
                                            part.y, y,
                                            "stack gap/overlap at y={y} vs {}",
                                            part.y
                                        );
                                        y = y.saturating_add(part.height);
                                        if part.y == screen.header.y && screen.header.height > 0 {
                                            after_header = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn permission_fallback_is_tiny_while_completions_preserve_compact_layout() {
        let mut perm = req(80, 16);
        perm.permission = true;
        perm.permission_metrics = test_metrics(8);
        perm.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        perm.cue = true;
        perm.toast_rows = 1;
        perm.status = true;
        perm.input_content_rows = 6;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert!(
            screen.input.height >= 3,
            "overlay fallback keeps the composer; it is not full-screen PermissionTiny"
        );
        assert!(
            screen.card.height >= 5,
            "useful permission chrome stays visible"
        );
        let first = [screen.header, screen.transcript, screen.card]
            .into_iter()
            .find(|part| part.height > 0)
            .expect("tiny overlay has a first band");
        assert_eq!(first.y, 0, "Tiny must not keep Normal outer_vpad");
        let last = [
            screen.header,
            screen.transcript,
            screen.card,
            screen.confirmation,
            screen.cue,
            screen.toast,
            screen.status,
            screen.input,
            screen.footer,
        ]
        .into_iter()
        .rev()
        .find(|part| part.height > 0)
        .expect("tiny overlay has a last band");
        assert_eq!(
            last.bottom(),
            16,
            "recovered vpad rows must fill the screen, not sit empty"
        );

        let mut slash = req(80, 16);
        slash.slash_rows = 8;
        slash.cue = true;
        slash.toast_rows = 1;
        slash.status = true;
        slash.input_content_rows = 6;
        let mut closed = slash.clone();
        closed.slash_rows = 0;
        let before = allocate_screen(closed);
        let mut screen = allocate_screen(slash);
        assert!(screen.card.height > 0);
        screen.card = before.card;
        assert_eq!(screen, before, "popup must preserve the compact backdrop");
    }

    #[test]
    fn tiny_modes_at_20x6() {
        let mut perm = req(20, 6);
        perm.permission = true;
        perm.permission_metrics = test_metrics(8);
        perm.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        perm.cue = true;
        perm.toast_rows = 1;
        perm.status = true;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert_eq!(screen.card.height, 6);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.transcript.height, 0);
        assert_eq!(screen.status.height, 0);
        assert_eq!(screen.input.height, 0);
        assert_eq!(screen.footer.height, 0);
        assert_eq!(screen.cue.height, 0);
        assert_eq!(screen.toast.height, 0);
        let card = layout_permission_card(screen.card, test_metrics(8), &[0, 1, 2, 3], 0, 0, true);
        assert_eq!(card.header.height, 2);
        assert_eq!(card.body.height, 0);
        assert_eq!(card.footer.height, 4);

        let mut slash = req(20, 6);
        slash.slash_rows = 8;
        slash.status = true;
        let mut closed = slash.clone();
        closed.slash_rows = 0;
        let before = allocate_screen(closed);
        let mut screen = allocate_screen(slash);
        let card = layout_card(screen.card, 0, 8, 0, 0);
        assert!(card.body.height > 0);
        screen.card = before.card;
        assert_eq!(screen, before);

        let none = allocate_screen(req(20, 6));
        assert_eq!(none.mode, LayoutMode::Normal);
        assert_eq!(none.input.height, 3);
        assert_eq!(none.transcript.height, 1);
    }

    #[test]
    fn permission_tiny_before_cutting_useful_card() {
        let mut perm = req(20, 8);
        perm.permission = true;
        perm.permission_metrics = test_metrics(8);
        perm.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        let screen = allocate_screen(perm);
        assert_eq!(screen.mode, LayoutMode::PermissionTiny);
        assert_eq!(screen.card.height, 8);
        assert_eq!(screen.input.height, 0);
        assert_eq!(screen.transcript.height, 0);
        assert_eq!(screen.header.height, 0);
        assert_eq!(screen.status.height, 0);
        let card = layout_permission_card(screen.card, test_metrics(8), &[0, 1, 2, 3], 0, 0, true);
        assert_eq!(card.header.height, 2);
        assert!(
            card.body.height >= 1,
            "tool + one summary stay visible at 20x8"
        );
        assert_eq!(card.footer.height, 4);
    }

    #[test]
    fn status_uses_single_row_when_scrollback_owns_spacing() {
        let mut r = req(80, 24);
        r.status = true;
        let screen = allocate_screen(r);
        assert_eq!(screen.status.height, 1);
        assert!(screen.transcript.height >= 1);

        let mut tight = req(80, 7);
        tight.status = true;
        let screen = allocate_screen(tight);
        assert_eq!(screen.status.height, 1);
        assert_eq!(screen.input.height, 3);
        assert_eq!(screen.transcript.height, 1);
    }

    #[test]
    fn error_toast_only_uses_rows_above_the_readable_transcript_budget() {
        let mut heights = std::collections::BTreeSet::new();
        for height in 6..=32 {
            let mut r = req(60, height);
            r.input_content_rows = 4;
            r.todo_list_rows = 3;
            r.queue_list_rows = 3;
            r.status = true;
            r.cue = true;
            r.toast_urgent = true;
            r.toast_rows = 1;
            let baseline = allocate_screen(r.clone());
            r.toast_rows = 3;
            let expanded = allocate_screen(r);
            assert_eq!(expanded.input, baseline.input);
            assert_eq!(expanded.footer, baseline.footer);
            assert_eq!(expanded.queue_list, baseline.queue_list);
            assert_eq!(expanded.todo_list, baseline.todo_list);
            assert_eq!(expanded.status, baseline.status);
            assert_eq!(expanded.cue.height, baseline.cue.height);
            assert_eq!(expanded.heights_sum(), baseline.heights_sum());
            let minimum = readable_transcript_rows(height).min(baseline.transcript.height);
            assert!(expanded.transcript.height >= minimum);
            if height < 10 {
                assert_eq!(expanded, baseline);
            } else {
                heights.insert(expanded.toast.height);
            }
        }
        assert_eq!(heights, [1, 2, 3].into_iter().collect());
    }

    #[test]
    fn toast_cut_before_cue_at_normal_height() {
        let mut r = req(80, 24);
        r.cue = true;
        r.toast_rows = 1;
        r.status = true;
        let screen = allocate_screen(r);
        assert_eq!(screen.mode, LayoutMode::Normal);
        assert_eq!(screen.cue.height, 1);
        assert_eq!(screen.toast.height, 1);
        assert_eq!(screen.status.height, 1);

        let mut tight = req(80, 7);
        tight.cue = true;
        tight.toast_rows = 1;
        tight.status = true;
        let screen = allocate_screen(tight);
        assert_eq!(screen.toast.height, 0);
        assert_eq!(screen.cue.height, 0);
        assert_eq!(screen.status.height, 1);
        assert_eq!(screen.input.height, 3);
    }

    #[test]
    fn scrollbar_absent_when_eight_or_fewer() {
        assert_eq!(scrollbar_thumb(0, 8, 8), None);
        assert_eq!(scrollbar_thumb(0, 7, 8), None);
    }

    #[test]
    fn scrollbar_present_when_nine() {
        let (y, h) = scrollbar_thumb(0, 9, 8).unwrap();
        assert_eq!(y, 0);
        assert!(h >= 1);
        let (y2, _) = scrollbar_thumb(8, 9, 8).unwrap();
        assert!(y2 > y);
    }

    #[test]
    fn cue_row_is_reserved_while_card_requested() {
        let mut r = req(80, 24);
        r.permission = true;
        r.permission_metrics = test_metrics(2);
        r.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
        r.cue = true;
        r.status = true;
        let screen = allocate_screen(r);
        assert_eq!(screen.cue.height, 1);
        assert_eq!(screen.status.height, 1);
        assert!(screen.card.height >= 5);
        assert!(screen.card.y >= screen.transcript.y);
        assert!(screen.card.bottom() <= screen.transcript.bottom());
        assert!(screen.input.height >= 3);
        assert!(screen.transcript.height >= 1);
    }

    #[test]
    fn permission_header_tool_line_filters_empty_source_agent_path_before_id_fallback() {
        let mut state = PermissionCardState::new("bash", "echo hi");
        state.source_agent_path = Some(String::new());
        state.source_agent_id = Some("sess-child-1".to_string());
        assert_eq!(state.header_tool_line(), "Run · sess-child-1");

        state.source_agent_path = Some("/root/worker".to_string());
        assert_eq!(state.header_tool_line(), "Run · /root/worker");

        state.source_agent_path = Some(String::new());
        state.source_agent_id = Some(String::new());
        assert_eq!(state.header_tool_line(), "Run · Subagent");
    }
}
