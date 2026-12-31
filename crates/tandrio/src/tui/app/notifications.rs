use super::*;

pub(super) const MAX_ERROR_ROWS: usize = 3;
const STATUS_HINT: &str = " · /status";
const NOTIFICATION_LIMIT: usize = 20;
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(6);

fn is_error_notice(text: &str, kind: ToastKind) -> bool {
    // The red permission announcement describes current state. A subsequent
    // mode switch must be able to replace it immediately.
    kind == ToastKind::Danger && text != super::super::permission_toggle_notice(true, true)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NoticeSource {
    User,
    TodoExpansion,
    Setting(crate::settings_menu::SettingId),
    Background,
    TaskFailure {
        origin: TaskOrigin,
        exit_code: Option<i32>,
    },
    PermissionShortcut(uuid::Uuid),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TaskOrigin {
    Local,
    Parent,
    Root,
    Subagent { session_id: String, path: String },
}

impl TaskOrigin {
    fn compact_exit(&self, exit: &str, width: usize) -> String {
        let label = match self {
            Self::Local => return truncate_ellipsis(exit, width),
            Self::Parent => "Parent",
            Self::Root => "Root",
            Self::Subagent { .. } => "Agent",
        };
        let compact = format!("{label} · {exit}");
        if compact.width() <= width {
            compact
        } else {
            truncate_ellipsis(exit, width)
        }
    }
}

impl Toast {
    pub(crate) fn urgent(&self) -> bool {
        is_error_notice(&self.text, self.kind)
    }

    /// Keep one overflow row so the painter knows when to offer /status.
    /// Limit wrapping work even when a provider sends a very long diagnostic.
    pub(super) fn wrap_error(&self, width: usize) -> Vec<String> {
        if !self.urgent() || width <= STATUS_HINT.width() + 1 {
            return Vec::new();
        }
        let text = self.text.trim_end();
        if text.len() <= width && !text.contains('\n') && text.width() <= width {
            return Vec::new();
        }
        // Allow a break after each full row plus one visible grapheme to
        // detect overflow even when the third row ends in a newline.
        let end = text
            .grapheme_indices(true)
            .filter(|(_, g)| g.contains('\n') || g.width() > 0)
            .nth((width + 1) * MAX_ERROR_ROWS + 1)
            .map_or(text.len(), |(i, _)| i);
        let mut rows = crate::tui::wrap::wrap_display(&text[..end], width);
        // Background task summaries have a dedicated compact form that
        // keeps the exit code intact even when the origin label is long.
        if let NoticeSource::TaskFailure {
            exit_code: Some(code),
            ..
        } = self.source
        {
            if !rows
                .first()
                .is_some_and(|row| row.contains(&format!("exit {code}")))
            {
                return Vec::new();
            }
        }
        rows.truncate(MAX_ERROR_ROWS + 1);
        rows
    }

    pub(super) fn lines(
        &self,
        theme: ThemePreference,
        width: usize,
        height: usize,
        mut wrapped: Vec<String>,
    ) -> Vec<Line<'static>> {
        if height <= 1 || wrapped.len() <= 1 {
            return vec![self.line(theme, width)];
        }
        if wrapped.len() > height {
            wrapped.truncate(height);
            let last = &mut wrapped[height - 1];
            let summary = format!("{}…", last.trim_end().trim_end_matches('…'));
            *last = format!(
                "{}{STATUS_HINT}",
                truncate_ellipsis(&summary, width.saturating_sub(STATUS_HINT.width()))
            );
        }
        wrapped
            .into_iter()
            .enumerate()
            .map(|(i, row)| {
                if i == 0 {
                    paint_toast(theme, &row, self.kind)
                } else {
                    Line::styled(row, Style::default().fg(rgb(theme.colors().fg_secondary)))
                }
            })
            .collect()
    }

    pub(super) fn line(&self, theme: ThemePreference, width: usize) -> Line<'static> {
        let mut lines = self.text.lines();
        let first = lines.next().unwrap_or("").trim_end();
        let hidden_lines = lines.any(|line| !line.trim().is_empty());
        let summary = if hidden_lines && !first.ends_with(['.', '!', '?', '…', '。', '！', '？'])
        {
            format!("{first}…")
        } else {
            first.into()
        };
        let truncated = first.width() > width || hidden_lines;
        let hint = STATUS_HINT;
        let mut show_hint = truncated && self.urgent() && width > hint.width() + 1;
        // Reserve the exit code before allocating space to a label or the history shortcut.
        if let NoticeSource::TaskFailure {
            origin,
            exit_code: Some(code),
        } = &self.source
        {
            let exit = format!("exit {code}");
            if let Some((prefix, _)) = first.split_once(&exit) {
                let required = prefix.width() + exit.width() + 1;
                if required > width {
                    return paint_toast(theme, &origin.compact_exit(&exit, width), self.kind);
                }
                show_hint &= required + hint.width() <= width;
            }
        }
        let text = if show_hint {
            format!(
                "{}{hint}",
                truncate_ellipsis(&summary, width - hint.width())
            )
        } else {
            truncate_ellipsis(&summary, width)
        };
        paint_toast(theme, &text, self.kind)
    }
}

