use super::*;

const NOTIFICATION_LIMIT: usize = 20;
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(6);

fn is_error_notice(text: &str, kind: ToastKind) -> bool {
    // The red permission announcement describes current state. A subsequent
    // mode switch must be able to replace it immediately.
    kind == ToastKind::Danger && text != super::super::permission_toggle_notice(true, true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoticeSource {
    User,
    Background,
    PermissionShortcut(uuid::Uuid),
}

impl Toast {
    pub(crate) fn urgent(&self) -> bool {
        is_error_notice(&self.text, self.kind)
    }
    pub(super) fn line(&self, theme: ThemePreference, width: usize) -> Line<'static> {
        let first = self.text.lines().next().unwrap_or("");
        let hidden_lines = first.len() < self.text.len();
        let summary = if hidden_lines {
            format!("{first}…")
        } else {
            first.into()
        };
        let truncated = first.width() > width || hidden_lines;
        let hint = " · /status";
        let text = if truncated && self.urgent() && width > hint.width() + 1 {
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
    pub(super) fn prepare_toast_line(&self, width: usize) -> Option<Line<'static>> {
        self.toast
            .as_ref()
            .map(|toast| toast.line(self.theme, width))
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
        if self.permission.as_ref().and_then(|card| card.prompt_id) == Some(prompt_id) {
            self.post_notice(
                "Press Tab, then retry the permission shortcut",
                Duration::from_secs(4),
                ToastKind::Info,
                NoticeSource::PermissionShortcut(prompt_id),
            );
        }
    }

    pub(in crate::tui) fn clear_permission_shortcut_hint(&mut self) {
        if self
            .toast
            .as_ref()
            .and_then(|toast| toast.permission_prompt)
            .is_some_and(|id| self.permission.as_ref().and_then(|card| card.prompt_id) == Some(id))
        {
            self.toast = None;
            self.dirty = true;
        }
    }

    fn post_notice(
        &mut self,
        text: &str,
        duration: Duration,
        kind: ToastKind,
        source: NoticeSource,
    ) {
        let permission_prompt = match source {
            NoticeSource::PermissionShortcut(id) => Some(id),
            _ => None,
        };
        // Escape's short-lived key hint is not a session notification.
        let transient = self
            .pending_esc
            .as_ref()
            .and_then(|pending| esc_arm_hint(pending.arm))
            == Some(text);
        if !transient
            && permission_prompt.is_none()
            && self
                .notifications
                .back()
                .is_none_or(|(last, last_kind)| last != text || *last_kind != kind)
        {
            self.notifications.push_back((text.to_string(), kind));
            if self.notifications.len() > NOTIFICATION_LIMIT {
                self.notifications.pop_front();
            }
        }
        let urgent = is_error_notice(text, kind);
        if !urgent
            && self.toast.as_ref().is_some_and(|toast| {
                (source == NoticeSource::Background || toast.urgent())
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
            permission_prompt,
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
