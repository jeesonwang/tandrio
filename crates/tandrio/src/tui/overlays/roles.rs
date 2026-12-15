use agent::{PromptMode, RoleSourceKind};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use tools::{sanitize_display_text, ForkTurns};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::input_box::edit_window;
use crate::tui::modal_window::{
    render_modal_window, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;
#[cfg(test)]
use crate::tui::{ACCENT_PRIMARY, SELECT_BG};

use crate::ui::RoleCatalogItem;

const CATEGORIES: [Option<RoleSourceKind>; 5] = [
    None,
    Some(RoleSourceKind::Project),
    Some(RoleSourceKind::User),
    Some(RoleSourceKind::Config),
    Some(RoleSourceKind::BuiltIn),
];
const SIDEBAR_WIDTH: usize = 17;
const WIDE_LAYOUT_COLS: usize = 58;

fn category_label(index: usize) -> &'static str {
    CATEGORIES[index].map_or("All", RoleCatalogItem::source_label)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RolesFocus {
    Sidebar,
    List,
}

#[derive(Debug, Default)]
struct RolesLayoutHits {
    sidebar_area: Option<Rect>,
    list_area: Option<Rect>,
    category_hits: Vec<(usize, Rect)>,
    role_hits: Vec<(usize, Rect)>,
}

pub(crate) struct RolesOverlayState {
    roles: Vec<RoleCatalogItem>,
    counts: [usize; CATEGORIES.len()],
    category: usize,
    focus: RolesFocus,
    query: String,
    search_primed: bool,
    matches: Vec<usize>,
    selected: usize,
    list_scroll: usize,
    detail_scroll: Option<usize>,
    page_rows: usize,
    hits: RolesLayoutHits,
}

impl RolesOverlayState {
    pub(crate) fn new(mut roles: Vec<RoleCatalogItem>) -> Self {
        roles.sort_by(|a, b| a.name.cmp(&b.name));
        let counts = CATEGORIES.map(|kind| {
            kind.map_or(roles.len(), |kind| {
                roles.iter().filter(|role| role.source_kind == kind).count()
            })
        });
        let matches: Vec<usize> = (0..roles.len()).collect();
        let focus = if matches.is_empty() {
            RolesFocus::Sidebar
        } else {
            RolesFocus::List
        };
        Self {
            roles,
            counts,
            category: 0,
            focus,
            query: String::new(),
            search_primed: false,
            matches,
            selected: 0,
            list_scroll: 0,
            detail_scroll: None,
            page_rows: 0,
            hits: RolesLayoutHits::default(),
        }
    }

    pub(crate) fn active_search(&self) -> Option<&str> {
        (self.detail_scroll.is_none() && (self.search_primed || !self.query.is_empty()))
            .then_some(&self.query)
    }

    fn selected_role(&self) -> Option<&RoleCatalogItem> {
        self.matches.get(self.selected).map(|&idx| &self.roles[idx])
    }

    fn update_matches(&mut self) {
        let selected_role = self.matches.get(self.selected).copied();
        let category = CATEGORIES[self.category];
        let query = self.query.to_lowercase();
        self.matches.clear();
        self.matches
            .extend(self.roles.iter().enumerate().filter_map(|(idx, role)| {
                let visible = category.is_none_or(|kind| role.source_kind == kind)
                    && (query.is_empty()
                        || [
                            role.name.as_str(),
                            role.description.as_str(),
                            RoleCatalogItem::source_label(role.source_kind),
                            role.source_location.as_str(),
                        ]
                        .iter()
                        .any(|value| value.to_lowercase().contains(&query)));
                visible.then_some(idx)
            }));
        self.selected = selected_role
            .and_then(|idx| self.matches.binary_search(&idx).ok())
            .unwrap_or(0);
        self.list_scroll = 0;
    }

    pub(crate) fn push_query_chars(&mut self, chars: impl IntoIterator<Item = char>) {
        if self.detail_scroll.is_none() {
            let mut iter = chars.into_iter().filter(|ch| !ch.is_control()).peekable();
            if self.query.is_empty() && !self.search_primed && iter.peek() == Some(&'/') {
                iter.next();
                self.search_primed = true;
                if !self.matches.is_empty() {
                    self.focus = RolesFocus::List;
                }
            }
            let before = self.query.len();
            self.query.extend(iter);
            if self.query.len() != before {
                self.search_primed = true;
                self.update_matches();
                if !self.matches.is_empty() {
                    self.focus = RolesFocus::List;
                }
            }
        }
    }

    pub(crate) fn move_by(&mut self, delta: i32) {
        if let Some(offset) = self.detail_scroll.as_mut() {
            *offset = offset.saturating_add_signed(delta as isize);
        } else if self.focus == RolesFocus::Sidebar {
            let next = self
                .category
                .saturating_add_signed(delta as isize)
                .min(CATEGORIES.len().saturating_sub(1));
            if next != self.category {
                self.category = next;
                self.search_primed = false;
                self.update_matches();
            }
        } else {
            self.selected = self
                .selected
                .saturating_add_signed(delta as isize)
                .min(self.matches.len().saturating_sub(1));
        }
    }

    pub(crate) fn hover_rect(&self, pos: Position) -> Option<Rect> {
        self.hits
            .category_hits
            .iter()
            .chain(&self.hits.role_hits)
            .find(|(_, rect)| rect.contains(pos))
            .map(|(_, rect)| *rect)
    }

    pub(crate) fn handle_click(&mut self, pos: Position) -> bool {
        if self.detail_scroll.is_some() {
            return false;
        }
        if let Some(&(cat_idx, _)) = self
            .hits
            .category_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
        {
            self.focus = RolesFocus::Sidebar;
            if cat_idx != self.category {
                self.category = cat_idx;
                self.search_primed = false;
                self.update_matches();
            }
            return true;
        }
        if self.hits.category_hits.is_empty()
            && self
                .hits
                .sidebar_area
                .is_some_and(|rect| rect.contains(pos))
        {
            self.category = (self.category + 1) % CATEGORIES.len();
            self.search_primed = false;
            self.update_matches();
            self.focus = if self.matches.is_empty() {
                RolesFocus::Sidebar
            } else {
                RolesFocus::List
            };
            return true;
        }
        if let Some(&(match_idx, _)) = self
            .hits
            .role_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
        {
            if match_idx < self.matches.len() {
                self.focus = RolesFocus::List;
                self.selected = match_idx;
                return true;
            }
        }
        false
    }

    pub(crate) fn handle_wheel(&mut self, pos: Option<Position>, delta: i32) {
        if self.detail_scroll.is_some() {
            self.move_by(delta.saturating_mul(3));
            return;
        }
        if pos.is_some_and(|p| self.hits.sidebar_area.is_some_and(|r| r.contains(p)))
            && !self.hits.category_hits.is_empty()
        {
            let next = self
                .category
                .saturating_add_signed(delta as isize)
                .min(CATEGORIES.len().saturating_sub(1));
            if next != self.category {
                self.category = next;
                self.search_primed = false;
                self.update_matches();
                if self.matches.is_empty() {
                    self.focus = RolesFocus::Sidebar;
                }
            }
        } else if pos.is_some_and(|p| self.hits.list_area.is_some_and(|r| r.contains(p))) {
            self.selected = self
                .selected
                .saturating_add_signed(delta as isize)
                .min(self.matches.len().saturating_sub(1));
        } else {
            self.move_by(delta);
        }
    }

    /// Returns true when the host should close the directory.
    pub(crate) fn handle_key(&mut self, key: KeyEvent, fallback_page_rows: i32) -> bool {
        if overlay_blocks_modified_char(&key) {
            return false;
        }
        let page = if self.page_rows == 0 {
            fallback_page_rows
        } else {
            self.page_rows as i32
        };
        match key.code {
            KeyCode::Up => self.move_by(-1),
            KeyCode::Down => self.move_by(1),
            KeyCode::PageUp => self.move_by(-page),
            KeyCode::PageDown => self.move_by(page),
            KeyCode::Home => {
                if let Some(offset) = self.detail_scroll.as_mut() {
                    *offset = 0;
                } else if self.focus == RolesFocus::Sidebar {
                    if self.category != 0 {
                        self.category = 0;
                        self.search_primed = false;
                        self.update_matches();
                    }
                } else {
                    self.selected = 0;
                }
            }
            KeyCode::End => {
                if let Some(offset) = self.detail_scroll.as_mut() {
                    *offset = usize::MAX;
                } else if self.focus == RolesFocus::Sidebar {
                    let last = CATEGORIES.len().saturating_sub(1);
                    if self.category != last {
                        self.category = last;
                        self.search_primed = false;
                        self.update_matches();
                    }
                } else {
                    self.selected = self.matches.len().saturating_sub(1);
                }
            }
            KeyCode::Left if self.detail_scroll.is_some() => {
                self.detail_scroll = None;
                self.page_rows = 0;
            }
            KeyCode::Esc => {
                if self.detail_scroll.take().is_some() {
                    self.page_rows = 0;
                } else if self.query.is_empty() {
                    return true;
                } else {
                    self.query.clear();
                    self.search_primed = false;
                    self.update_matches();
                }
            }
            _ if self.detail_scroll.is_some() => {}
            KeyCode::Left => self.focus = RolesFocus::Sidebar,
            KeyCode::Right => {
                if !self.matches.is_empty() {
                    self.focus = RolesFocus::List;
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    RolesFocus::Sidebar if !self.matches.is_empty() => RolesFocus::List,
                    RolesFocus::Sidebar => RolesFocus::Sidebar,
                    RolesFocus::List => RolesFocus::Sidebar,
                };
            }
            KeyCode::Enter if key.modifiers.is_empty() => match self.focus {
                RolesFocus::Sidebar => {
                    if !self.matches.is_empty() {
                        self.focus = RolesFocus::List;
                    }
                }
                RolesFocus::List => {
                    if self.selected_role().is_some() {
                        self.detail_scroll = Some(0);
                        self.page_rows = 0;
                    }
                }
            },
            KeyCode::Backspace => {
                if let Some((at, _)) = self.query.grapheme_indices(true).next_back() {
                    self.query.truncate(at);
                    if self.query.is_empty() {
                        self.search_primed = false;
                    }
                    self.update_matches();
                }
            }
            KeyCode::Char(ch) => self.push_query_chars([ch]),
            _ => {}
        }
        false
    }

    pub(crate) fn draw(
        &mut self,
        theme: ThemePreference,
        frame: &mut Frame<'_>,
        chrome: &mut ModalWindowState,
    ) {
        self.hits = RolesLayoutHits::default();
        let shortcuts: &[&str] = if self.detail_scroll.is_some() {
            &["↑/↓ scroll", "PgUp/PgDn page", "←/Esc back"]
        } else if self.focus == RolesFocus::Sidebar && !self.matches.is_empty() {
            &["↑/↓ source", "→/Tab/Enter list", "Esc clear/close"]
        } else if self.focus == RolesFocus::Sidebar {
            &["↑/↓ source", "Esc clear/close"]
        } else if !self.matches.is_empty() {
            &[
                "↑/↓ select",
                "←/Tab source",
                "Enter details",
                "Esc clear/close",
            ]
        } else {
            &["←/Tab source", "Esc clear/close"]
        };
        let area = chrome.available_area.unwrap_or_else(|| frame.area());
        let config = ModalWindowConfig {
            title: "Agents",
            shortcuts,
            sizing: ModalSizing {
                max_width: 120,
                ..ModalSizing::full()
            },
        };
        if let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &config) {
            let content = areas.content;
            let lines = self.render_at(theme, content);
            frame.render_widget(Paragraph::new(lines), content);
            if let Some(rect) = chrome.pointer_position.and_then(|pos| self.hover_rect(pos)) {
                crate::tui::modal_window::highlight_hover(theme, frame.buffer_mut(), rect);
            }
        }
    }

    #[cfg(test)]
    fn render(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.render_at(
            crate::ThemePreference::Oscura,
            Rect::new(0, 0, width as u16, height as u16),
        )
    }

    fn render_at(&mut self, theme: ThemePreference, area: Rect) -> Vec<Line<'static>> {
        self.hits = RolesLayoutHits::default();
        let width = area.width as usize;
        let height = area.height as usize;
        if width == 0 || height == 0 {
            return Vec::new();
        }
        if let Some(offset) = self.detail_scroll {
            self.hits.list_area = Some(area);
            self.page_rows = height;
            let rows = self
                .selected_role()
                .into_iter()
                .flat_map(detail_fields)
                .flat_map(|line| wrap_display(&sanitize_display_text(&line), width))
                .collect::<Vec<_>>();
            let offset = offset.min(rows.len().saturating_sub(height));
            self.detail_scroll = Some(offset);
            return rows
                .into_iter()
                .skip(offset)
                .take(height)
                .map(Line::from)
                .collect();
        }
        let wide = width >= WIDE_LAYOUT_COLS && height > CATEGORIES.len();
        let mut lines = Vec::with_capacity(height);
        if !wide && height >= 3 {
            self.hits.sidebar_area = Some(Rect::new(area.x, area.y, area.width, 1));
            let (prefix, style) = if self.focus == RolesFocus::Sidebar {
                ("› ", active_select_style(theme))
            } else {
                ("", accent_style(theme))
            };
            lines.push(Line::styled(
                truncate_ellipsis(
                    &format!(
                        "{prefix}Source  {} {}",
                        category_label(self.category),
                        self.counts[self.category]
                    ),
                    width,
                ),
                style,
            ));
        }
        let sidebar_w = if wide {
            SIDEBAR_WIDTH.min(width) as u16
        } else {
            0
        };
        let cat_w = SIDEBAR_WIDTH.saturating_sub(2).min(width) as u16;
        let list_x = area.x.saturating_add(sidebar_w);
        let list_w = area.width.saturating_sub(sidebar_w);
        if wide {
            self.hits.sidebar_area = Some(Rect::new(area.x, area.y, sidebar_w, area.height));
            self.hits.list_area = Some(Rect::new(list_x, area.y, list_w, area.height));
        } else {
            self.hits.list_area = Some(area);
        }
        let list_width = width.saturating_sub(if wide { SIDEBAR_WIDTH } else { 0 });
        let count = format!("  {} / {}", self.matches.len(), self.counts[self.category]);
        let mut search = if !self.query.is_empty() && list_width >= count.len() + 16 {
            format_search_row(&self.query, list_width - count.len())
        } else {
            format_search_row(&self.query, list_width)
        };
        if !self.query.is_empty() && list_width >= count.len() + 16 {
            search.push_span(Span::styled(
                format!(
                    "{:>width$}",
                    count,
                    width = list_width.saturating_sub(search.width())
                ),
                dim_style(theme),
            ));
        }
        if height > lines.len() + 1 {
            if wide {
                let y = area.y.saturating_add(lines.len() as u16);
                self.hits
                    .category_hits
                    .push((0, Rect::new(area.x, y, cat_w, 1)));
            }
            lines.push(with_category(theme, search, wide.then_some(0), self));
        }
        let summary = self.selected_role().map_or_else(Vec::new, summary_fields);
        let remaining = height.saturating_sub(lines.len());
        let min_list_rows = if wide {
            CATEGORIES.len().saturating_sub(1)
        } else {
            1
        };
        let summary_rows = summary
            .len()
            .min(remaining.saturating_sub(min_list_rows + 1));
        let list_rows = if summary_rows == 0 {
            remaining
        } else {
            remaining - summary_rows - 1
        };
        self.page_rows = list_rows;
        if self.selected < self.list_scroll {
            self.list_scroll = self.selected;
        } else if self.selected >= self.list_scroll.saturating_add(list_rows) {
            self.list_scroll = self.selected + 1 - list_rows.max(1);
        }
        self.list_scroll = self
            .list_scroll
            .min(self.matches.len().saturating_sub(list_rows));
        let empty_message = if self.roles.is_empty() {
            "No agent roles"
        } else {
            "No matching roles"
        };
        let list_focused = self.focus == RolesFocus::List;
        for row in 0..list_rows {
            let y = area.y.saturating_add(lines.len() as u16);
            if wide && row + 1 < CATEGORIES.len() {
                self.hits
                    .category_hits
                    .push((row + 1, Rect::new(area.x, y, cat_w, 1)));
            }
            let index = self.list_scroll + row;
            if index < self.matches.len() {
                self.hits
                    .role_hits
                    .push((index, Rect::new(list_x, y, list_w, 1)));
            }
            let mut entry = self.matches.get(index).map_or_else(Line::default, |&role| {
                role_row(
                    theme,
                    &self.roles[role],
                    list_width,
                    index == self.selected,
                    list_focused,
                )
            });
            if self.matches.is_empty() && row == list_rows.saturating_sub(1) / 2 {
                let pad = list_width.saturating_sub(empty_message.width()) / 2;
                entry = styled_row(&format!("{}{empty_message}", " ".repeat(pad)), list_width);
            }
            lines.push(with_category(theme, entry, wide.then_some(row + 1), self));
        }
        if summary_rows > 0 {
            lines.push(Line::styled("─".repeat(width), dim_style(theme)));
            lines.extend(
                summary
                    .into_iter()
                    .take(summary_rows)
                    .map(|line| styled_row(&line, width)),
            );
        }
        lines
    }
}

