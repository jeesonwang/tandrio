use super::*;

impl TuiView {
    pub(super) fn handle_overlay_command(&mut self, cmd: OverlayCommand) -> OverlayAck {
        if matches!(&cmd, OverlayCommand::Open(_)) {
            self.invalidate_rail_frame();
        }
        match cmd {
            OverlayCommand::Open(open) => match open {
                OverlayOpen::Help { session_id } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Help { session_id });
                    self.dismiss_peer_modals(OverlayKind::Help);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Resume {
                    generation,
                    scanning,
                    entries,
                } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Resume {
                        generation,
                        scanning,
                        entries,
                    });
                    self.dismiss_peer_modals(OverlayKind::Resume);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Mcps { servers } => {
                    self.cancel_esc_arm();
                    let read_only = !self.subagent_view_stack.is_empty();
                    let ack = self.overlays.open(OverlayOpen::Mcps { servers });
                    if let Some(state) = self.overlays.mcps.as_mut() {
                        state.read_only = read_only;
                    }
                    self.dismiss_peer_modals(OverlayKind::Mcps);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Skills { items } => {
                    self.cancel_esc_arm();
                    let read_only = !self.subagent_view_stack.is_empty();
                    let ack = self.overlays.open(OverlayOpen::Skills { items });
                    if let Some(state) = self.overlays.skills.as_mut() {
                        state.read_only = read_only;
                    }
                    self.dismiss_peer_modals(OverlayKind::Skills);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Copy { items } => {
                    self.cancel_esc_arm();
                    if items.is_empty() {
                        self.toast(
                            "no assistant reply to copy",
                            Duration::from_secs(2),
                            ToastKind::Info,
                        );
                        self.overlays.close(OverlayKind::Copy);
                        self.focus = Focus::Input;
                        self.dirty = true;
                        OverlayAck::Hosted
                    } else {
                        self.dismiss_peer_modals(OverlayKind::Copy);
                        let ack = self.overlays.open(OverlayOpen::Copy { items });
                        self.focus = Focus::Input;
                        self.dirty = true;
                        ack
                    }
                }
                OverlayOpen::Worktrees { lines } => {
                    // An async scan must not dismiss a newer dialog or permission request.
                    if self.card_slot_occupied()
                        || self.overlays.queue_focused()
                        || !self.subagent_view_stack.is_empty()
                    {
                        self.show_toast(
                            "Run /worktree again after closing the current view",
                            Duration::from_secs(2),
                            ToastKind::Info,
                        );
                        return OverlayAck::Hosted;
                    }
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Worktrees);
                    let ack = self.overlays.open(OverlayOpen::Worktrees { lines });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Status { mut lines } => {
                    self.cancel_esc_arm();
                    self.append_notifications(&mut lines);
                    self.dismiss_peer_modals(OverlayKind::Status);
                    let ack = self.overlays.open(OverlayOpen::Status { lines });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Context { report } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Context);
                    let ack = self.overlays.open(OverlayOpen::Context { report });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Subagents => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Subagents);
                    let ack = self.overlays.open(OverlayOpen::Subagents);
                    self.sync_subagents_overlay();
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Agents { roles } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Agents);
                    let ack = self.overlays.open(OverlayOpen::Agents { roles });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Model {
                    current,
                    small,
                    mut entries,
                } => {
                    let single = entries.len() == 1;
                    if let Some(active) = entries.iter_mut().find(|e| e.token == current) {
                        if let Some(window) = self.context_window {
                            active.context_window = Some(window);
                        }
                        if active.provider.is_empty() && single {
                            active.provider.clone_from(&self.model_provider);
                        }
                    }
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Model);
                    let ack = self.overlays.open(OverlayOpen::Model {
                        current,
                        small,
                        entries,
                    });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Effort { current, levels } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Effort);
                    let ack = self.overlays.open(OverlayOpen::Effort { current, levels });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                open @ OverlayOpen::Permissions { .. } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Permissions);
                    let ack = self.overlays.open(open);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Fork { kind, title, dirty } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Fork);
                    let ack = self.overlays.open(OverlayOpen::Fork { kind, title, dirty });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Rename { initial } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Rename);
                    let ack = self.overlays.open(OverlayOpen::Rename { initial });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Queue => {
                    self.cancel_esc_arm();
                    if !self.subagent_view_stack.is_empty() || self.queued.is_empty() {
                        self.focus = Focus::Input;
                        self.dirty = true;
                        OverlayAck::Hosted
                    } else {
                        let creating = self.overlays.queue.is_none();
                        self.dismiss_peer_modals(OverlayKind::Queue);
                        let ack = self.overlays.open(OverlayOpen::Queue);
                        if creating {
                            if let Some(pane) = self.overlays.queue.as_mut() {
                                pane.selected = self.queued.len().saturating_sub(1);
                            }
                        }
                        self.focus = Focus::Input;
                        self.dirty = true;
                        ack
                    }
                }
                OverlayOpen::RewindPicker { points } => {
                    self.cancel_esc_arm();
                    if !points.is_empty() {
                        self.overlays.session_confirm = None;
                        self.dismiss_rewind_delete_card_peers();
                    }
                    let ack = self.overlays.open(OverlayOpen::RewindPicker { points });
                    self.dirty = true;
                    ack
                }
                OverlayOpen::RewindConfirm { target, preview } => {
                    self.cancel_esc_arm();
                    self.overlays.session_confirm = None;
                    self.dismiss_rewind_delete_card_peers();
                    let ack = self
                        .overlays
                        .open(OverlayOpen::RewindConfirm { target, preview });
                    self.dirty = true;
                    ack
                }
                confirm @ (OverlayOpen::Delete | OverlayOpen::NewSessionConfirm(_)) => {
                    self.cancel_esc_arm();
                    self.overlays.rewind = None;
                    self.overlays.rewind_preview = Default::default();
                    self.dismiss_rewind_delete_card_peers();
                    let ack = self.overlays.open(confirm);
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Settings { snapshot } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Settings { snapshot });
                    self.dismiss_peer_modals(OverlayKind::Settings);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Tasks { tasks } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Tasks { tasks });
                    self.dismiss_peer_modals(OverlayKind::Tasks);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Changes => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Changes);
                    self.dismiss_peer_modals(OverlayKind::Changes);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
            },
            OverlayCommand::Refresh(mut refresh) => {
                let hosted = match &mut refresh {
                    OverlayRefresh::Mcps { .. } => self.overlays.mcps.is_some(),
                    OverlayRefresh::Skills { .. } => self.overlays.skills.is_some(),
                    OverlayRefresh::Resume(_) => self.overlays.resume.is_some(),
                    OverlayRefresh::Model {
                        current, entries, ..
                    } => {
                        let single = entries.len() == 1;
                        if let Some(active) = entries.iter_mut().find(|e| e.token == *current) {
                            if let Some(window) = self.context_window {
                                active.context_window = Some(window);
                            }
                            if active.provider.is_empty() && single {
                                active.provider.clone_from(&self.model_provider);
                            }
                        }
                        // Row indices refer to the old catalog until the next draw.
                        if self.overlays.model.is_some() {
                            self.geometry.modal_row_hits.clear();
                        }
                        self.overlays.model.is_some()
                    }
                    OverlayRefresh::Settings { .. } => self.overlays.settings.is_some(),
                    OverlayRefresh::Tasks { .. }
                    | OverlayRefresh::TaskLogPage { .. }
                    | OverlayRefresh::TaskLogError { .. } => self.overlays.tasks.is_some(),
                };
                if !hosted {
                    return OverlayAck::Hosted;
                }
                self.cancel_esc_arm();
                let page_step = self.overlay_page_step();
                let ctx = OverlayCtx {
                    width: self.overlay_view_width(),
                    height: self.overlay_view_height(),
                    page_step,
                    queued: &self.queued,
                    cwd: &self.cwd,
                    subagents: &self.subagents,
                };
                let ack = self.overlays.refresh(refresh, ctx);
                self.focus = Focus::Input;
                self.dirty = true;
                ack
            }
            OverlayCommand::Close(kind) => {
                match kind {
                    OverlayKind::Help => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Help);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Resume => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Resume);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Mcps => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Mcps);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Skills => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Skills);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Copy => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Copy);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Status | OverlayKind::Worktrees | OverlayKind::Context => {
                        self.cancel_esc_arm();
                        self.overlays.close(kind);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Subagents => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Subagents);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Agents => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Agents);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Model => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Model);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Effort => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Effort);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Permissions => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Permissions);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Fork => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Fork);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Rename => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Rename);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Queue => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Queue);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Rewind => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Rewind);
                        self.dirty = true;
                    }
                    OverlayKind::Delete | OverlayKind::NewSessionConfirm => {
                        self.cancel_esc_arm();
                        self.overlays.close(kind);
                        self.dirty = true;
                    }
                    OverlayKind::Settings => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Settings);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Tasks => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Tasks);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Changes => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Changes);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                }
                if kind != OverlayKind::Queue {
                    self.sync_queue_card_slot();
                }
                OverlayAck::Hosted
            }
            OverlayCommand::CloseAll => {
                self.cancel_esc_arm();
                self.overlays.close_all();
                self.focus = Focus::Input;
                self.dirty = true;
                OverlayAck::Hosted
            }
        }
    }
}
