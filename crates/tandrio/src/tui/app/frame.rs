use chrono::Utc;

use super::super::card::ScreenLayout;
use super::super::rail::{plan_rail, RailBlock, RailFrame, RailInput, RailTodoMode};
use super::super::TodoPalette;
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
        self.sync_mention_list();
        let old_column_width = self.geometry.transcript_area.width as usize;
        let visible_anchor = if self.follow {
            None
        } else {
            self.first_content_line(self.scroll, self.page as usize)
                .and_then(|line| self.scrollback.anchor_at(line))
                .or(self.anchor)
        };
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
        let modal_toast = self.modal_toast_reserved();
        let footer_width = self.content_cols();
        let fixed_slash_rows = slash_entries
            .len()
            .max(rewind_rows)
            .max(delete_rows)
            .max(copy_rows)
            .max(status_rows)
            .max(model_rows)
            .max(effort_rows)
            .max(rename_rows)
            .max(mention_rows);
        let card_footer_rows = self
            .overlays
            .model
            .as_ref()
            .filter(|state| !state.entries.is_empty())
            .map(|_| model_overlay::NAME_FOOTER_ROWS)
            .unwrap_or(0);
        let measure = FrameMeasure {
            now,
            footer_width,
            fixed_slash_rows,
            card_footer_rows,
            buffer: &buffer,
            cursor,
            ghost: &ghost,
            overlay_height: self.overlay_view_height(),
        };
        let mut pass = self.open_rail_or_full(measure);
        self.frame_stack_cols = Some(pass.column_width);
        self.rail_budget_height = pass.rail_budget_height;
        self.rail_layout_suppressed = pass.rail_layout_suppressed;
        // A discarded candidate must not rebuild the transcript. Sync once,
        // after the final column width is the one `frame_stack_cols` holds.
        self.sync_scrollback();
        let width_changed = old_column_width != self.transcript_column_width();
        let reflow_anchor =
            visible_anchor.filter(|_| width_changed || self.page != pass.screen.transcript.height);
        if let Some(anchor) = reflow_anchor {
            self.restore_visible_anchor(anchor, pass.screen.transcript.height as usize);
        }
        // Only the accepted width may decide the cue. A candidate uses neither
        // the old wrapped line count nor the previous frame's cue allocation.
        let cue_active = self.subagent_view_stack.is_empty()
            && !self.follow
            && (self.new_output
                || self.scrollback.last_content_end()
                    > self
                        .scroll
                        .saturating_add(pass.screen.transcript.height as usize));
        pass.request.cue = cue_active && self.permission.is_none();
        if pass.request.cue {
            pass.screen = allocate_screen(pass.request);
        }
        let FramePass {
            mut screen,
            status_line,
            rail_frame,
            ..
        } = pass;
        if let Some(anchor) = visible_anchor.filter(|_| {
            width_changed || self.page != screen.transcript.height || reflow_anchor.is_some()
        }) {
            self.restore_visible_anchor(anchor, screen.transcript.height as usize);
        }
        // The rail has its own separator. Keep one left-column cell for the
        // message outline so selection cannot overwrite text or that separator.
        if screen.rail.width > 0 {
            screen.transcript.width = screen.transcript.width.saturating_sub(1);
        }
        // The modal reserves its toast independently of the background stack.
        // A compact background may have dropped that row from its own budget.
        let toast_area = if modal_toast {
            Rect::new(
                screen.input.x,
                measure.overlay_height,
                screen.input.width,
                1,
            )
        } else {
            screen.toast
        };
        let overlay_area = self.overlay_area_for(screen.rail);
        let stack_width = self.frame_stack_cols.unwrap_or(footer_width);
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
            Some(self.prepare_status_line(footer_width))
        } else {
            None
        };
        let permission_text = super::super::permission_label(self.bypass, self.accept_edits);
        let permission_style = permission_label_style(self.bypass, self.accept_edits);
        let toast_line = self
            .toast
            .as_ref()
            .map(|toast| paint_toast(&truncate_cols(&toast.text, stack_width), toast.kind));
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
        let child_open = !self.subagent_view_stack.is_empty();
        let slots = if child_open {
            Vec::new()
        } else {
            self.transcript_slots(offset, page as usize)
        };
        let mut transcript_lines = if child_open && page > 0 {
            self.child_transcript_lines(page as usize, screen.transcript.width as usize)
        } else if page > 0 {
            self.visible_transcript_lines(&slots)
        } else {
            Vec::new()
        };
        if !child_open {
            while transcript_lines.len() < page as usize {
                transcript_lines.push(pad_line_to_width(
                    Line::default(),
                    screen.transcript.width as usize,
                ));
            }
        }
        let selection_highlights = if child_open {
            Vec::new()
        } else {
            self.selection_highlights(&slots)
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
            Some(self.prepare_action_line(footer_width, slash_open, mention_open))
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
        let draw_toast = if toast_area.height > 0 {
            toast_line
        } else {
            None
        };
        let box_cells = if child_open {
            Vec::new()
        } else {
            self.message_selection_box_cells(&slots, screen.transcript)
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
        let hide_modals = self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some();
        let draw_help = help_session.is_some() && !hide_modals;
        let settings_snapshot = self.overlays.settings.clone();
        let draw_settings = settings_snapshot.is_some() && !hide_modals;
        let skills_state = self.overlays.skills.clone();
        let draw_skills = skills_state.is_some() && !hide_modals;
        let skills_cwd = self.cwd.clone();
        let skills_home = dirs::home_dir();
        let mcps_state = self.overlays.mcps.clone();
        let draw_mcps = mcps_state.is_some() && !hide_modals;
        if let Some(picker) = self.overlays.resume.as_mut() {
            if let Some(path) = picker.expanded.clone() {
                picker.load_transcript(&path);
            }
        }
        let resume_state = self.overlays.resume.clone();
        let draw_resume = resume_state.is_some() && !hide_modals;
        let tasks_state = self.overlays.tasks.clone();
        let draw_tasks = tasks_state.is_some() && !hide_modals;
        let tasks_sync_out =
            draw_tasks.then(|| std::sync::Arc::new(std::sync::Mutex::new(None)));
        let tasks_sync_in = tasks_sync_out.clone();
        let resume_cwd = self.cwd.clone();
        let resume_home = dirs::home_dir();
        let resume_now = SystemTime::now();
        let theme = self.theme;
        let todo_hit = match rail_frame.as_ref() {
            Some(frame) if frame.todo_rows > 0 => rail_todo_rect(frame, screen.rail),
            _ => screen.todo_list,
        };
        self.rail_todo_summary = rail_frame
            .as_ref()
            .is_some_and(|frame| frame.todo == RailTodoMode::Summary);
        if !self.todo_hidden && !self.rail_todo_summary && todo_hit.height > 0 {
            let current = if self.todo_scroll_manual {
                self.todo_scroll
            } else {
                self.todos
                    .iter()
                    .position(|item| item.status == tools::TodoStatus::InProgress)
                    .unwrap_or(0)
            };
            self.todo_scroll = clamp_todo_scroll_in(
                self.todos.len(),
                visible_todo_count(todo_hit.height),
                current,
            );
        }
        self.geometry.todo_list_area = todo_hit;
        let palette = todo_palette(theme);
        let rail_lines = rail_frame.as_ref().map(|frame| {
            rail_content_lines(frame, screen.rail, &self.todos, palette, self.todo_scroll)
        });
        let paint_rail = rail_lines.is_some() && screen.rail.width > 0 && screen.rail.height > 0;
        let rail_area = screen.rail;
        let todo_lines = if rail_frame.as_ref().is_some_and(|frame| frame.todo_rows > 0)
            || screen.todo_list.height == 0
        {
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
                let toast_a = toast_area;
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
                if paint_rail {
                    let separator =
                        vec![
                            Line::from(Span::styled("│", Style::default().fg(rgb(DIM))));
                            rail_area.height as usize
                        ];
                    f.render_widget(
                        Paragraph::new(separator),
                        Rect::new(rail_area.x, rail_area.y, 1, rail_area.height),
                    );
                    let content = rail_content_rect(rail_area);
                    if content.width > 0 {
                        if let Some(rail_lines) = rail_lines.as_ref() {
                            f.render_widget(Paragraph::new(rail_lines.clone()), content);
                        }
                    }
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
                if draw_tasks {
                    if let Some(state) = tasks_state.as_ref() {
                        tasks_overlay::render(
                            f,
                            chrome,
                            state,
                        );
                        if let Some(slot) = tasks_sync_in.as_ref() {
                            if let Ok(mut guard) = slot.lock() {
                                *guard = Some(state.render_scroll_state());
                            }
                        }
                    }
                }
                if let Some(toast_line) = draw_toast {
                    f.render_widget(Paragraph::new(toast_line), toast_a);
                }
            }
        });
        let tasks_sync = tasks_sync_out
            .and_then(|slot| slot.lock().ok().and_then(|guard| *guard));
        let toast_visible = toast_area.height > 0;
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
                tasks_sync,
            },
        );
        if result.is_ok() {
            self.update_toast_visibility(toast_visible, now);
            self.note_painted_subagent_elapsed();
        }
        result
    }

    fn candidate_stack_width(&self) -> Option<usize> {
        if self.plan_rail_at(u16::MAX).closed {
            return None;
        }
        let pad = outer_hpad(self.width);
        let inner = self.width.saturating_sub(pad.saturating_mul(2));
        let stack = inner.saturating_sub(30);
        if stack < 44 {
            None
        } else {
            Some(usize::from(stack))
        }
    }

    fn plan_rail_at(&self, height: u16) -> RailFrame {
        self.plan_rail_with(height, &self.running)
    }

    fn plan_rail_with(&self, height: u16, running: &[tools::RunningTaskSnapshot]) -> RailFrame {
        plan_rail(&RailInput {
            now: Utc::now(),
            height,
            todo_hidden: self.todo_hidden,
            subagents: &self.subagents,
            todos: &self.todos,
            changes: &self.changes,
            running,
        })
    }

    pub(super) fn replace_running_tasks(&mut self, tasks: &[tools::RunningTaskSnapshot]) {
        if self.running == tasks {
            return;
        }
        let before = self.running_paint_key(&self.running);
        let after = self.running_paint_key(tasks);
        self.running = tasks.to_vec();
        if before != after {
            self.dirty = true;
        }
    }

    fn width_allows_rail(&self) -> bool {
        let pad = outer_hpad(self.width);
        let inner = self.width.saturating_sub(pad.saturating_mul(2));
        inner.saturating_sub(30) >= 44
    }

    fn running_paint_key(&self, running: &[tools::RunningTaskSnapshot]) -> RunningPaintKey {
        if !self.width_allows_rail() || self.rail_layout_suppressed {
            return RunningPaintKey::Hidden;
        }
        let height = if self.rail_budget_height > 0 {
            self.rail_budget_height
        } else {
            self.height.max(1)
        };
        RunningPaintKey::from_frame(&self.plan_rail_with(height, running))
    }

    /// Use the same final frame allocation for permission input and painting,
    /// including a resize received before the next frame is drawn.
    pub(crate) fn permission_layout(&self) -> Option<CardLayout> {
        let state = self.permission.as_ref()?;
        let buffer = self.input.buffer();
        let cursor = self.input.cursor().min(buffer.len());
        let ghost = slash_argument_ghost(buffer, cursor);
        let pass = self.open_rail_or_full(FrameMeasure {
            now: Instant::now(),
            footer_width: self.content_cols(),
            fixed_slash_rows: 0,
            card_footer_rows: 0,
            buffer,
            cursor,
            ghost: &ghost,
            overlay_height: self.overlay_view_height(),
        });
        Some(layout_permission_card(
            pass.screen.card,
            2,
            pass.request.permission_body_lines,
            PERMISSION_CHOICES.len() as u16,
            state.body_scroll,
            state.selected,
        ))
    }

    fn open_rail_or_full(&self, measure: FrameMeasure<'_>) -> FramePass {
        let todo_rows = self.todo_list_row_budget();
        let Some(stack) = self.candidate_stack_width() else {
            return self.allocate_frame(&measure, measure.footer_width, 0, todo_rows);
        };
        let mut trial = self.allocate_frame(&measure, stack, 30, 0);
        let planned = self.plan_rail_at(trial.screen.rail.height);
        trial.rail_budget_height = trial.screen.rail.height;
        if trial.screen.mode == LayoutMode::Normal && !planned.closed && trial.screen.rail.width > 0
        {
            return FramePass {
                rail_frame: Some(planned),
                ..trial
            };
        }
        FramePass {
            rail_budget_height: trial.rail_budget_height,
            rail_layout_suppressed: trial.screen.mode != LayoutMode::Normal,
            ..self.allocate_frame(&measure, measure.footer_width, 0, todo_rows)
        }
    }

    fn allocate_frame(
        &self,
        measure: &FrameMeasure<'_>,
        column_width: usize,
        rail_cols: u16,
        todo_rows: u16,
    ) -> FramePass {
        let agents_rows = if self.overlays.agents.is_some() {
            subagents_overlay::render_lines(&self.subagents, column_width.saturating_sub(2).max(1))
                .len()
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
                permission_overlay::body_rows(state, permission_content_width(column_width)).len()
            })
            .unwrap_or(0);
        let estimated = layout_input(
            measure.buffer,
            measure.cursor,
            column_width.saturating_sub(2),
            6,
            measure.ghost,
            &self.input.file_ref_ranges(),
            self.input.slash_paint_range(),
            &self.input.image_ranges(),
        );
        let status_line = self.turn_status.line_for_theme(
            measure.now,
            column_width,
            self.used_tokens,
            self.theme,
        );
        let request = LayoutRequest {
            width: self.width.max(1),
            height: self.height,
            permission: self.permission.is_some(),
            permission_body_lines,
            permission_footer_lines,
            slash_rows: measure.fixed_slash_rows.max(agents_rows),
            card_footer_rows: measure.card_footer_rows,
            confirmation: false,
            cue: false,
            toast: self.toast.is_some(),
            toast_urgent: self.toast.as_ref().is_some_and(Toast::urgent),
            status: status_line.is_some(),
            todo_list_rows: todo_rows,
            queue_list_rows: if self.permission.is_some() {
                self.overlays.queue_list_rows(self.queued.len())
            } else {
                self.overlays
                    .queue
                    .as_ref()
                    .map(|pane| queue_overlay::list_height(self.queued.len(), pane.focused))
                    .unwrap_or(0)
            },
            queue_focused: if self.permission.is_some() {
                self.overlays.queue_focused()
            } else {
                self.overlays
                    .queue
                    .as_ref()
                    .is_some_and(|pane| pane.focused)
            },
            input_content_rows: estimated.lines.len() as u16,
            rail_cols,
        };
        let screen = allocate_screen(request.clone());
        FramePass {
            screen,
            request,
            status_line,
            rail_frame: None,
            column_width,
            rail_budget_height: 0,
            rail_layout_suppressed: false,
        }
    }
}