fn dim_style(theme: ThemePreference) -> Style {
    let (r, g, b) = theme.colors().dim;
    Style::default().fg(Color::Rgb(r, g, b))
}

fn accent_style(theme: ThemePreference) -> Style {
    let (r, g, b) = theme.colors().accent_primary;
    Style::default().fg(Color::Rgb(r, g, b))
}

fn active_select_style(theme: ThemePreference) -> Style {
    let (r, g, b) = theme.colors().select_bg;
    accent_style(theme).bg(Color::Rgb(r, g, b))
}

fn styled_row(text: &str, width: usize) -> Line<'static> {
    Line::from(truncate_ellipsis(&sanitize_display_text(text), width))
}

fn format_search_row(query: &str, width: usize) -> Line<'static> {
    let clean = sanitize_display_text(query);
    const FRAME_WIDTH: usize = 10; // "Search  [" (9) + "]" (1)
    if width > FRAME_WIDTH {
        let budget = width - FRAME_WIDTH;
        let shown = if UnicodeWidthStr::width(clean.as_str()) <= budget {
            clean
        } else {
            edit_window(&clean, clean.len(), budget + 1).0
        };
        Line::from(format!("Search  [{shown}]"))
    } else {
        styled_row(&format!("Search  [{clean}]"), width)
    }
}

