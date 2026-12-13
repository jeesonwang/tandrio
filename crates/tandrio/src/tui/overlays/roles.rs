use agent::{PromptMode, RoleSourceKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use tools::{sanitize_display_text, ForkTurns};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::input_box::edit_window;
use crate::tui::modal_window::{
    render_modal_window, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;
use crate::tui::{ACCENT_PRIMARY, DIM, SELECT_BG};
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

pub(crate) struct RolesOverlayState {
    roles: Vec<RoleCatalogItem>,
    counts: [usize; CATEGORIES.len()],
    category: usize,
    query: String,
    matches: Vec<usize>,
    selected: usize,
    list_scroll: usize,
    detail_scroll: Option<usize>,
    page_rows: usize,
}

impl RolesOverlayState {
    pub(crate) fn new(mut roles: Vec<RoleCatalogItem>) -> Self {
        roles.sort_by(|a, b| a.name.cmp(&b.name));
        let counts = CATEGORIES.map(|kind| {
            kind.map_or(roles.len(), |kind| {
                roles.iter().filter(|role| role.source_kind == kind).count()
            })
        });
        let matches = (0..roles.len()).collect();
        Self {
            roles,
            counts,
            category: 0,
            query: String::new(),
            matches,
            selected: 0,
            list_scroll: 0,
            detail_scroll: None,
            page_rows: 0,
        }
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
            self.query
                .extend(chars.into_iter().filter(|ch| !ch.is_control()));
            self.update_matches();
        }
    }

    pub(crate) fn move_by(&mut self, delta: i32) {
        if let Some(offset) = self.detail_scroll.as_mut() {
            *offset = offset.saturating_add_signed(delta as isize);
        } else {
            self.selected = self
                .selected
                .saturating_add_signed(delta as isize)
                .min(self.matches.len().saturating_sub(1));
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
            KeyCode::Esc => {
                if self.detail_scroll.take().is_some() {
                    self.page_rows = 0;
                } else if self.query.is_empty() {
                    return true;
                } else {
                    self.query.clear();
                    self.update_matches();
                }
            }
            _ if self.detail_scroll.is_some() => {}
            KeyCode::Enter if key.modifiers.is_empty() && self.selected_role().is_some() => {
                self.detail_scroll = Some(0);
                self.page_rows = 0;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let backward =
                    key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                let step = if backward { CATEGORIES.len() - 1 } else { 1 };
                self.category = (self.category + step) % CATEGORIES.len();
                self.update_matches();
            }
            KeyCode::Backspace => {
                if let Some((at, _)) = self.query.grapheme_indices(true).next_back() {
                    self.query.truncate(at);
                    self.update_matches();
                }
            }
            KeyCode::Char(ch) => self.push_query_chars([ch]),
            _ => {}
        }
        false
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame<'_>, chrome: &mut ModalWindowState) {
        let shortcuts: &[&str] = if self.detail_scroll.is_some() {
            &["↑/↓ scroll", "PgUp/PgDn page", "Esc back"]
        } else {
            &[
                "↑/↓ select",
                "Tab source",
                "Enter details",
                "Esc clear/close",
            ]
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
        if let Some(areas) = render_modal_window(frame.buffer_mut(), area, chrome, &config) {
            let content = areas.content;
            let lines = self.render(content.width as usize, content.height as usize);
            frame.render_widget(Paragraph::new(lines), content);
        }
    }

    fn render(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        if let Some(offset) = self.detail_scroll {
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
            lines.push(Line::styled(
                truncate_ellipsis(
                    &format!(
                        "Source  {} {}",
                        category_label(self.category),
                        self.counts[self.category]
                    ),
                    width,
                ),
                accent_style(),
            ));
        }
        let list_width = width.saturating_sub(if wide { SIDEBAR_WIDTH } else { 0 });
        let search = format_search_row(&self.query, list_width);
        if height > lines.len() + 1 {
            lines.push(with_category(search, wide.then_some(0), self));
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
        for row in 0..list_rows {
            let index = self.list_scroll + row;
            let mut entry = self.matches.get(index).map_or_else(Line::default, |&role| {
                role_row(&self.roles[role], list_width, index == self.selected)
            });
            if self.matches.is_empty() && row == 0 {
                entry = styled_row(empty_message, list_width);
            }
            lines.push(with_category(entry, wide.then_some(row + 1), self));
        }
        if summary_rows > 0 {
            lines.push(Line::styled("─".repeat(width), dim_style()));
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

fn dim_style() -> Style {
    Style::default().fg(Color::Rgb(DIM.0, DIM.1, DIM.2))
}

fn accent_style() -> Style {
    Style::default().fg(Color::Rgb(
        ACCENT_PRIMARY.0,
        ACCENT_PRIMARY.1,
        ACCENT_PRIMARY.2,
    ))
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
    mut line: Line<'static>,
    category: Option<usize>,
    state: &RolesOverlayState,
) -> Line<'static> {
    if let Some(index) = category {
        let mut sidebar = " ".repeat(SIDEBAR_WIDTH - 2);
        let mut style = dim_style();
        if let Some(count) = state.counts.get(index) {
            sidebar = format!("{:<10} {:>4}", category_label(index), count);
            if index == state.category {
                style = accent_style();
            }
        }
        line.spans.splice(
            0..0,
            [
                Span::styled(sidebar, style),
                Span::styled(" │", dim_style()),
            ],
        );
    }
    line
}

fn role_row(role: &RoleCatalogItem, width: usize, selected: bool) -> Line<'static> {
    let source = RoleCatalogItem::source_label(role.source_kind);
    let name = sanitize_display_text(&role.name);
    let prefix = if selected { "› " } else { "  " };
    let style = if selected {
        accent_style().bg(Color::Rgb(SELECT_BG.0, SELECT_BG.1, SELECT_BG.2))
    } else {
        Style::default()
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
        Span::styled(source, dim_style()),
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
        let names: Vec<_> = state.roles.iter().map(|role| role.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "epsilon", "gamma", "zeta"]);
        let lines = display(&mut state, 80, 20);
        assert!(lines
            .iter()
            .any(|row| row.contains("Project") && row.contains("alpha")));
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.selected_role().unwrap().name, "alpha");
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.selected_role().unwrap().name, "gamma");
        state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), 5);
        assert_eq!(state.selected_role().unwrap().name, "alpha");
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
        state.push_query_chars("a".chars());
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
}