#[derive(Clone, Copy)]
struct FrameMeasure<'a> {
    now: Instant,
    footer_width: usize,
    fixed_slash_rows: usize,
    card_footer_rows: u16,
    buffer: &'a str,
    cursor: usize,
    ghost: &'a str,
    overlay_height: u16,
}

struct FramePass {
    screen: ScreenLayout,
    request: LayoutRequest,
    status_line: Option<Line<'static>>,
    rail_frame: Option<RailFrame>,
    column_width: usize,
    rail_budget_height: u16,
    rail_layout_suppressed: bool,
}

#[derive(PartialEq, Eq)]
enum RunningPaintKey {
    Hidden,
    Planned {
        closed: bool,
        todo: RailTodoMode,
        separate: bool,
        todo_rows: u16,
        changes: Vec<String>,
        running: Vec<String>,
    },
}

impl RunningPaintKey {
    fn from_frame(frame: &RailFrame) -> Self {
        let mut changes = Vec::new();
        let mut running = Vec::new();
        for block in &frame.blocks {
            match block {
                RailBlock::Subagents(_) => {}
                RailBlock::Changes(lines) => changes = lines.clone(),
                RailBlock::Running(lines) => running = lines.clone(),
            }
        }
        Self::Planned {
            closed: frame.closed,
            todo: frame.todo,
            separate: frame.separate_blocks,
            todo_rows: frame.todo_rows,
            changes,
            running,
        }
    }
}