fn with_category(
    theme: ThemePreference,
    mut line: Line<'static>,
    category: Option<usize>,
    state: &RolesOverlayState,
) -> Line<'static> {
    if let Some(index) = category {
        let mut sidebar = " ".repeat(SIDEBAR_WIDTH - 2);
        let sidebar_focused = state.focus == RolesFocus::Sidebar;
        let mut style = if sidebar_focused {
            Style::default()
        } else {
            dim_style(theme)
        };
        if let Some(count) = state.counts.get(index) {
            let selected = index == state.category;
            let prefix = if selected && sidebar_focused {
                "› "
            } else {
                "  "
            };
            sidebar = format!("{prefix}{:<8} {:>4}", category_label(index), count);
            style = match (selected, sidebar_focused) {
                (true, true) => active_select_style(theme),
                (true, false) => accent_style(theme),
                (false, true) => Style::default(),
                (false, false) => dim_style(theme),
            };
        }
        line.spans.splice(
            0..0,
            [
                Span::styled(sidebar, style),
                Span::styled(" │", dim_style(theme)),
            ],
        );
    }
    line
}

fn role_row(
    theme: ThemePreference,
    role: &RoleCatalogItem,
    width: usize,
    selected: bool,
    focused: bool,
) -> Line<'static> {
    let source = RoleCatalogItem::source_label(role.source_kind);
    let name = sanitize_display_text(&role.name);
    let prefix = if selected && focused { "› " } else { "  " };
    let style = match (selected, focused) {
        (true, true) => active_select_style(theme),
        (true, false) => accent_style(theme),
        (false, true) => Style::default(),
        (false, false) => dim_style(theme),
    };
    let budget = width.saturating_sub(source.len() + 4);
    if budget == 0 {
        return Line::styled(truncate_ellipsis(&format!("{prefix}{name}"), width), style);
    }
    Line::from(vec![
        Span::styled(
            format!("{prefix}{}  ", truncate_ellipsis(&name, budget)),
            style,
        ),
        Span::styled(source, dim_style(theme)),
    ])
}