impl TuiView {
    pub(super) fn take_todo_expansion_hint(&mut self) -> Option<Toast> {
        self.toast
            .take_if(|toast| toast.source == NoticeSource::TodoExpansion)
    }

    pub(super) fn discard_stale_task_toast(&mut self) {
        if let Some(NoticeSource::TaskFailure {
            origin: TaskOrigin::Subagent { session_id, path },
            ..
        }) = self.toast.as_ref().map(|toast| &toast.source)
        {
            if !self.active_subagent_view().is_some_and(|view| {
                view.live && &view.session_id == session_id && &view.agent_path == path
            }) {
                self.toast = None;
            }
        }
    }

    pub(super) fn show_toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
        self.post_notice(text, duration, kind, NoticeSource::User);
    }

    pub(super) fn show_background_notice(&mut self, text: &str) {
        self.post_notice(
            text,
            Duration::from_secs(2),
            ToastKind::Info,
            NoticeSource::Background,
        );
    }

    pub(crate) fn show_permission_shortcut_hint(&mut self, prompt_id: uuid::Uuid) {
        self.permission_key_hint(prompt_id, "Press Tab, then retry the permission shortcut");
    }

    pub(crate) fn show_permission_hold_hint(&mut self, prompt_id: uuid::Uuid) {
        self.permission_key_hint(prompt_id, "Release key, wait 1s, then retry");
    }

    fn permission_key_hint(&mut self, prompt_id: uuid::Uuid, hint: &str) {
        if self.permission.as_ref().and_then(|card| card.prompt_id) == Some(prompt_id) {
            let source = NoticeSource::PermissionShortcut(prompt_id);
            if self
                .toast
                .as_ref()
                .is_some_and(|toast| toast.source == source && toast.text == hint)
            {
                return;
            }
            self.post_notice(hint, Duration::from_secs(4), ToastKind::Info, source);
        }
    }

    pub(in crate::tui) fn clear_permission_shortcut_hint(&mut self) {
        if matches!(
            self.toast.as_ref().map(|toast| &toast.source),
            Some(NoticeSource::PermissionShortcut(id))
                if self.permission.as_ref().and_then(|card| card.prompt_id) == Some(*id)
        ) {
            self.toast = None;
            self.dirty = true;
        }
    }

    pub(super) fn post_notice(
        &mut self,
        text: &str,
        duration: Duration,
        kind: ToastKind,
        source: NoticeSource,
    ) {
        self.post_notice_with_detail(text, text, duration, kind, source);
    }

    pub(super) fn post_notice_with_detail(
        &mut self,
        text: &str,
        detail: &str,
        duration: Duration,
        kind: ToastKind,
        source: NoticeSource,
    ) {
        // Escape's short-lived key hint is not a session notification.
        let transient = self
            .pending_esc
            .as_ref()
            .and_then(|pending| esc_arm_hint(pending.arm))
            == Some(text);
        if !transient
            && !matches!(source, NoticeSource::PermissionShortcut(_))
            && self
                .notifications
                .back()
                .is_none_or(|(last, last_kind)| last != detail || *last_kind != kind)
        {
            self.notifications.push_back((detail.to_string(), kind));
            if self.notifications.len() > NOTIFICATION_LIMIT {
                self.notifications.pop_front();
            }
        }
        let urgent = is_error_notice(text, kind);
        if !urgent
            && self.toast.as_ref().is_some_and(|toast| {
                let same_setting =
                    matches!(source, NoticeSource::Setting(_)) && source == toast.source;
                (source == NoticeSource::Background || (toast.urgent() && !same_setting))
                    && (!toast.visible || Instant::now() < toast.until)
            })
        {
            return;
        }
        let duration = if urgent {
            duration.max(ERROR_TOAST_DURATION)
        } else {
            duration
        };
        self.toast = Some(Toast {
            source,
            text: text.to_string(),
            until: Instant::now() + duration,
            remaining: duration,
            visible: false,
            kind,
        });
        self.dirty = true;
    }

    pub(super) fn update_toast_visibility(&mut self, visible: bool, now: Instant) {
        if let Some(toast) = self.toast.as_mut() {
            if visible && !toast.visible {
                toast.until = now + toast.remaining;
            } else if !visible && toast.visible {
                toast.remaining = toast.until.saturating_duration_since(now);
            }
            toast.visible = visible;
        }
    }

    pub(super) fn append_notifications(&self, lines: &mut Vec<crate::ui::StatusLine>) {
        for (index, (text, kind)) in self.notifications.iter().rev().enumerate() {
            let label = match kind {
                ToastKind::Danger if is_error_notice(text, *kind) => "error",
                ToastKind::Danger => "permission",
                ToastKind::Info => "info",
                ToastKind::Permission => "permission",
            };
            lines.push((
                crate::ui::StatusKey::Notification(format!("Recent {label} {}", index + 1)),
                text.clone(),
            ));
        }
    }
}
