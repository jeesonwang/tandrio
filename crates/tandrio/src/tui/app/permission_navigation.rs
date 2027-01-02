//! Navigation belongs to a committed approval frame, never to a tool or a path alone.
use super::super::card::{permission_title, PERMISSION_DOUBLE_CLICK_MS};
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ApprovalTarget {
    Root,
    Agent { session_id: String, path: String },
}

#[derive(PartialEq, Eq)]
pub(super) struct ApprovalEntry {
    prompt_id: uuid::Uuid,
    session_epoch: u64,
    root: String,
    origin: ApprovalTarget,
    target: ApprovalTarget,
    rect: Option<Rect>,
}

#[derive(Default)]
enum ViewTransition {
    #[default]
    Unchanged,
    AwaitingPaint(Instant),
    Presented(Instant),
}

#[derive(Default)]
pub(super) struct ApprovalNavigation {
    entry: Option<(ApprovalEntry, Instant)>,
    switched: ViewTransition,
    // Layout changes invalidate page and pointer input but keep the same editor.
    layout: ViewTransition,
    // Keep ownership of the release even when an intervening event disarms the press.
    captured: bool,
    armed: bool,
    last_click: Option<(Rect, Instant)>,
}

pub(super) struct HeaderBudget {
    pub(super) count: String,
    pub(super) label: Option<&'static str>,
    pub(super) footer_nav: bool,
    pub(super) remaining: usize,
}

pub(super) fn full_navigation_label(short: &str) -> &str {
    match short {
        "F6 Agent" => "F6 View agent",
        "F6 Root" => "F6 View root",
        _ => short,
    }
}

impl HeaderBudget {
    // Only spend the space left by the operation, notice and page number.
    pub(super) fn upgrade(&mut self, pending: usize) {
        if !self.count.is_empty() {
            let available = self.remaining + self.count.width();
            for text in [
                format!(" · {pending} more pending"),
                format!(" · {pending} more"),
            ] {
                if text.width() <= available {
                    self.remaining = available - text.width();
                    self.count = text;
                    break;
                }
            }
        }
        if let Some(short) = self.label.filter(|_| !self.footer_nav) {
            let long = full_navigation_label(short);
            let extra = long.width() - short.width();
            if extra <= self.remaining {
                self.remaining -= extra;
                self.label = Some(long);
            }
        }
    }
}

pub(super) fn reserve_header(
    subject: &str,
    width: usize,
    target: Option<&ApprovalTarget>,
    pending: usize,
) -> HeaderBudget {
    let label = target.map(|target| match target {
        ApprovalTarget::Root => "F6 Root",
        ApprovalTarget::Agent { .. } => "F6 Agent",
    });
    let mut remaining = width.saturating_sub(subject.width());
    let mut count = if pending > 0 {
        format!(" +{pending}")
    } else {
        String::new()
    };
    let nav = label.map_or(0, |short| short.width() + 1);
    let footer_nav = label.is_some() && nav + count.width() > remaining;
    if !footer_nav {
        remaining = remaining.saturating_sub(nav);
    }
    if count.width() > remaining {
        count.clear();
    }
    remaining -= count.width();
    HeaderBudget {
        count,
        label,
        footer_nav,
        remaining,
    }
}

pub(super) fn approval_header_budget(
    subject: &str,
    width: usize,
    target: Option<&ApprovalTarget>,
    pending: usize,
) -> HeaderBudget {
    let mut budget = reserve_header(subject, width, target, pending);
    budget.upgrade(pending);
    budget
}

pub(super) struct ApprovalChrome {
    pub(super) title: String,
    pub(super) nav_rect: Option<Rect>,
}

pub(super) fn approval_chrome(
    title: &str,
    header: Rect,
    hint: &str,
    hint_area: Rect,
    budget: &HeaderBudget,
) -> ApprovalChrome {
    let mut title = format!("{title}{}", budget.count);
    let mut nav_rect = None;
    if let Some(label) = budget.label {
        if budget.footer_nav {
            if !hint_area.is_empty() && hint.width() <= usize::from(hint_area.width) {
                if let Some((prefix, nav)) = hint
                    .rsplit_once(" · ")
                    .filter(|(_, s)| s.starts_with("F6 "))
                {
                    let x = hint_area.x + (prefix.width() + " · ".width()) as u16;
                    nav_rect = Some(Rect::new(x, hint_area.y, nav.width() as u16, 1));
                }
            }
        } else if !header.is_empty() && title.width() + label.width() < usize::from(header.width) {
            let x = header.right() - label.width() as u16;
            nav_rect = Some(Rect::new(x, header.y, label.width() as u16, 1));
            title.push_str(&" ".repeat(header.width as usize - title.width() - label.width()));
            title.push_str(label);
        }
    }
    ApprovalChrome { title, nav_rect }
}

impl TuiView {
    fn approval_origin(&self) -> ApprovalTarget {
        match self.active_subagent_view() {
            Some(view) => ApprovalTarget::Agent {
                session_id: view.session_id.clone(),
                path: view.agent_path.clone(),
            },
            None => ApprovalTarget::Root,
        }
    }