fn model(role: &RoleCatalogItem) -> &str {
    role.default_model.as_deref().unwrap_or("inherit parent")
}

fn effort(role: &RoleCatalogItem) -> &str {
    role.default_reasoning_effort
        .map_or("inherit parent", |level| level.as_str())
}

fn fork(role: &RoleCatalogItem) -> &str {
    match role.fork_turns {
        Some(ForkTurns::None) => "none",
        Some(ForkTurns::All) => "all",
        None => "all (default)",
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn max_turns(role: &RoleCatalogItem) -> String {
    role.max_turns
        .map_or_else(|| "default".into(), |max| max.to_string())
}

fn summary_fields(role: &RoleCatalogItem) -> Vec<String> {
    let source = RoleCatalogItem::source_label(role.source_kind);
    let output = role.output_schema.as_ref().map_or_else(
        || "none".into(),
        |schema| match schema
            .as_json()
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            Some(properties) => format!("JSON Schema · {} properties", properties.len()),
            None => "JSON Schema".into(),
        },
    );
    let description = if role.description.is_empty() {
        role.name.clone()
    } else {
        format!("{} · {}", role.name, role.description)
    };
    vec![
        description,
        format!("Source  {source} · {}", role.source_location),
        format!("Role model  {}", model(role)),
        format!("Effort  {} · Fork  {}", effort(role), fork(role)),
        format!(
            "Delegate  {} · Background Bash  {}",
            yes_no(role.can_delegate),
            yes_no(role.can_background_bash)
        ),
        format!(
            "Tools  {} · Max turns  {}",
            role.tool_scope_summary,
            max_turns(role)
        ),
        format!("Output  {output}"),
    ]
}

fn detail_fields(role: &RoleCatalogItem) -> Vec<String> {
    let source = RoleCatalogItem::source_label(role.source_kind);
    let allowed = match role.allowed_tools.as_deref() {
        None => "all (default)".into(),
        Some([]) => "none".into(),
        Some(names) => names.join(", "),
    };
    let disallowed = if role.disallowed_tools.is_empty() {
        "none".into()
    } else {
        role.disallowed_tools
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let prompt_mode = match role.prompt_mode {
        Some(PromptMode::Full) => "full",
        Some(PromptMode::Extend) => "extend",
        None => "extend (default)",
    };
    let mut fields = vec![
        role.name.clone(),
        format!("Description  {}", role.description),
        format!("Source  {source} · {}", role.source_location),
        format!("Role model  {}", model(role)),
        format!("Reasoning effort  {}", effort(role)),
        format!("Fork  {}", fork(role)),
        format!("Delegate  {}", yes_no(role.can_delegate)),
        format!("Background Bash  {}", yes_no(role.can_background_bash)),
        format!("Tool scope  {}", role.tool_scope_summary),
        format!("Allowed tools  {allowed}"),
        format!("Disallowed tools  {disallowed}"),
        format!("Max turns  {}", max_turns(role)),
        format!("Prompt mode  {prompt_mode}"),
    ];
    if let Some(schema) = &role.output_schema {
        fields.push("Output schema".into());
        fields.extend(format!("{:#}", schema.as_json()).lines().map(str::to_owned));
    } else {
        fields.push("Output schema  none".into());
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::{AgentRole, RoleOutputSchema, RoleSource};
    use crossterm::event::KeyModifiers;

    fn role(name: &str, kind: RoleSourceKind) -> RoleCatalogItem {
        RoleCatalogItem::from_role(
            &AgentRole {
                name: name.into(),
                description: "Inspect changes".into(),
                instructions: "PRIVATE_PROMPT_BODY".into(),
                ..AgentRole::default()
            },
            Some(&RoleSource {
                kind,
                location: format!("roles/{name}.md"),
            }),
        )
    }

    fn key(state: &mut RolesOverlayState, code: KeyCode) -> bool {
        state.handle_key(KeyEvent::new(code, KeyModifiers::NONE), 5)
    }

    fn display(state: &mut RolesOverlayState, width: usize, height: usize) -> Vec<String> {
        state
            .render(width, height)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn roles_overlay_counts_categories_filters_and_sorts_stably() {
        use RoleSourceKind::*;
        let mut state = RolesOverlayState::new(vec![
            role("zeta", Other),
            role("gamma", User),
            role("alpha", Project),
            role("epsilon", BuiltIn),
            role("beta", Config),
        ]);
        assert_eq!(state.counts, [5, 1, 1, 1, 1]);
        assert_eq!(state.focus, RolesFocus::List);
        let names: Vec<_> = state.roles.iter().map(|role| role.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "epsilon", "gamma", "zeta"]);
        let lines = display(&mut state, 80, 20);
        assert!(lines
            .iter()
            .any(|row| row.contains("Project") && row.contains("alpha")));
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        key(&mut state, KeyCode::Down);
        assert_eq!(state.selected_role().unwrap().name, "alpha");
        key(&mut state, KeyCode::Down);
        assert_eq!(state.selected_role().unwrap().name, "gamma");
        key(&mut state, KeyCode::Up);
        assert_eq!(state.selected_role().unwrap().name, "alpha");
        key(&mut state, KeyCode::Right);
        assert_eq!(state.focus, RolesFocus::List);
        key(&mut state, KeyCode::Left);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        key(&mut state, KeyCode::Enter);
        assert_eq!(state.focus, RolesFocus::List);
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.focus, RolesFocus::List);
    }

    #[test]
    fn roles_overlay_search_and_paste_and_two_step_esc() {
        let mut audit = role("audit", RoleSourceKind::Project);
        audit.description = "Check J/K regressions".into();
        let mut state = RolesOverlayState::new(vec![audit, role("build", RoleSourceKind::User)]);
        for ch in "AUDIT".chars() {
            key(&mut state, KeyCode::Char(ch));
        }
        assert_eq!(state.selected_role().unwrap().name, "audit");
        assert!(!key(&mut state, KeyCode::Esc));
        key(&mut state, KeyCode::Char('j'));
        key(&mut state, KeyCode::Char('k'));
        assert_eq!(state.query, "jk");
        assert!(display(&mut state, 80, 20)
            .join("\n")
            .contains("No matching roles"));
        assert!(!key(&mut state, KeyCode::Esc));
        state.push_query_chars("REGRESSIONS".chars());
        assert_eq!(state.selected_role().unwrap().name, "audit");
        assert!(!key(&mut state, KeyCode::Esc));
        state.push_query_chars("ROLES/BUILD.MD".chars());
        assert_eq!(state.selected_role().unwrap().name, "build");
        assert!(!key(&mut state, KeyCode::Esc));
        assert!(key(&mut state, KeyCode::Esc));
        let mut empty = RolesOverlayState::new(vec![]);
        assert!(display(&mut empty, 40, 12)
            .join("\n")
            .contains("No agent roles"));
    }

    #[test]
    fn roles_overlay_details_view_and_narrow_terminal_layout() {
        let mut audit = role("audit", RoleSourceKind::Project);
        audit.description = "检查代码语义与行为。".repeat(8);
        audit.prompt_mode = Some(agent::PromptMode::Full);
        audit.output_schema = Some(RoleOutputSchema::from_json(serde_json::json!({
            "type": "object",
            "properties": { "result": { "type": "array", "items": { "enum": ["ok", "retry"] } } },
            "required": ["result"],
            "additionalProperties": false
        })).unwrap());
        let mut state = RolesOverlayState::new(vec![role("api", RoleSourceKind::Project), audit]);
        key(&mut state, KeyCode::Tab);
        key(&mut state, KeyCode::Down);
        state.push_query_chars("a".chars());
        assert_eq!(state.focus, RolesFocus::List);
        key(&mut state, KeyCode::Down);
        let narrow = display(&mut state, 40, 15);
        assert!(narrow[0].contains("Project 2"));
        assert!(narrow.iter().any(|row| row.contains("› audit")));
        assert!(!narrow.iter().any(|row| row.contains("Built-in 0")));
        key(&mut state, KeyCode::Enter);
        let top = display(&mut state, 40, 5);
        key(&mut state, KeyCode::Down);
        assert_ne!(display(&mut state, 40, 5), top);
        key(&mut state, KeyCode::Up);
        assert_eq!(display(&mut state, 40, 5), top);
        key(&mut state, KeyCode::PageDown);
        assert_ne!(display(&mut state, 40, 5), top);
        key(&mut state, KeyCode::PageUp);
        let detail = display(&mut state, 40, 40).join("\n");
        assert!(detail.contains("Prompt mode  full"));
        for fragment in [
            "\"result\"",
            "\"items\"",
            "\"retry\"",
            "\"additionalProperties\": false",
        ] {
            assert!(detail.contains(fragment), "{detail}");
        }
        assert!(!detail.contains("PRIVATE_PROMPT_BODY"));
        assert!(!key(&mut state, KeyCode::Esc));
        assert_eq!(state.query, "a");
        assert_eq!(state.category, 1);
        assert_eq!(state.selected_role().unwrap().name, "audit");
    }

    #[test]
    fn roles_overlay_search_scrolls_tail_for_long_cjk_query() {
        let mut state = RolesOverlayState::new(vec![role("alpha", RoleSourceKind::Project)]);
        state.push_query_chars("prefix-中文搜索词尾部".chars());
        let list_width = 24;
        let line = format_search_row(&state.query, list_width);
        let text = line.to_string();
        assert!(text.ends_with("尾部]"), "expected scrolled tail: {text:?}");
        assert!(
            UnicodeWidthStr::width(text.as_str()) <= list_width,
            "width exceeded: {} > {list_width} ({text:?})",
            UnicodeWidthStr::width(text.as_str())
        );
    }

    #[test]
    fn roles_overlay_dual_pane_focus_and_empty_category_guard() {
        let mut state = RolesOverlayState::new(vec![
            role("alpha", RoleSourceKind::BuiltIn),
            role("beta", RoleSourceKind::BuiltIn),
            role("gamma", RoleSourceKind::BuiltIn),
        ]);
        assert_eq!(state.counts, [3, 0, 0, 0, 3]);
        assert_eq!(state.focus, RolesFocus::List);

        key(&mut state, KeyCode::Left);
        assert_eq!(state.focus, RolesFocus::Sidebar);

        // Moving down to empty Project keeps focus in Sidebar.
        key(&mut state, KeyCode::Down);
        assert_eq!(category_label(state.category), "Project");
        assert!(state.matches.is_empty());
        assert_eq!(state.focus, RolesFocus::Sidebar);

        // Empty list cannot steal focus via Right, Tab, or Enter.
        for code in [KeyCode::Right, KeyCode::Tab, KeyCode::Enter] {
            key(&mut state, code);
            assert_eq!(state.focus, RolesFocus::Sidebar);
        }

        // Move down to Built-in (3 roles).
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        assert_eq!(category_label(state.category), "Built-in");
        assert_eq!(state.matches.len(), 3);

        // Enter / Right / Tab all enter the role list when non-empty.
        key(&mut state, KeyCode::Enter);
        assert_eq!(state.focus, RolesFocus::List);
        key(&mut state, KeyCode::Down);
        assert_eq!(state.selected_role().unwrap().name, "beta");

        key(&mut state, KeyCode::Left);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        key(&mut state, KeyCode::Right);
        assert_eq!(state.focus, RolesFocus::List);
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.focus, RolesFocus::List);

        // Non-matching search in List can still return to Sidebar via Left or Tab.
        state.push_query_chars("zzz".chars());
        assert!(state.matches.is_empty());
        key(&mut state, KeyCode::Left);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        key(&mut state, KeyCode::Esc);
        assert_eq!(state.query, "");
        assert_eq!(state.matches.len(), 3);
    }

    #[test]
    fn roles_overlay_visual_focus_indicators_distinguish_active_pane() {
        let mut state = RolesOverlayState::new(vec![
            role("alpha", RoleSourceKind::Project),
            role("beta", RoleSourceKind::BuiltIn),
        ]);
        let active_bg = Color::Rgb(SELECT_BG.0, SELECT_BG.1, SELECT_BG.2);
        let accent_fg = Color::Rgb(ACCENT_PRIMARY.0, ACCENT_PRIMARY.1, ACCENT_PRIMARY.2);

        // Initially List is focused: role row has › + active_bg; sidebar has accent_fg only.
        let list_lines = state.render(80, 20);
        let all_row = &list_lines[0];
        let first_role_row = &list_lines[1];
        assert!(all_row.spans[0].content.starts_with("  All"));
        assert_eq!(all_row.spans[0].style.fg, Some(accent_fg));
        assert_eq!(all_row.spans[0].style.bg, None);
        assert!(first_role_row.spans[2].content.starts_with("› alpha"));
        assert_eq!(first_role_row.spans[2].style.fg, Some(accent_fg));
        assert_eq!(first_role_row.spans[2].style.bg, Some(active_bg));

        // Switch to Sidebar: sidebar row gets › + active_bg; role row has accent_fg only.
        key(&mut state, KeyCode::Tab);
        let sidebar_lines = state.render(80, 20);
        let all_row = &sidebar_lines[0];
        let first_role_row = &sidebar_lines[1];
        assert!(all_row.spans[0].content.starts_with("› All"));
        assert_eq!(all_row.spans[0].style.fg, Some(accent_fg));
        assert_eq!(all_row.spans[0].style.bg, Some(active_bg));
        assert!(first_role_row.spans[2].content.starts_with("  alpha"));
        assert_eq!(first_role_row.spans[2].style.fg, Some(accent_fg));
        assert_eq!(first_role_row.spans[2].style.bg, None);
    }

    #[test]
    fn roles_overlay_leading_slash_primes_search_without_filtering_builtin() {
        let mut state = RolesOverlayState::new(vec![
            role("reviewer", RoleSourceKind::BuiltIn),
            role("auditor", RoleSourceKind::Project),
        ]);
        // Typing leading `/` primes search without inserting `/` into query.
        key(&mut state, KeyCode::Char('/'));
        assert_eq!(state.query, "");
        assert_eq!(state.matches.len(), 2);
        // Typing a second `/` right after enters a literal `/`.
        key(&mut state, KeyCode::Char('/'));
        assert_eq!(state.query, "/");
        // Backspace back to empty clears `search_primed`, so another `/` primes again.
        key(&mut state, KeyCode::Backspace);
        assert_eq!(state.query, "");
        key(&mut state, KeyCode::Char('/'));
        assert_eq!(state.query, "");
        state.push_query_chars("rev".chars());
        assert_eq!(state.query, "rev");
        assert_eq!(state.selected_role().unwrap().name, "reviewer");
        // Mid-query `/` is preserved as literal.
        key(&mut state, KeyCode::Char('/'));
        assert_eq!(state.query, "rev/");
        // Esc clears query; second Esc closes.
        assert!(!key(&mut state, KeyCode::Esc));
        assert_eq!(state.query, "");
        // Pasting `/aud` strips leading `/`.
        state.push_query_chars("/aud".chars());
        assert_eq!(state.query, "aud");
        assert_eq!(state.selected_role().unwrap().name, "auditor");
        assert!(!key(&mut state, KeyCode::Esc));
        assert!(key(&mut state, KeyCode::Esc));
    }

    #[test]
    fn roles_overlay_home_end_and_detail_left_back() {
        let mut audit = role("audit", RoleSourceKind::Project);
        audit.description = "检查代码语义与行为。".repeat(8);
        let mut state = RolesOverlayState::new(vec![
            audit,
            role("build", RoleSourceKind::User),
            role("reviewer", RoleSourceKind::BuiltIn),
        ]);

        // List Home/End
        key(&mut state, KeyCode::End);
        assert_eq!(state.selected_role().unwrap().name, "reviewer");
        key(&mut state, KeyCode::Home);
        assert_eq!(state.selected_role().unwrap().name, "audit");

        // Detail Left returns to list; Home/End scroll detail
        key(&mut state, KeyCode::Enter);
        assert!(state.detail_scroll.is_some());
        key(&mut state, KeyCode::End);
        let bottom = display(&mut state, 40, 5);
        key(&mut state, KeyCode::Home);
        let top = display(&mut state, 40, 5);
        assert_ne!(bottom, top);
        key(&mut state, KeyCode::Left);
        assert!(state.detail_scroll.is_none());
        assert_eq!(state.focus, RolesFocus::List);

        // Sidebar Home/End
        key(&mut state, KeyCode::Left);
        key(&mut state, KeyCode::End);
        assert_eq!(category_label(state.category), "Built-in");
        key(&mut state, KeyCode::Home);
        assert_eq!(category_label(state.category), "All");
    }

    #[test]
    fn roles_overlay_click_and_pointer_aware_wheel() {
        let mut state = RolesOverlayState::new(vec![
            role("alpha", RoleSourceKind::Project),
            role("beta", RoleSourceKind::BuiltIn),
            role("gamma", RoleSourceKind::BuiltIn),
        ]);
        let _ = state.render_at(ThemePreference::Oscura, Rect::new(2, 3, 76, 16));

        // Click "Project" (row index 1 -> category 1) in wide sidebar.
        let project_rect = state
            .hits
            .category_hits
            .iter()
            .find(|(idx, _)| *idx == 1)
            .expect("Project hit")
            .1;
        assert!(state.handle_click(Position::new(project_rect.x + 1, project_rect.y)));
        assert_eq!(state.focus, RolesFocus::Sidebar);
        assert_eq!(category_label(state.category), "Project");

        // Click "All" back, then click second role "beta" in right list.
        let all_rect = state
            .hits
            .category_hits
            .iter()
            .find(|(idx, _)| *idx == 0)
            .expect("All hit")
            .1;
        assert!(state.handle_click(Position::new(all_rect.x + 1, all_rect.y)));
        let _ = state.render_at(ThemePreference::Oscura, Rect::new(2, 3, 76, 16));
        let beta_rect = state
            .hits
            .role_hits
            .iter()
            .find(|(idx, _)| *idx == 1)
            .expect("beta hit")
            .1;
        assert!(state.handle_click(Position::new(beta_rect.x + 1, beta_rect.y)));
        assert_eq!(state.focus, RolesFocus::List);
        assert_eq!(state.selected_role().unwrap().name, "beta");

        // Wheel over sidebar changes category even while List has focus.
        let sidebar_pos = Position::new(all_rect.x + 1, all_rect.y + 1);
        state.handle_wheel(Some(sidebar_pos), 1);
        assert_eq!(category_label(state.category), "Project");
        state.handle_wheel(Some(sidebar_pos), -1);
        assert_eq!(category_label(state.category), "All");

        // Wheel over list changes role selection even while Sidebar has focus.
        key(&mut state, KeyCode::Left);
        assert_eq!(state.focus, RolesFocus::Sidebar);
        let list_pos = Position::new(beta_rect.x + 1, beta_rect.y);
        state.handle_wheel(Some(list_pos), 1);
        assert_eq!(state.selected_role().unwrap().name, "beta");

        // Narrow layout Source header click cycles category.
        let _ = state.render_at(ThemePreference::Oscura, Rect::new(0, 0, 40, 12));
        let narrow_header = state.hits.sidebar_area.expect("narrow source header");
        assert!(state.handle_click(Position::new(narrow_header.x + 1, narrow_header.y)));
        assert_eq!(category_label(state.category), "Project");
    }
}
