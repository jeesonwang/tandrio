use super::cards::CardPresentation;
use super::frame_commit::FrameCommit;
use super::queue::QueuePresentation;
use super::*;

impl TuiView {
    fn prepare_follow_cue(&self, area: Rect) -> (Option<Line<'static>>, Rect) {
        let width = area.width as usize;
        let Some(label) = follow_cue_label(self.new_output, width) else {
            return (None, Rect::default());
        };
        let used = UnicodeWidthStr::width(label) as u16;
        let left = area.width.saturating_sub(used) / 2;
        let button = Rect::new(area.x.saturating_add(left), area.y, used, 1);
        let hovered = self
            .pointer_position
            .is_some_and(|point| button.contains(point));
        let line = centered_label_line(label, width, follow_cue_style(self.theme, hovered));
        (Some(line), button)
    }

    pub(super) fn draw_at(&mut self, now: Instant) -> io::Result<()> {
        self.poll_branch(now);
        self.draw_frame(now)
    }

    pub(super) fn draw_frame(&mut self, now: Instant) -> io::Result<()> {
        if let Ok(size) = self.terminal.size() {
            self.width = size.width;
            self.height = size.height;
        }
        self.consume_subagent_open_request();
        self.sync_queue_card_slot();
        let width = self.content_cols();
        self.sync_scrollback();
        if !self.follow {
            if let Some(anchor) = self.anchor {
                self.scroll = self.scrollback.resolve(&self.transcript, &anchor);
            }
        }
        self.sync_mention_list();
        let slash_open = self.slash_card_open();
        let mention_open = self.mention_card_open();
        let slash_entries = if slash_open {
            slash_matches_with(self.input.buffer(), &self.skill_slash)
        } else {
            Vec::new()
        };
        let mention_hits: Vec<(String, Vec<usize>)> = if mention_open {
            self.ranked_mentions()
                .into_iter()
                .map(|hit| (hit.path.to_string(), hit.indices))
                .collect()
        } else {
            Vec::new()
        };
        let mention_rows = if mention_open {
            mention_hits.len().max(1)
        } else {
            0
        };
        let OverlayLayout {
            copy_rows,
            status_rows,
            model_rows,
            effort_rows,
            rename_rows,
            rewind_rows,
            delete_rows,
        } = self.overlays.layout();
        let inner_w = width.saturating_sub(2);
        let agents_rows = if self.overlays.agents.is_some() {
            subagents_overlay::render_lines(&self.subagents, inner_w.max(1)).len()
        } else {
            0
        };
        let permission_footer_lines = if self.permission.is_some() {
            PERMISSION_CHOICES.len() as u16
        } else {
            1
        };
        let permission_body_lines = self
            .permission
            .as_ref()
            .map(|state| {
                permission_overlay::body_rows(state, permission_content_width(width)).len()
            })
            .unwrap_or(0);
        let buffer = self.input.buffer().to_string();
        let cursor = self.input.cursor().min(buffer.len());
        let ghost = if slash_open {
            self.input
                .selected_slash()
                .map(|entry| slash_ghost(&buffer, entry.command(), entry.ghost()))
                .unwrap_or_default()
        } else {
            slash_argument_ghost(&buffer, cursor)
        };
        let estimated = layout_input(
            &buffer,
            cursor,
            width.saturating_sub(2),
            6,
            &ghost,
            &self.input.file_ref_ranges(),
            self.input.slash_paint_range(),
            &self.input.image_ranges(),
        );
        let status_line = self
            .turn_status
            .line_for_theme(now, width, self.used_tokens, self.theme);
        let cue_active = self.follow_cue_active() && self.subagent_view.is_none();
        let modal_toast = self.modal_toast_reserved();
        let overlay_area = Rect::new(0, 0, self.width, self.overlay_view_height());
        let mut screen = allocate_screen(LayoutRequest {
            width: self.width.max(1),
            height: overlay_area.height,
            permission: self.permission.is_some(),
            permission_body_lines,
            permission_footer_lines,
            slash_rows: slash_entries
                .len()
                .max(rewind_rows)
                .max(delete_rows)
                .max(copy_rows)
                .max(status_rows)
                .max(agents_rows)
                .max(model_rows)
                .max(effort_rows)
                .max(rename_rows)
                .max(mention_rows),
            input_completion: slash_open || mention_open,
            card_footer_rows: self
                .overlays
                .model
                .as_ref()
                .filter(|state| !state.entries.is_empty())
                .map(|_| model_overlay::NAME_FOOTER_ROWS)
                .unwrap_or(0),
            confirmation: false,
            cue: cue_active && !self.card_slot_occupied(),
            toast: self.toast.is_some() && !modal_toast,
            toast_urgent: self.toast.as_ref().is_some_and(Toast::urgent),
            status: status_line.is_some(),
            todo_list_rows: self.todo_list_row_budget(),
            queue_list_rows: self.overlays.queue_list_rows(self.queued.len()),
            queue_focused: self.overlays.queue_focused(),
            input_content_rows: estimated.lines.len() as u16,
            rail_cols: 0,
        });
        if modal_toast {
            screen.toast = Rect::new(screen.input.x, overlay_area.bottom(), screen.input.width, 1);
        }
        let mut card_screen = screen.clone();
        if self.centered_card_open() {
            let (card_width, _) = super::super::modal_window::compute_modal_dims(
                overlay_area,
                &super::super::modal_window::ModalSizing::large(),
            );
            let card_height = screen.card.height.min(overlay_area.height);
            card_screen.card = Rect::new(
                overlay_area.x + overlay_area.width.saturating_sub(card_width) / 2,
                overlay_area.y + overlay_area.height.saturating_sub(card_height) / 2,
                card_width,
                card_height,
            );
        }
        // Keep the pending diff in the uncovered transcript viewport.
        if self
            .permission
            .as_ref()
            .is_some_and(|state| state.edit_preview)
            && screen.card.y >= screen.transcript.y
        {
            screen.transcript.height = screen.card.y.saturating_sub(screen.transcript.y);
        }
        self.geometry.input_area = screen.input;
        self.geometry.queue_list_area = screen.queue_list;
        self.geometry.todo_list_area = screen.todo_list;
        let cue_visible = screen.cue.height > 0 && cue_active && self.can_show_follow_cue();
        let footer_status_line = if screen.footer.height >= 2 {
            Some(self.prepare_status_line(width))
        } else {
            None
        };
        let permission_text = super::super::permission_label(self.bypass, self.accept_edits);
        let permission_style = permission_label_style(self.bypass, self.accept_edits);
        let toast_line = self
            .toast
            .as_ref()
            .map(|toast| paint_toast(&truncate_cols(&toast.text, width), toast.kind));
        let (cue_line, cue_button) = if cue_visible {
            self.prepare_follow_cue(screen.cue)
        } else {
            (None, Rect::default())
        };
        let max_input_rows = screen.input.height.saturating_sub(2).clamp(1, 6) as usize;
        let input_inner = if screen.input.height >= 2 {
            screen.input.width.saturating_sub(2) as usize
        } else {
            screen.input.width.max(1) as usize
        };
        let input_layout = layout_input(
            &buffer,
            cursor,
            input_inner,
            max_input_rows,
            &ghost,
            &self.input.file_ref_ranges(),
            self.input.slash_paint_range(),
            &self.input.image_ranges(),
        );
        let follow = self.follow;
        let scroll = self.scroll;
        let page = screen.transcript.height;
        let total = self.scrollback.total_lines();
        let max_off = total.saturating_sub(page as usize);
        let follow_off = self.scrollback.follow_offset(page as usize);
        let offset = if follow {
            follow_off
        } else {
            scroll.min(max_off)
        };
        let child_open = self.subagent_view.is_some();
        let mut transcript_lines = if child_open && page > 0 {
            self.child_transcript_lines(page as usize, width)
        } else if page > 0 {
            self.visible_transcript_lines(offset, page as usize)
        } else {
            Vec::new()
        };
        if !child_open {
            while transcript_lines.len() < page as usize {
                transcript_lines.push(pad_line_to_width(Line::default(), width));
            }
        }
        let selection_highlights = if child_open {
            Vec::new()
        } else {
            self.selection_highlights(offset, page as usize)
        };
        let permission_selection_highlights = permission_overlay::selection_highlights(self);

        let CardPresentation {
            layout: card_layout,
            title: card_title,
            header_lines: card_header_lines,
            body_lines: card_body_lines,
            footer_lines: card_footer_lines,
            selected: card_selected,
            hovered: card_hovered,
            is_permission: card_is_permission,
            scrollbar: card_scrollbar,
        } = self.prepare_card(
            &card_screen,
            card_screen.card.width.saturating_sub(2) as usize,
            slash_open,
            &slash_entries,
            mention_open,
            &mention_hits,
        );

        let QueuePresentation {
            lines: queue_list_lines,
            row_hits: queue_row_hits,
        } = self.prepare_queue_list(&screen);
        self.geometry.row_hits = queue_row_hits;
        let action_line = if screen.footer.height > 0 {
            Some(self.prepare_action_line(width, slash_open, mention_open))
        } else {
            None
        };

        let overlay: Vec<Line<'static>> = Vec::new();
        let input_focused = self.composer_has_focus();
        let input_lines = input_layout.lines;
        let cursor_row = input_layout.cursor_row;
        let cursor_col = input_layout.cursor_col;
        debug_assert!(screen.heights_sum() <= self.height);
        let permission_resize_needed =
            self.permission.is_some() && !permission_overlay::context_visible(self);
        let draw_card = card_layout.clone();
        let rename_cursor_col = self.overlays.rename.as_ref().map(|overlay| {
            let width = draw_card
                .as_ref()
                .map(|c| c.body.width as usize)
                .unwrap_or(0);
            rename_overlay::cursor_col(overlay, width)
        });
        let draw_scrollbar = card_scrollbar;
        let draw_status = if screen.status.height > 0 {
            status_line
        } else {
            None
        };
        let draw_toast = if screen.toast.height > 0 {
            toast_line
        } else {
            None
        };
        let box_cells = if child_open {
            Vec::new()
        } else {
            self.message_selection_box_cells(offset, page as usize, screen.transcript)
        };
        let mut chrome = std::mem::take(&mut self.overlays.modal_chrome);
        chrome.pointer_position = self.pointer_position;
        chrome.available_area = Some(overlay_area);
        let mut modal_list = std::mem::take(&mut self.overlays.modal_list);
        let mut modal_row_hits = Vec::new();
        let help_session = self
            .overlays
            .help
            .as_ref()
            .map(|state| state.session_id.clone());
        let draw_help = help_session.is_some() && self.permission.is_none();
        let settings_snapshot = self.overlays.settings.clone();
        let draw_settings = settings_snapshot.is_some() && self.permission.is_none();
        let skills_state = self.overlays.skills.clone();
        let draw_skills = skills_state.is_some() && self.permission.is_none();
        let skills_cwd = self.cwd.clone();
        let skills_home = dirs::home_dir();
        let mcps_state = self.overlays.mcps.clone();
        let draw_mcps = mcps_state.is_some() && self.permission.is_none();
        if let Some(picker) = self.overlays.resume.as_mut() {
            if let Some(path) = picker.expanded.clone() {
                picker.load_transcript(&path);
            }
        }
        let resume_state = self.overlays.resume.clone();
        let draw_resume = resume_state.is_some() && self.permission.is_none();
        let resume_cwd = self.cwd.clone();
        let resume_home = dirs::home_dir();
        let resume_now = SystemTime::now();
        let theme = self.theme;
        if !self.todo_hidden && !self.todo_scroll_manual && screen.todo_list.height > 0 {
            let current = self
                .todos
                .iter()
                .position(|item| item.status == tools::TodoStatus::InProgress)
                .unwrap_or(0);
            self.todo_scroll = clamp_todo_scroll_in(
                self.todos.len(),
                visible_todo_count(screen.todo_list.height),
                current,
            );
        }
        let palette = todo_palette(theme);
        let todo_lines = if screen.todo_list.height == 0 {
            Vec::new()
        } else if self.todo_hidden {
            render_todo_summary(&self.todos, screen.todo_list.width as usize, palette)
        } else {
            render_todo_list_in(&self.todos, screen.todo_list, palette, self.todo_scroll)
        };

        let draw_result = self.terminal.draw({
            let chrome = &mut chrome;
            let modal_list = &mut modal_list;
            let modal_row_hits = &mut modal_row_hits;
            move |f| {
                let area = f.area();
                let paint = theme_paint(theme);
                let clear_bg = match paint.screen_bg {
                    Some(color) => rgb(color),
                    None => Color::Reset,
                };
                let clear_fg = match paint.body_fg {
                    Some(color) => rgb(color),
                    None => Color::Reset,
                };
                let clear_style = Style::default().bg(clear_bg).fg(clear_fg);
                f.render_widget(Block::default().style(clear_style), area);
                let trans_a = screen.transcript;
                let overlay_a = screen.confirmation;
                let cue_a = screen.cue;
                let toast_a = screen.toast;
                let status_a = screen.status;
                let input_a = screen.input;
                let footer_a = screen.footer;

                if trans_a.height > 0 {
                    f.render_widget(Paragraph::new(transcript_lines), trans_a);
                    render_text_selection(f, trans_a, &selection_highlights);
                }
                if !box_cells.is_empty() {
                    let buf = f.buffer_mut();
                    for (x, y, ch) in &box_cells {
                        if buf.area().contains(Position::new(*x, *y)) {
                            let cell = &mut buf[(*x, *y)];
                            cell.set_symbol(ch);
                            cell.set_fg(rgb(BORDER_FOCUS));
                            cell.modifier = Modifier::empty();
                        }
                    }
                }
                if overlay_a.height > 0 && !overlay.is_empty() {
                    f.render_widget(Paragraph::new(overlay), overlay_a);
                }
                if let Some(cue_line) = cue_line {
                    f.render_widget(Paragraph::new(cue_line), cue_a);
                }
                if let Some(status_line) = draw_status {
                    let status_row = Rect {
                        x: status_a.x,
                        y: status_a.bottom().saturating_sub(1),
                        width: status_a.width,
                        height: 1,
                    };
                    f.render_widget(Paragraph::new(status_line), status_row);
                }
                let todo_a = screen.todo_list;
                if todo_a.height > 0 {
                    f.render_widget(Paragraph::new(todo_lines), todo_a);
                }
                let queue_a = screen.queue_list;
                if queue_a.height > 0 && !queue_list_lines.is_empty() {
                    f.render_widget(Paragraph::new(queue_list_lines), queue_a);
                }
                if input_a.height > 0 {
                    let border = if input_focused {
                        rgb(BORDER_FOCUS)
                    } else {
                        rgb(BORDER)
                    };
                    let mut block = Block::default().border_style(Style::default().fg(border));
                    if input_a.height >= 2 {
                        block = block.borders(Borders::ALL).border_type(BorderType::Rounded);
                        let label_budget = (input_a.width as usize).saturating_sub(5);
                        if label_budget > 0 {
                            let label = truncate_ellipsis(permission_text, label_budget);
                            let edge = Style::default().fg(border);
                            block = block.title_bottom(
                                Line::from(vec![
                                    Span::styled(" ", edge),
                                    Span::styled(label, permission_style),
                                    Span::styled(" ─", edge),
                                ])
                                .right_aligned(),
                            );
                        }
                    }
                    f.render_widget(
                        Paragraph::new(input_lines)
                            .style(Style::default().fg(rgb(FG)))
                            .block(block),
                        input_a,
                    );
                    if input_focused && input_a.height >= 2 {
                        let inner = input_a.inner(Margin::new(1, 1));
                        if inner.width > 0 && inner.height > 0 {
                            let x = inner
                                .x
                                .saturating_add(cursor_col)
                                .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
                            let y = inner
                                .y
                                .saturating_add(cursor_row)
                                .min(inner.y.saturating_add(inner.height.saturating_sub(1)));
                            f.set_cursor_position(Position::new(x, y));
                        }
                    }
                }
                if let Some(footer_status_line) = footer_status_line {
                    f.render_widget(
                        Paragraph::new(footer_status_line),
                        Rect {
                            x: footer_a.x,
                            y: footer_a.y,
                            width: footer_a.width,
                            height: 1,
                        },
                    );
                }
                if let Some(action_line) = action_line {
                    let y = if footer_a.height >= 2 {
                        footer_a.y.saturating_add(1)
                    } else {
                        footer_a.y
                    };
                    f.render_widget(
                        Paragraph::new(action_line),
                        Rect {
                            x: footer_a.x,
                            y,
                            width: footer_a.width,
                            height: 1,
                        },
                    );
                }
                if let Some(layout) = draw_card.as_ref() {
                    if card_is_permission {
                        render_permission_card(
                            f,
                            layout,
                            &card_title,
                            &card_header_lines,
                            &card_body_lines,
                            card_selected.unwrap_or(0),
                            card_hovered,
                        );
                        if permission_resize_needed {
                            let hint_area = if layout.header.height > 0 {
                                layout.header
                            } else {
                                layout.outer
                            };
                            f.render_widget(
                                Paragraph::new("Resize · Esc cancel").style(
                                    Style::default()
                                        .fg(rgb(FG))
                                        .bg(rgb(super::super::PERMISSION_BG)),
                                ),
                                Rect::new(hint_area.x, hint_area.y, hint_area.width, 1),
                            );
                        }
                    } else {
                        render_card(
                            f,
                            layout,
                            &card_title,
                            &card_header_lines,
                            &card_body_lines,
                            &card_footer_lines,
                            card_selected,
                        );
                        if let Some(thumb) = draw_scrollbar {
                            paint_overlay_scrollbar(f, layout.body, thumb);
                        }
                        if let Some(col) = rename_cursor_col {
                            if layout.body.height > 0 && layout.body.width > 0 {
                                let x = layout
                                    .body
                                    .x
                                    .saturating_add(col)
                                    .min(layout.body.right().saturating_sub(1));
                                f.set_cursor_position(Position::new(x, layout.body.y));
                            }
                        }
                    }
                }
                if let Some((area, highlights)) = permission_selection_highlights.as_ref() {
                    render_text_selection(f, *area, highlights);
                }
                if draw_help {
                    if let Some(session_id) = help_session.as_deref() {
                        help_overlay::render(f, chrome, modal_list, modal_row_hits, session_id);
                    }
                }
                if draw_settings {
                    if let Some(snapshot) = settings_snapshot.as_ref() {
                        settings_overlay::render(f, chrome, modal_list, modal_row_hits, snapshot);
                    }
                }
                if draw_skills {
                    if let Some(overlay) = skills_state.as_ref() {
                        skills_overlay::render(
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            overlay,
                            &skills_cwd,
                            skills_home.as_deref(),
                        );
                    }
                }
                if draw_mcps {
                    if let Some(overlay) = mcps_state.as_ref() {
                        mcps_overlay::render(f, chrome, modal_list, modal_row_hits, overlay);
                    }
                }
                if draw_resume {
                    if let Some(state) = resume_state.as_ref() {
                        resume_overlay::render(
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            state,
                            resume_overlay::ResumeRenderContext {
                                cwd: &resume_cwd,
                                home: resume_home.as_deref(),
                                now: resume_now,
                            },
                        );
                    }
                }
                if let Some(toast_line) = draw_toast {
                    f.render_widget(Paragraph::new(toast_line), toast_a);
                }
            }
        });
        let toast_visible = screen.toast.height > 0;
        let result = self.commit_frame(
            draw_result,
            FrameCommit {
                chrome,
                modal_list,
                modal_row_hits,
                screen,
                cue_visible,
                cue_button,
                card_layout,
                offset,
                page,
                total,
                follow_off,
            },
        );
        if result.is_ok() {
            self.update_toast_visibility(toast_visible, now);
        }
        result
    }
}