enum RailPiece<'a> {
    Subagents(&'a [String]),
    Changes(&'a [String]),
    Running(&'a [String]),
    Todo,
}

fn rail_pieces(frame: &RailFrame) -> Vec<RailPiece<'_>> {
    let mut pieces = Vec::new();
    let mut changes = None;
    let mut running = None;
    for block in &frame.blocks {
        match block {
            RailBlock::Subagents(lines) => pieces.push(RailPiece::Subagents(lines)),
            RailBlock::Changes(lines) => changes = Some(lines.as_slice()),
            RailBlock::Running(lines) => running = Some(lines.as_slice()),
        }
    }
    if frame.todo_rows > 0 {
        pieces.push(RailPiece::Todo);
    }
    if let Some(lines) = changes {
        pieces.push(RailPiece::Changes(lines));
    }
    if let Some(lines) = running {
        pieces.push(RailPiece::Running(lines));
    }
    pieces
}

fn piece_height(piece: &RailPiece<'_>, todo_rows: u16) -> usize {
    match piece {
        RailPiece::Subagents(lines) | RailPiece::Changes(lines) | RailPiece::Running(lines) => {
            lines.len()
        }
        RailPiece::Todo => usize::from(todo_rows),
    }
}

fn rail_content_rect(rail: Rect) -> Rect {
    // One separator cell, then one gutter on each side of the content.
    if rail.width <= 3 || rail.height == 0 {
        return Rect::default();
    }
    Rect::new(
        rail.x.saturating_add(2),
        rail.y,
        rail.width - 3,
        rail.height,
    )
}

fn rail_todo_rect(frame: &RailFrame, rail: Rect) -> Rect {
    let content = rail_content_rect(rail);
    if frame.todo_rows == 0 || content.width == 0 || content.height == 0 {
        return Rect::default();
    }
    let pieces = rail_pieces(frame);
    let mut y = 0usize;
    for (index, piece) in pieces.iter().enumerate() {
        if index > 0 && frame.separate_blocks {
            y = y.saturating_add(1);
        }
        if matches!(piece, RailPiece::Todo) {
            return Rect::new(
                content.x,
                content.y.saturating_add(y as u16),
                content.width,
                frame.todo_rows,
            );
        }
        y = y.saturating_add(piece_height(piece, frame.todo_rows));
    }
    Rect::default()
}

fn rail_content_lines(
    frame: &RailFrame,
    rail: Rect,
    todos: &[tools::TodoItem],
    palette: TodoPalette,
    scroll: usize,
) -> Vec<Line<'static>> {
    let width = usize::from(rail_content_rect(rail).width);
    if width == 0 || rail.height == 0 || frame.closed {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for (index, piece) in rail_pieces(frame).iter().enumerate() {
        if index > 0 && frame.separate_blocks {
            rows.push(Line::default());
        }
        match piece {
            RailPiece::Subagents(lines) => {
                for (line_index, line) in lines.iter().enumerate() {
                    rows.push(style_subagent_line(line, line_index));
                }
            }
            RailPiece::Changes(lines) => {
                for line in *lines {
                    rows.push(style_changes_line(line));
                }
            }
            RailPiece::Running(lines) => {
                for line in *lines {
                    rows.push(plain_line(line, FG));
                }
            }
            RailPiece::Todo => {
                let lines = match frame.todo {
                    RailTodoMode::Summary => render_todo_summary(todos, width, palette),
                    RailTodoMode::Card => render_todo_list_in(
                        todos,
                        Rect::new(0, 0, width as u16, frame.todo_rows),
                        palette,
                        scroll,
                    ),
                    RailTodoMode::Absent | RailTodoMode::LeftStack => Vec::new(),
                };
                rows.extend(lines);
            }
        }
    }
    let height = usize::from(rail.height);
    if rows.len() > height {
        rows.truncate(height);
    }
    while rows.len() < height {
        rows.push(Line::default());
    }
    rows
}

fn style_subagent_line(text: &str, index: usize) -> Line<'static> {
    if index == 0 {
        return plain_line(text, FG);
    }
    if text == "steer" || text == "queue" {
        return plain_line(text, MUTED);
    }
    if text == "running" {
        return plain_line(text, RUNNING);
    }
    const ELAPSED_PREFIX: &str = "running \u{00b7} ";
    if let Some(elapsed) = text.strip_prefix(ELAPSED_PREFIX) {
        return Line::from(vec![
            Span::styled("running".to_string(), Style::default().fg(rgb(RUNNING))),
            Span::styled(" \u{00b7} ".to_string(), Style::default().fg(rgb(DIM))),
            Span::styled(elapsed.to_string(), Style::default().fg(rgb(MUTED))),
        ]);
    }
    plain_line(text, FG)
}