    pub(super) fn approval_agent_is_live(&self, id: &str, path: &str) -> bool {
        if id.trim().is_empty()
            || id == self.root_session_id
            || path == "/root"
            || tools::AgentPath::parse_absolute(path).is_err()
        {
            return false;
        }
        // An ID at another path or a second ID at this path is ambiguous.
        let mut matching = self
            .subagents
            .iter()
            .filter(|row| row.session_id == id || row.canonical_path == path);
        matching.next().is_some_and(|row| {
            row.root_session_id == self.root_session_id
                && row.session_id == id
                && row.canonical_path == path
                && row.resident
                && row.status != tools::AgentStatus::Shutdown
        }) && matching.next().is_none()
    }

    pub(super) fn approval_target(&self) -> Option<ApprovalTarget> {
        let card = self.permission.as_ref()?;
        card.prompt_id?;
        if card.focus != PermissionFocus::Review
            || card.guidance_active
            || self.root_session_id.trim().is_empty()
            || card.root_session_id != self.root_session_id
            || (!self.permission_root_session_id.is_empty()
                && self.permission_root_session_id != self.root_session_id)
        {
            return None;
        }
        let current = self.active_subagent_view();
        // The current view may be frozen history. Only a child destination
        // needs a live snapshot; returning to the bound root never does.
        if card.source_agent_id.is_none() {
            return current.map(|_| ApprovalTarget::Root);
        }
        let id = card.source_session_id.as_ref()?;
        let path = card.source_agent_path.as_ref()?;
        if current.is_some_and(|view| view.session_id == *id && view.agent_path == *path) {
            return None;
        }
        self.approval_agent_is_live(id, path)
            .then(|| ApprovalTarget::Agent {
                session_id: id.clone(),
                path: path.clone(),
            })
    }

    pub(crate) fn approval_tool_line(&self, card: &PermissionCardState, width: usize) -> String {
        card.header_tool_line_in(width, self.active_subagent_view().is_some())
    }

    pub(crate) fn approval_heading(
        &self,
        layout: &CardLayout,
        unavailable_hint: Option<&str>,
    ) -> String {
        let Some(hint) = unavailable_hint else {
            return permission_title(layout.outer.width).into();
        };
        let width = if layout.header.height > 0 {
            layout.header.width
        } else {
            layout.outer.width
        } as usize;
        let Some(card) = self.permission.as_ref() else {
            return String::new();
        };
        if card.focus != PermissionFocus::Review {
            return truncate_cols("Tab review approval", width);
        }
        let verb = if card.guidance_active { "back" } else { "deny" };
        let short = format!("{hint} · Esc");
        if short.width() + 1 + verb.len() <= width {
            format!("{short} {verb}")
        } else if short.width() <= width {
            short
        } else {
            truncate_cols(hint, width)
        }
    }

    pub(super) fn approval_entry(
        &self,
        target: ApprovalTarget,
        rect: Option<Rect>,
    ) -> Option<ApprovalEntry> {
        Some(ApprovalEntry {
            prompt_id: self.permission.as_ref()?.prompt_id?,
            session_epoch: self.session_epoch,
            root: self.root_session_id.clone(),
            origin: self.approval_origin(),
            target,
            rect,
        })
    }

    pub(super) fn commit_approval_navigation(&mut self, entry: Option<ApprovalEntry>) {
        let nav = &mut self.approval_navigation;
        if nav.entry.as_ref().map(|(e, _)| e) != entry.as_ref() {
            nav.armed = false;
            nav.entry = entry.map(|e| (e, Instant::now()));
        }
        // Even a committed frame without card space ends the transition. The
        // layout guard still blocks approval, but fresh denial must work.
        for transition in [&mut nav.switched, &mut nav.layout] {
            if matches!(transition, ViewTransition::AwaitingPaint(_)) {
                *transition = ViewTransition::Presented(Instant::now());
            }
        }
    }

    pub(crate) fn clear_approval_navigation(&mut self) {
        // Both the captured gesture and double-click window belong to this request.
        self.approval_layout = None;
        self.approval_navigation = ApprovalNavigation::default();
    }

    pub(super) fn recheck_approval_entry(&mut self) {
        if self
            .approval_navigation
            .entry
            .as_ref()
            .is_some_and(|(entry, _)| {
                self.approval_target().as_ref() != Some(&entry.target)
                    || self.approval_origin() != entry.origin
            })
        {
            self.invalidate_approval_entry();
        }
    }

    pub(super) fn invalidate_approval_entry(&mut self) {
        self.approval_navigation.entry = None;
        self.approval_navigation.armed = false;
    }

    pub(crate) fn fresh_transition_cancel(&self, event: &Event, captured_at: Instant) -> bool {
        if !matches!(event, Event::Key(key) if ctrl_char(key, 'c') && key.kind == KeyEventKind::Press)
        {
            return false;
        }
        matches!(self.approval_navigation.switched, ViewTransition::AwaitingPaint(at) if captured_at >= at)
    }

