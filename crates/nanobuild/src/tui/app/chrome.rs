use super::*;

impl TuiView {
    pub(super) fn prepare_footer(
        &self,
        width: usize,
        slash_open: bool,
        mention_open: bool,
    ) -> Line<'static> {
        let mut footer = render_footer(
            &self.model,
            self.bypass,
            self.accept_edits,
            self.queued.len(),
            self.steer,
        );
        if let Some(hint) = self.footer_context_hint(slash_open) {
            footer = format!("{hint} · {footer}");
        } else if self.focus == Focus::Scrollback {
            footer = format!("↑/↓ select · ←/→ fold · Tab input · {footer}");
        }
        if UnicodeWidthStr::width(footer.as_str()) > width {
            let compact = if self.overlays.queue_focused() {
                QUEUE_FOOTER_COMPACT
            } else if self.permission.is_some() {
                "Esc cancel · y/a/w allow"
            } else if self.overlays.delete.is_some() {
                "Esc cancel · y delete"
            } else if matches!(self.overlays.rewind, Some(RewindState::Picker { .. })) {
                "Esc cancel · Enter select"
            } else if matches!(self.overlays.rewind, Some(RewindState::Confirm { .. })) {
                "Esc cancel · y rewind"
            } else if self.overlays.rename.is_some() {
                "Enter save · Esc close"
            } else if self.overlays.copy.is_some() {
                "Enter copy · Esc close"
            } else if self.overlays.status.is_some() {
                "Enter copy · Esc"
            } else if self.overlays.model.is_some() {
                "Enter select · Esc close"
            } else if mention_open {
                "Tab/Enter/→ insert · Esc"
            } else if slash_open {
                "Enter submit · Esc · Tab"
            } else {
                ""
            };
            if let Some(hint) = self
                .footer_context_hint(slash_open)
                .filter(|hint| UnicodeWidthStr::width(*hint) <= width)
            {
                footer = hint.to_string();
            } else if !compact.is_empty() {
                footer = if UnicodeWidthStr::width(compact) <= width {
                    compact.to_string()
                } else if self.permission.is_some()
                    || self.overlays.delete.is_some()
                    || matches!(self.overlays.rewind, Some(RewindState::Confirm { .. }))
                {
                    "y · Esc".to_string()
                } else {
                    "Enter · Esc".to_string()
                };
            }
        }
        let mode = super::super::permission_label(self.bypass, self.accept_edits);
        if UnicodeWidthStr::width(footer.as_str()) > width
            || ((self.bypass || self.accept_edits) && !footer.contains(mode))
        {
            let budget = width.saturating_sub(UnicodeWidthStr::width(mode) + 3);
            let prefix = footer.split(" · ").next().unwrap_or("");
            footer = if budget > 0 {
                format!("{} · {mode}", truncate_ellipsis(prefix, budget))
            } else {
                truncate_ellipsis(mode, width)
            };
        }
        paint_footer(&footer, self.bypass, self.accept_edits)
    }
}