fn style_changes_line(text: &str) -> Line<'static> {
    if text.starts_with("Changes") {
        return plain_line(text, FG);
    }
    if text == "+? -?" || is_more_line(text) {
        return plain_line(text, MUTED);
    }
    if let Some(line) = style_totals_line(text) {
        return line;
    }
    style_file_row(text)
}

fn is_more_line(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('+') else {
        return false;
    };
    let Some((count, label)) = rest.split_once(' ') else {
        return false;
    };
    label == "more" && !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
}

fn style_totals_line(text: &str) -> Option<Line<'static>> {
    let rest = text.strip_prefix('+')?;
    let (added, removed) = rest.split_once(" -")?;
    if !is_grouped_number(added) || !is_grouped_number(removed) {
        return None;
    }
    Some(Line::from(vec![
        Span::styled(format!("+{added}"), Style::default().fg(rgb(DIFF_INSERT))),
        Span::styled(" ".to_string(), Style::default().fg(rgb(FG))),
        Span::styled(format!("-{removed}"), Style::default().fg(rgb(DIFF_DELETE))),
    ]))
}

fn style_file_row(text: &str) -> Line<'static> {
    let Some(status) = text.chars().next() else {
        return plain_line(text, FG);
    };
    let rest = &text[status.len_utf8()..];
    let status_color = if status == '?' { MUTED } else { FG };
    let mut spans = vec![Span::styled(
        status.to_string(),
        Style::default().fg(rgb(status_color)),
    )];
    // Unknown rows contain only a status and path. A filename can itself end
    // in count-like text, but that text has no diff meaning.
    if status == '?' {
        spans.push(Span::styled(rest.to_string(), Style::default().fg(rgb(FG))));
        return Line::from(spans);
    }
    if let Some((path, added, removed)) = split_trailing_counts(rest) {
        if !path.is_empty() {
            spans.push(Span::styled(path.to_string(), Style::default().fg(rgb(FG))));
        }
        spans.push(Span::styled(" ".to_string(), Style::default().fg(rgb(FG))));
        spans.push(Span::styled(
            format!("+{added}"),
            Style::default().fg(rgb(DIFF_INSERT)),
        ));
        spans.push(Span::styled(" ".to_string(), Style::default().fg(rgb(FG))));
        spans.push(Span::styled(
            format!("-{removed}"),
            Style::default().fg(rgb(DIFF_DELETE)),
        ));
        return Line::from(spans);
    }
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_string(), Style::default().fg(rgb(FG))));
    }
    Line::from(spans)
}