    pub(super) fn note_approval_reflow(&mut self) {
        self.approval_navigation.layout = ViewTransition::AwaitingPaint(Instant::now());
    }

    pub(crate) fn stale_approval_layout(&self, captured_at: Instant) -> bool {
        self.approval_navigation.layout.stale(captured_at)
    }

    pub(super) fn stale_approval_input(&self, captured_at: Instant) -> bool {
        self.approval_navigation.switched.stale(captured_at)
    }
}

impl ViewTransition {
    fn stale(&self, captured_at: Instant) -> bool {
        match *self {
            ViewTransition::Unchanged => false,
            ViewTransition::AwaitingPaint(_) => true,
            ViewTransition::Presented(at) => captured_at < at,
        }
    }
}

impl TuiView {
    pub(crate) fn activate_approval_navigation(&mut self, captured_at: Instant) -> bool {
        let Some((entry, at)) = &self.approval_navigation.entry else {
            return false;
        };
        if !self.permission_frame_drawn
            || captured_at < *at
            || self.stale_approval_input(captured_at)
            || self.session_epoch != entry.session_epoch
            || self.root_session_id != entry.root
            || self.permission.as_ref().and_then(|p| p.prompt_id) != Some(entry.prompt_id)
            || self.approval_origin() != entry.origin
        {
            return false;
        }
        let target = entry.target.clone();
        if !self.switch_approval_view(&target) {
            return false;
        }
        self.invalidate_approval_view();
        true
    }

    pub(super) fn invalidate_approval_view(&mut self) {
        if self.permission.is_none() {
            return;
        }
        self.invalidate_permission_input();
        self.approval_navigation.switched = ViewTransition::AwaitingPaint(Instant::now());
        self.cancel_pointer_capture();
        self.permission_text_selection = None;
        self.pointer_position = None;
        self.approval_layout = None;
        self.geometry.card_layout = None;
        self.permission_frame_drawn = false;
        let at_root = self.active_subagent_view().is_none();
        if let Some(card) = self.permission.as_mut() {
            // A collapsed tool paints only its header. Keep the inline diff in that case.
            card.root_edit_visible = card
                .root_edit_entry
                .filter(|id| {
                    at_root
                        && !card.inline_edit.is_empty()
                        && matches!(
                            self.transcript.entry(*id),
                            Some(TranscriptEntry::Tool {
                                collapsed: false,
                                status: ToolStatus::AwaitingApproval,
                                display: Some(tools::ToolDisplayData::Edit(_)),
                                ..
                            })
                        )
                })
                .map(|_| false);
            card.hovered = None;
        }
        self.dirty = true;
    }

    pub(super) fn approval_mouse(&mut self, mouse: MouseEvent, captured_at: Instant) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        let nav = &mut self.approval_navigation;
        let hit = nav
            .entry
            .as_ref()
            .filter(|(_, at)| captured_at >= *at)
            .and_then(|(entry, _)| entry.rect)
            .filter(|rect| rect.contains(pos));
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let double = nav.last_click.is_some_and(|(rect, at)| {
                    (rect.contains(pos) || hit.is_some())
                        && captured_at.saturating_duration_since(at).as_millis()
                            <= PERMISSION_DOUBLE_CLICK_MS
                });
                nav.captured = double || hit.is_some();
                nav.armed = !double && hit.is_some();
                if !nav.captured {
                    return false;
                }
                self.permission_press = None;
                self.last_permission_click = None;
                self.permission_text_selection = None;
                self.text_selection = None;
            }
            MouseEventKind::Drag(MouseButton::Left) if nav.captured => nav.armed &= hit.is_some(),
            MouseEventKind::Up(MouseButton::Left) if nav.captured => {
                nav.captured = false;
                let armed = std::mem::take(&mut nav.armed);
                if let Some(rect) = hit.filter(|_| armed) {
                    if self.activate_approval_navigation(captured_at) {
                        self.approval_navigation.last_click = Some((rect, captured_at));
                    }
                }
            }
            MouseEventKind::Moved => {
                nav.armed = false;
                nav.captured = false;
                return false;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval8c_header_budget_boundaries() {
        let subject = "Run · /root/reviewer";
        let agent = ApprovalTarget::Agent {
            session_id: "a".into(),
            path: "/root/reviewer".into(),
        };
        for (target, short, long) in [
            (&agent, "F6 Agent", "F6 View agent"),
            (&ApprovalTarget::Root, "F6 Root", "F6 View root"),
        ] {
            for n in [0, 2, 12] {
                for width in 20..=80 {
                    let b = approval_header_budget(subject, width, Some(target), n);
                    let min_count = if n == 0 { 0 } else { format!(" +{n}").width() };
                    let fits = width >= 20 + short.width() + 1 + min_count;
                    assert_eq!(b.footer_nav, !fits);
                    if fits {
                        assert_eq!(b.count.is_empty(), n == 0);
                        let room = width - 20 - b.count.width();
                        assert_eq!(
                            b.label,
                            Some(if room > long.width() { long } else { short })
                        );
                        assert_eq!(b.remaining + b.label.unwrap().width() + 1, room);
                    }
                }
            }
        }
    }
}
