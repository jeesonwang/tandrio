use ratatui::text::Line;

use super::super::card::ScreenLayout;
use super::super::slash::SlashEntryView;
use super::*;

pub(super) struct CardPresentation {
    pub(super) layout: Option<CardLayout>,
    pub(super) title: String,
    pub(super) header_lines: Vec<String>,
    pub(super) body_lines: Vec<Line<'static>>,
    pub(super) footer_lines: Vec<Line<'static>>,
    pub(super) selected: Option<usize>,
    pub(super) hovered: Option<usize>,
    pub(super) is_permission: bool,
    pub(super) scrollbar: Option<(usize, usize)>,
}

impl TuiView {
    pub(super) fn prepare_card(
        &mut self,
        screen: &ScreenLayout,
        inner_w: usize,
        slash_open: bool,
        slash_entries: &[SlashEntryView],
        mention_open: bool,
        mention_hits: &[(String, Vec<usize>)],
    ) -> CardPresentation {
        let mut card_layout = None;
        let mut card_title = String::new();
        let mut card_header_lines = Vec::new();
        let mut card_body_lines = Vec::new();
        let mut card_footer_lines = Vec::new();
        let mut card_selected = None;
        let mut card_hovered = None;
        let mut card_is_permission = false;
        let mut card_scrollbar = None;
        if self.permission.is_some() && screen.card.height > 0 {
            let perm_inner = permission_content_width(screen.card.width as usize);
            let body_scroll = self
                .permission
                .as_ref()
                .map(|state| {
                    card_title = permission_title(screen.card.width).to_string();
                    card_header_lines = vec![state.header_tool_line()];
                    card_body_lines = permission_overlay::body_rows(state, perm_inner);
                    card_selected = Some(state.selected);
                    card_hovered = state.hovered;
                    state.body_scroll
                })
                .unwrap_or(0);
            let layout = layout_permission_card(
                screen.card,
                2,
                card_body_lines.len(),
                PERMISSION_CHOICES.len() as u16,
                body_scroll,
                card_selected.unwrap_or(0),
            );
            if let Some(state) = self.permission.as_mut() {
                let vis = layout.body.height as usize;
                let max = card_body_lines.len().saturating_sub(vis);
                state.body_scroll = state.body_scroll.min(max);
            }
            card_is_permission = true;
            card_layout = Some(layout);
        } else if let Some(overlay) = self
            .overlays
            .delete
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            card_title = delete_overlay::title().to_string();
            card_body_lines = delete_overlay::render(overlay, inner_w);
            let vis = layout_card(screen.card, 0, card_body_lines.len(), 0, 0)
                .body
                .height as usize;
            let scroll = selected.saturating_add(1).saturating_sub(vis.max(1));
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = Some(selected);
        } else if let Some(overlay) = self
            .overlays
            .rewind
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected();
            let n = overlay.row_count();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = rewind_overlay::title(overlay, inner_w);
            card_body_lines = rewind_overlay::render(
                overlay,
                content_w,
                self.overlays.rewind_background_warning.as_deref(),
            );
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = Some(selected);
        } else if let Some(overlay) = self
            .overlays
            .copy
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = overlay.items.len();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Copy".to_string();
            card_body_lines = copy_overlay::render(overlay, content_w);
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!overlay.items.is_empty()).then_some(selected);
        } else if let Some(overlay) = self
            .overlays
            .status
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            if overlay.expanded {
                card_title = overlay
                    .lines
                    .get(overlay.selected)
                    .map(|(label, _)| format!("Status · {label}"))
                    .unwrap_or_else(|| "Status".into());
                let content_w = inner_w.saturating_sub(1);
                card_body_lines = status_overlay::detail_lines(overlay, content_w);
                let visible = layout_card(screen.card, 0, card_body_lines.len(), 0, 0)
                    .body
                    .height as usize;
                let scroll = overlay
                    .detail_scroll
                    .min(card_body_lines.len().saturating_sub(visible));
                if let Some(state) = self.overlays.status.as_mut() {
                    state.detail_scroll = scroll;
                }
                card_scrollbar = scrollbar_thumb(scroll, card_body_lines.len(), visible);
                card_layout = Some(layout_card(
                    screen.card,
                    0,
                    card_body_lines.len(),
                    0,
                    scroll,
                ));
            } else {
                let selected = overlay.selected;
                let n = overlay.lines.len();
                let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
                let content_w = inner_w.saturating_sub(usize::from(n > vis));
                card_title = "Status".to_string();
                card_body_lines = status_overlay::render(overlay, content_w);
                let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
                let vis = probe.body.height as usize;
                let scroll = if vis > 0 && selected >= vis {
                    selected.saturating_add(1).saturating_sub(vis)
                } else {
                    0
                };
                card_scrollbar = scrollbar_thumb(scroll, n, vis);
                card_layout = Some(layout_card(
                    screen.card,
                    0,
                    card_body_lines.len(),
                    0,
                    scroll,
                ));
                card_selected = (!overlay.lines.is_empty()).then_some(selected);
            }
        } else if self.overlays.subagents.is_some() && screen.card.height > 0 {
            let lines = subagents_overlay::render_rows(&self.subagents, inner_w.max(1));
            let state = self.overlays.subagents.as_ref().expect("subagents state");
            let selected = state.selected;
            let invalidated = state.selection_invalidated;
            let footer_rows = u16::from(invalidated);
            let n = lines.len();
            let vis = layout_card(screen.card, 0, n, footer_rows, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            let lines = if content_w == inner_w {
                lines
            } else {
                subagents_overlay::render_rows(&self.subagents, content_w.max(1))
            };
            let n = lines.len();
            card_title = "Subagents".to_string();
            card_body_lines = lines;
            if invalidated {
                card_footer_lines = vec![Line::from(Span::styled(
                    truncate_ellipsis("Selection removed · press ↑/↓ to select", content_w.max(1)),
                    Style::default().fg(rgb(DIM)),
                ))];
            }
            let probe = layout_card(screen.card, 0, card_body_lines.len(), footer_rows, 0);
            let vis = probe.body.height as usize;
            let scroll = if !invalidated && !self.subagents.is_empty() && vis > 0 && selected >= vis
            {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                footer_rows,
                scroll,
            ));
            card_selected = (!invalidated && !self.subagents.is_empty() && n > 0)
                .then_some(selected.min(n.saturating_sub(1)));
        } else if self.overlays.agents_placeholder && screen.card.height > 0 {
            card_title = "Agents".to_string();
            card_body_lines = vec![Line::from(Span::styled(
                truncate_ellipsis("Agent roles catalog", inner_w.max(1)),
                Style::default().fg(rgb(DIM)),
            ))];
            card_layout = Some(layout_card(screen.card, 0, card_body_lines.len(), 0, 0));
            card_selected = None;
        } else if let Some(overlay) = self
            .overlays
            .model
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = overlay.entries.len();
            let footer_rows = if n == 0 {
                0
            } else {
                model_overlay::NAME_FOOTER_ROWS
            };
            let vis = layout_card(screen.card, 0, n, footer_rows, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Model".to_string();
            card_body_lines = model_overlay::render(overlay, content_w);
            card_footer_lines = model_overlay::name_footer(overlay, content_w);
            let probe = layout_card(screen.card, 0, n, footer_rows, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(screen.card, 0, n, footer_rows, scroll));
            card_selected = (!overlay.entries.is_empty()).then_some(selected);
        } else if let Some(overlay) = self
            .overlays
            .effort
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = overlay.levels.len();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Effort".to_string();
            card_body_lines = effort_overlay::render(overlay, content_w);
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!overlay.levels.is_empty()).then_some(selected);
        } else if let Some(overlay) = self
            .overlays
            .fork
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            card_title = match overlay
                .title
                .as_deref()
                .and_then(crate::input::sanitize_fork_title)
            {
                Some(title) => format!("Fork session · {title}"),
                None => "Fork session".to_string(),
            };
            card_body_lines = fork_overlay::render(inner_w);
            let n = card_body_lines.len();
            card_layout = Some(layout_card(screen.card, 0, n, 0, 0));
            card_selected = Some(selected);
        } else if let Some(overlay) = self
            .overlays
            .rename
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let layout = layout_card(screen.card, 0, 1, 0, 0);
            card_title = "Rename".to_string();
            card_body_lines = rename_overlay::render(overlay, layout.body.width as usize);
            card_layout = Some(layout);
            card_selected = Some(0);
        } else if slash_open && screen.card.height > 0 {
            let n = slash_entries.len();
            let selected = self.input.slash_index();
            let show_help = screen.mode != LayoutMode::SlashTiny;
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Commands".to_string();
            card_body_lines = slash_entries
                .iter()
                .enumerate()
                .map(|(i, entry)| {
                    slash_row(
                        entry.command(),
                        entry.help(),
                        i == selected,
                        content_w,
                        show_help,
                        self.input.buffer(),
                    )
                })
                .collect();
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = Some(selected);
        } else if mention_open && screen.card.height > 0 {
            let n = mention_hits.len();
            let selected = self.input.mention_index(n);
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Files".to_string();
            card_body_lines = if mention_hits.is_empty() {
                vec![Line::from(Span::styled(
                    "no files",
                    Style::default().fg(rgb(DIM)),
                ))]
            } else {
                mention_hits
                    .iter()
                    .enumerate()
                    .map(|(i, (path, indices))| {
                        mention_row(path, indices, i == selected, content_w)
                    })
                    .collect()
            };
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && n > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!mention_hits.is_empty()).then_some(selected);
        }

        CardPresentation {
            layout: card_layout,
            title: card_title,
            header_lines: card_header_lines,
            body_lines: card_body_lines,
            footer_lines: card_footer_lines,
            selected: card_selected,
            hovered: card_hovered,
            is_permission: card_is_permission,
            scrollbar: card_scrollbar,
        }
    }
}