/// File-row counts are only the trailing ` +N -M`. Digits inside the path stay put.
fn split_trailing_counts(text: &str) -> Option<(&str, &str, &str)> {
    let removed_at = trailing_grouped(text)?;
    let bytes = text.as_bytes();
    let minus_at = removed_at.checked_sub(1)?;
    if bytes.get(minus_at) != Some(&b'-') {
        return None;
    }
    let gap_at = minus_at.checked_sub(1)?;
    if bytes.get(gap_at) != Some(&b' ') {
        return None;
    }
    let added_at = trailing_grouped(&text[..gap_at])?;
    let plus_at = added_at.checked_sub(1)?;
    if bytes.get(plus_at) != Some(&b'+') {
        return None;
    }
    let space_at = plus_at.checked_sub(1)?;
    if bytes.get(space_at) != Some(&b' ') {
        return None;
    }
    Some((
        &text[..space_at],
        &text[added_at..gap_at],
        &text[removed_at..],
    ))
}

fn trailing_grouped(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = bytes.len();
    let mut seen = 0usize;
    while index > 0 {
        let ch = bytes[index - 1];
        if seen % 4 == 3 {
            if ch != b',' {
                break;
            }
        } else if !ch.is_ascii_digit() {
            break;
        }
        index -= 1;
        seen += 1;
    }
    if seen == 0 || !is_grouped_number(&text[index..]) {
        return None;
    }
    Some(index)
}

fn is_grouped_number(text: &str) -> bool {
    if text.is_empty() || text.starts_with(',') || text.ends_with(',') {
        return false;
    }
    for (index, ch) in text.chars().rev().enumerate() {
        if index % 4 == 3 {
            if ch != ',' {
                return false;
            }
        } else if !ch.is_ascii_digit() {
            return false;
        }
    }
    true
}

fn plain_line(text: &str, color: (u8, u8, u8)) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(color)),
    ))
}
