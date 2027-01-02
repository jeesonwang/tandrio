use ratatui::text::Line;

use super::super::card::{CardPresentation, ScreenLayout, SELECTED_MARKER};
use super::super::slash::SlashEntryView;
use super::*;

// Confirmation shortcuts and mouse selection share the painted action row.
// A radio marker or a clipped label alone cannot identify the operation.
fn require_action_label(layout: &mut CardLayout, width: usize, label: &str) {
    if width < SELECTED_MARKER.width() + label.width() {
        layout.row_hits.retain(|(index, _)| *index != 0);
    }
}

impl TuiView {
    pub(super) fn prepare_card(
        &mut self,
        screen: &ScreenLayout,
        inner_w: usize,
        slash_open: bool,
        slash_entries: &[SlashEntryView],
        mention_open: bool,
        review_blocked: bool,
    ) -> CardPresentation {
        let colors = self.theme.colors();
        // Keep selection visible without color and separate it from the active
        // setting. Confirmation cards and completions have their own markers.
        let mut cursor_gutter = self.overlays.copy.is_some()
            || self.overlays.effort.is_some()
            || self.overlays.permissions.is_some()
            || (self.overlays.fork.is_some() && screen.card.height >= 3)
            || self.overlays.subagents.is_some()
            || self
                .overlays
                .prompt_history
                .as_ref()
                .is_some_and(|h| h.match_count() > 0)
            || matches!(self.overlays.rewind, Some(RewindState::Picker { .. }));
        let inner_w = if cursor_gutter {
            inner_w.saturating_sub(2)
        } else {
            inner_w
        };
        let mut card_layout = None;
        let mut card_title = String::new();
        let mut card_header_lines = Vec::new();
        let mut card_body_lines = Vec::new();
        let mut card_footer_lines = Vec::new();
        let mut card_permission_footer_rows = Vec::new();
        let mut card_selected = None;
        let mut card_is_permission = false;
        let mut rename_cursor_col = None;
        let mut body_cursor_pos = None;
        let mut search_query = None;
        let mut card_scrollbar = None;
        if let Some(state) = self.permission.as_ref().filter(|_| screen.card.height > 0) {
            let perm_inner = permission_content_width(screen.card.width as usize);
            card_header_lines = vec![state.header_tool_line()];
            card_body_lines = permission_overlay::body_rows(self.theme, state, perm_inner);
            card_permission_footer_rows = state.footer_rows(self.theme, perm_inner, review_blocked);
            let footer_owners: Vec<usize> = card_permission_footer_rows
                .iter()
                .map(|row| row.option_index)
                .collect();
            let layout_selected = if state.guidance_active {
                1
            } else {
                state.selected
            };
            card_selected = Some(state.selected);
            let layout = layout_permission_card(
                screen.card,
                card_body_lines.len(),
                &footer_owners,
                state.body_scroll,
                layout_selected,
                !state.guidance_active,
            );
            if let Some(state) = self.permission.as_mut() {
                let vis = layout.body.height as usize;
                let max = card_body_lines.len().saturating_sub(vis);
                state.body_scroll = state.body_scroll.min(max);
            }
            card_is_permission = true;
            card_layout = Some(layout);
        } else if let Some(state) = self.question.as_ref().filter(|_| screen.card.height > 0) {
            let max_header_rows = screen.card.height.saturating_sub(4).min(4) as usize;
            let (header_lines, question_in_body) =
                state.header_lines_capped(inner_w, max_header_rows);
            let header_rows = header_lines.len() as u16;
            let footer_rows = 1u16;
            let probe = layout_card_with_max_body(
                screen.card,
                header_rows,
                MAX_QUESTION_BODY_ROWS,
                footer_rows,
                0,
                MAX_QUESTION_BODY_ROWS,
            );
            let vis_guess = probe.body.height as usize;
            let (probe_lines, probe_focused, probe_cursor) =
                state.render_body_with_question(self.theme, inner_w, question_in_body);
            let content_w = inner_w.saturating_sub(usize::from(probe_lines.len() > vis_guess));
            let (lines, focused_row, other_cursor) = if content_w == inner_w {
                (probe_lines, probe_focused, probe_cursor)
            } else {
                state.render_body_with_question(self.theme, content_w, question_in_body)
            };
            let n = lines.len();
            let vis = layout_card_with_max_body(
                screen.card,
                header_rows,
                n,
                footer_rows,
                0,
                MAX_QUESTION_BODY_ROWS,
            )
            .body
            .height as usize;
            let scroll = if vis > 0 && focused_row >= vis {
                focused_row.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            let layout = layout_card_with_max_body(
                screen.card,
                header_rows,
                n,
                footer_rows,
                scroll,
                MAX_QUESTION_BODY_ROWS,
            );
            card_title = state.title();
            card_header_lines = header_lines;
            card_body_lines = lines;
            card_footer_lines = vec![state.footer_line(self.theme, inner_w)];
            card_scrollbar = scrollbar_thumb(scroll, n, layout.body.height as usize);
            if let Some((abs_row, col)) = other_cursor {
                if layout.visible_body.contains(&abs_row) {
                    body_cursor_pos = Some(((abs_row - layout.visible_body.start) as u16, col));
                }
            }
            card_layout = Some(layout);
        } else if let Some(overlay) = self
            .overlays
            .session_confirm
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            card_title = overlay.title().to_string();
            card_body_lines = session_confirm_overlay::render(self.theme, overlay, inner_w);
            let vis = layout_card(screen.card, 0, card_body_lines.len(), 0, 0)
                .body
                .height as usize;
            let scroll = selected.saturating_add(1).saturating_sub(vis.max(1));
            let mut layout = layout_card(screen.card, 0, card_body_lines.len(), 0, scroll);
            require_action_label(&mut layout, inner_w, overlay.label());
            card_layout = Some(layout);
            card_selected = Some(selected);
        } else if let Some(overlay) = self
            .overlays
            .rewind
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let warning = self.overlays.rewind_warning();
            let warning_rows =
                usize::from(matches!(overlay, RewindState::Confirm { .. }) && warning.is_some());
            let selected = overlay.selected() + warning_rows;
            let n = overlay.row_count() + warning_rows;
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = match (overlay, warning) {
                (RewindState::Picker { .. }, Some(message)) => {
                    truncate_ellipsis(&format!("Rewind · {message}"), inner_w)
                }
                _ => rewind_overlay::title(overlay, inner_w),
            };
            card_body_lines = rewind_overlay::render(self.theme, overlay, content_w, warning);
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
            if let Some(layout) = &mut card_layout {
                // The background-task warning is not a selectable option.
                layout.row_hits.retain_mut(|(index, _)| {
                    if *index < warning_rows {
                        return false;
                    }
                    *index -= warning_rows;
                    true
                });
                if matches!(overlay, RewindState::Confirm { .. }) {
                    require_action_label(layout, content_w, rewind_overlay::ACTION_LABEL);
                    if warning.is_some_and(|text| {
                        !layout.visible_body.contains(&0) || text.width() > content_w
                    }) {
                        layout.row_hits.retain(|(index, _)| *index != 0);
                    }
                }
            }
            // A live task can change the warning while this target stays open.
            // The next successful paint must arm confirmation afresh.
            if let Some(RewindState::Confirm {
                paint,
                presented_warning,
                ..
            }) = self.overlays.rewind.as_mut()
            {
                if *presented_warning != warning {
                    *paint = Default::default();
                    *presented_warning = warning;
                }
            }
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
            card_body_lines = copy_overlay::render(self.theme, overlay, content_w);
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
        } else if let Some(state) = self
            .overlays
            .subagents
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let lines = subagents_overlay::render_rows(self.theme, &self.subagents, inner_w.max(1));
            let selected = state.selected;
            let invalidated = state.selection_invalidated;
            let footer_rows = u16::from(invalidated);
            let n = lines.len();
            let vis = layout_card(screen.card, 0, n, footer_rows, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            let lines = if content_w == inner_w {
                lines
            } else {
                subagents_overlay::render_rows(self.theme, &self.subagents, content_w.max(1))
            };
            let n = lines.len();
            card_title = "Subagents".to_string();
            if !invalidated && self.subagent_view_stack.is_empty() {
                if let Some(id) = state.selected_session_id.as_deref().filter(|id| {
                    uuid::Uuid::try_parse(id).is_ok()
                        && self.subagents.iter().any(|agent| {
                            agent.session_id == *id
                                && agent.status == tools::AgentStatus::Completed
                                && agent.resident
                        })
                }) {
                    card_title.push_str(" · ");
                    card_title.push_str(id);
                }
            }
            card_body_lines = lines;
            if invalidated {
                card_footer_lines = vec![Line::from(Span::styled(
                    truncate_ellipsis("Selection removed · press ↑/↓ to select", content_w.max(1)),
                    Style::default().fg(rgb(colors.dim)),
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
            card_body_lines = effort_overlay::render(self.theme, overlay, content_w);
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
            .permissions
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = permissions_overlay::PERMISSION_CHOICES.len();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            if content_w < permissions_overlay::MIN_ROW_WIDTH || vis == 0 {
                cursor_gutter = false;
                let mut layout = layout_card(screen.card, 0, 1, 0, 0);
                let hint = if layout.body.width >= 6 {
                    "Resize"
                } else {
                    "Esc"
                };
                card_body_lines = vec![Line::from(hint)];
                layout.row_hits.clear();
                card_layout = Some(layout);
            } else {
                card_title = "Permissions".to_string();
                card_body_lines = permissions_overlay::render(self.theme, overlay, content_w);
                let scroll = (selected + 1).saturating_sub(vis);
                card_scrollbar = scrollbar_thumb(scroll, n, vis);
                card_layout = Some(layout_card(screen.card, 0, n, 0, scroll));
                card_selected = Some(selected);
            }
        } else if let Some(overlay) = self
            .overlays
            .fork
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            card_title = overlay.card_title(inner_w);
            let (lines, layout, selected) =
                fork_overlay::render(self.theme, overlay, inner_w, screen.card);
            card_body_lines = lines;
            card_layout = Some(layout);
            card_selected = selected;
        } else if let Some(overlay) = self
            .overlays
            .rename
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let layout = layout_card(screen.card, 0, 1, 0, 0);
            card_title = "Rename".to_string();
            let (row, col) = rename_overlay::edit_row(
                self.theme,
                overlay,
                layout.body.width as usize,
                screen.card.height < 3,
            );
            card_body_lines = vec![row];
            rename_cursor_col = Some(col);
            card_layout = Some(layout);
            card_selected = Some(0);
        } else if let Some(history) = self
            .overlays
            .prompt_history
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let header_rows = prompt_history_overlay::SEARCH_HEADER_ROWS;
            let n = history.match_count();
            let body_rows = n.max(1);
            let vis = layout_card(screen.card, header_rows, body_rows, 0, 0)
                .body
                .height as usize;
            crate::tui::modal_list::ensure_visible(&mut self.overlays.modal_list, n, vis);
            let scroll = self.overlays.modal_list.scroll;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "History".to_string();
            card_body_lines =
                history.render_card_rows(self.theme, &self.overlays.modal_list, content_w);
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                header_rows,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (n > 0).then_some(self.overlays.modal_list.selected);
            search_query = Some(self.overlays.modal_list.query.clone());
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
                        self.theme,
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
            let n = self.mention_hits.len();
            let selected = self.input.mention_index(n);
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Files".to_string();
            card_body_lines = if self.mention_hits.is_empty() {
                let label = if self.mention_searching {
                    "Searching…"
                } else {
                    "No matching files"
                };
                vec![Line::from(Span::styled(
                    label,
                    Style::default().fg(rgb(colors.dim)),
                ))]
            } else {
                self.mention_hits
                    .iter()
                    .enumerate()
                    .map(|(i, hit)| {
                        mention_row(
                            self.theme,
                            &hit.path,
                            &hit.indices,
                            i == selected,
                            content_w,
                        )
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
            card_selected = (!self.mention_hits.is_empty()).then_some(selected);
        }

        if cursor_gutter && !card_is_permission {
            for (index, line) in card_body_lines.iter_mut().enumerate() {
                let marker = if Some(index) == card_selected {
                    "› "
                } else {
                    "  "
                };
                line.spans
                    .insert(0, Span::styled(marker, Style::default().fg(rgb(colors.fg))));
            }
        }
        CardPresentation {
            layout: card_layout,
            title: card_title,
            header_lines: card_header_lines,
            body_lines: card_body_lines,
            footer_lines: card_footer_lines,
            permission_footer_rows: card_permission_footer_rows,
            selected: card_selected,
            is_permission: card_is_permission,
            rename_cursor_col,
            body_cursor_pos,
            search_query,
            scrollbar: card_scrollbar,
        }
    }
}
