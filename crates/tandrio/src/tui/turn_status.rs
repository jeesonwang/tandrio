use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use shell::{SessionEvent, SessionOperation};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::transcript::subagent_action;
use super::{fmt_tokens, theme_paint};
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::{palette, Palette};
#[cfg(test)]
use crate::tui::{ACCENT_PRIMARY, DIM, FAILED};
use crate::ui::UiOperation;

pub(crate) const STATUS_ANIMATION_INTERVAL: Duration = Duration::from_millis(133);
pub(super) const STATUS_SPINNER_FRAMES: [&str; 10] =
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const PULSE_STEPS: u64 = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActivityKind {
    WaitingForResponse,
    Thinking,
    Responding,
    WritingToolCall {
        tool_index: u32,
        name: Option<String>,
    },
    Retrying {
        request_id: String,
        attempt: u32,
        max_retries: u32,
        delay: Duration,
        wait_started_at: Instant,
        reason: sampler::RetryReasonKind,
    },
}

struct ActivityState {
    kind: ActivityKind,
    started_at: Instant,
}

struct RunningToolState {
    call_id: String,
    label: String,
    started_at: Instant,
}

struct OperationState<T> {
    kind: T,
    started_at: Instant,
}

struct VisibleLine {
    spinner: &'static str,
    color: Color,
    accent: (u8, u8, u8),
    label: String,
    can_shorten: bool,
    started_at: Instant,
    show_stop: bool,
    operation: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ActivityCounts {
    pub subagents: usize,
    pub tasks: usize,
}

impl ActivityCounts {
    fn is_empty(self) -> bool {
        self.subagents == 0 && self.tasks == 0
    }

    fn summary(self, compact: bool, commands: bool) -> String {
        let mut parts = Vec::with_capacity(2);
        if self.subagents > 0 {
            let plural = if self.subagents == 1 { "" } else { "s" };
            let status = if compact { "" } else { " active" };
            let link = if commands { " · /subagents" } else { "" };
            parts.push(format!("{} subagent{plural}{status}{link}", self.subagents));
        }
        if self.tasks > 0 {
            let plural = if self.tasks == 1 { "" } else { "s" };
            let label = if compact { "task" } else { "background task" };
            let status = if compact { "" } else { " running" };
            let link = if commands { " · /tasks" } else { "" };
            parts.push(format!("{} {label}{plural}{status}{link}", self.tasks));
        }
        let mut text = parts.join(" · ");
        if commands && !compact && parts.len() == 1 {
            text.push_str(" to view");
        }
        text
    }

    fn idle_line(self, width: usize, style: Style) -> Option<Line<'static>> {
        if self.is_empty() {
            return None;
        }
        // Drop the extra wording, then the commands. Never clip a slash command.
        [(false, true), (true, true), (true, false)]
            .into_iter()
            .map(|(compact, commands)| format!("• {}", self.summary(compact, commands)))
            .find(|text| text.width() <= width)
            .map(|text| Line::styled(text, style))
    }

    fn turn_suffix(
        self,
        width: usize,
        spinner: &str,
        visible: &VisibleLine,
        rights: &[String],
    ) -> String {
        if self.is_empty() {
            return String::new();
        }
        let full = format!(" · {}", self.summary(false, false));
        if status_cols(spinner, &visible.label, rights) + full.width() <= width {
            return full;
        }
        // Keep enough of a long tool label to identify the foreground action.
        const MIN_LABEL_COLS: usize = 12;
        let compact = format!(" · {}", self.summary(true, false));
        let label_width = visible.label.width();
        let reserved = if visible.can_shorten {
            label_width.min(MIN_LABEL_COLS)
        } else {
            label_width
        };
        if spinner.width() + reserved + compact.width() <= width {
            return compact;
        }
        String::new()
    }
}

pub(crate) struct TurnStatus {
    turn_started_at: Option<Instant>,
    activity: Option<ActivityState>,
    latest_retry_request: Option<(String, u32)>,
    retired_retry_requests: HashSet<String>,
    running_tools: Vec<RunningToolState>,
    shell_operation: Option<OperationState<SessionOperation>>,
    reviews: Vec<OperationState<SessionOperation>>,
    ui_operation: Option<OperationState<UiOperation>>,
    writing_tool_names: HashMap<u32, String>,
    cancelling_started_at: Option<Instant>,
    permission_started_at: Option<Instant>,
    animation_tick: u64,
    last_animation_frame: Instant,
}

impl Default for TurnStatus {
    fn default() -> Self {
        Self {
            turn_started_at: None,
            activity: None,
            latest_retry_request: None,
            retired_retry_requests: HashSet::new(),
            running_tools: Vec::new(),
            shell_operation: None,
            reviews: Vec::new(),
            ui_operation: None,
            writing_tool_names: HashMap::new(),
            cancelling_started_at: None,
            permission_started_at: None,
            animation_tick: 0,
            last_animation_frame: Instant::now(),
        }
    }
}

impl TurnStatus {
    pub(crate) fn begin_turn(&mut self, now: Instant) {
        self.clear();
        self.turn_started_at = Some(now);
        self.set_activity(ActivityKind::WaitingForResponse, now);
    }

    pub(crate) fn apply_event(&mut self, event: &SessionEvent, now: Instant) {
        match event {
            SessionEvent::Error { .. } | SessionEvent::TurnEnded { .. } => {
                self.clear();
                return;
            }
            SessionEvent::OperationStarted { operation } => {
                self.start_shell_operation(*operation, now);
                return;
            }
            SessionEvent::OperationFinished { operation } => {
                self.finish_shell_operation(*operation);
                return;
            }
            _ => {}
        }
        if self.cancelling_started_at.is_some() {
            if let SessionEvent::ToolFinished { call_id, .. } = event {
                self.remove_running_tool(call_id);
            }
            return;
        }
        match event {
            // Configuration does not change the current turn's activity or timer.
            SessionEvent::ConfigCommitted { .. } => {}
            SessionEvent::StreamStarted => {
                self.writing_tool_names.clear();
                self.set_activity(ActivityKind::WaitingForResponse, now);
            }
            SessionEvent::ReasoningStarted | SessionEvent::ReasoningDelta { .. } => {
                self.set_activity(ActivityKind::Thinking, now);
            }
            SessionEvent::TextDelta { .. } => {
                self.set_activity(ActivityKind::Responding, now);
            }
            SessionEvent::ToolCallWriting { tool_index, name } => {
                if let Some(name) = name {
                    self.writing_tool_names.insert(*tool_index, name.clone());
                }
                let name = name
                    .clone()
                    .or_else(|| self.writing_tool_names.get(tool_index).cloned());
                self.set_activity(
                    ActivityKind::WritingToolCall {
                        tool_index: *tool_index,
                        name,
                    },
                    now,
                );
            }
            SessionEvent::Retrying {
                request_id,
                attempt,
                max_retries,
                delay,
                reason,
            } => {
                if self.retired_retry_requests.contains(request_id) {
                    return;
                }
                match &self.latest_retry_request {
                    Some((active_id, active_attempt)) if active_id == request_id => {
                        if *attempt <= *active_attempt {
                            return;
                        }
                    }
                    Some((_, _)) => {
                        if let Some((old_id, _)) = self.latest_retry_request.take() {
                            self.retired_retry_requests.insert(old_id);
                        }
                    }
                    None => {}
                }
                // The transcript settles unfinished calls at this same retry boundary.
                self.running_tools.clear();
                self.latest_retry_request = Some((request_id.clone(), *attempt));
                self.set_activity(
                    ActivityKind::Retrying {
                        request_id: request_id.clone(),
                        attempt: *attempt,
                        max_retries: *max_retries,
                        delay: *delay,
                        wait_started_at: now,
                        reason: *reason,
                    },
                    now,
                );
            }
            SessionEvent::RetryAttemptStarted {
                request_id,
                attempt,
            } => {
                let matches_latest = self.latest_retry_request.as_ref().is_some_and(
                    |(active_id, active_attempt)| {
                        active_id == request_id && *active_attempt == *attempt
                    },
                );
                let waiting_on_retry = matches!(
                    self.activity.as_ref().map(|a| &a.kind),
                    Some(ActivityKind::Retrying {
                        request_id: cur_id,
                        attempt: cur_attempt,
                        ..
                    }) if cur_id == request_id && *cur_attempt == *attempt
                );
                if matches_latest && waiting_on_retry {
                    self.set_activity(ActivityKind::WaitingForResponse, now);
                }
            }
            SessionEvent::ToolCallPrepared {
                call_id,
                name,
                summary,
                ..
            }
            | SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
                ..
            } => {
                self.start_running_tool(call_id, name, summary, now);
            }
            SessionEvent::ToolFinished { call_id, .. } => {
                if self.remove_running_tool(call_id) && self.running_tools.is_empty() {
                    self.set_activity(ActivityKind::WaitingForResponse, now);
                }
            }
            SessionEvent::Error { .. }
            | SessionEvent::TurnEnded { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. } => unreachable!(),
            SessionEvent::ReasoningFinished { .. }
            | SessionEvent::ToolOutputDelta { .. }
            | SessionEvent::ToolOutputBytes { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptStarted { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::PromptCompletedBeforeStart { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::CompactionCompleted { .. }
            | SessionEvent::ToolPhaseChanged { .. }
            | SessionEvent::ToolCallReconciled { .. }
            | SessionEvent::SkillInvocationUpdated { .. }
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::TurnPreparing { .. }
            | SessionEvent::SubagentUpdated { .. }
            | SessionEvent::SubagentStatusChanged { .. }
            | SessionEvent::AgentMessageReceived { .. }
            | SessionEvent::SubagentTranscript { .. }
            | SessionEvent::CommandsChanged { .. }
            | SessionEvent::Notice { .. }
            | SessionEvent::TodosUpdated { .. }
            | SessionEvent::ImagesOmitted
            | SessionEvent::ModelWindows { .. }
            | SessionEvent::ForkBarrier { .. }
            | SessionEvent::OutputBarrier { .. }
            | SessionEvent::HistoryPosition { .. }
            | SessionEvent::DisplayStarted { .. }
            | SessionEvent::CompactionStarted { .. }
            | SessionEvent::CompactionSummary { .. }
            | SessionEvent::CompactionFinished { .. }
            | SessionEvent::CommandTerminal { .. }
            | SessionEvent::ToolTerminalAvailable { .. }
            | SessionEvent::Stopped { .. }
            | SessionEvent::InteractionOpened { .. }
            | SessionEvent::InteractionClosed { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. }
            | SessionEvent::ForegroundBashSpawned { .. }
            | SessionEvent::ForegroundBashCleared { .. }
            | SessionEvent::EffectivePermissionModeChanged { .. } => {}
            SessionEvent::BackgroundWakeStarted { .. } => {
                self.begin_turn(now);
            }
        }
    }

    pub(crate) fn set_activity(&mut self, next: ActivityKind, now: Instant) {
        if let Some(current) = &mut self.activity {
            if let (
                ActivityKind::WritingToolCall {
                    tool_index: current_index,
                    name: current_name,
                },
                ActivityKind::WritingToolCall {
                    tool_index: next_index,
                    name: next_name,
                },
            ) = (&mut current.kind, &next)
            {
                if current_index == next_index {
                    if next_name.is_some() {
                        *current_name = next_name.clone();
                    }
                    return;
                }
            }
            if current.kind == next {
                return;
            }
        }
        self.activity = Some(ActivityState {
            kind: next,
            started_at: now,
        });
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    pub(crate) fn set_cancelling(&mut self, now: Instant) {
        self.cancelling_started_at = Some(now);
        if let Some((old_id, _)) = self.latest_retry_request.take() {
            self.retired_retry_requests.insert(old_id);
        }
        if matches!(
            self.activity.as_ref().map(|a| &a.kind),
            Some(ActivityKind::Retrying { .. })
        ) {
            self.activity = Some(ActivityState {
                kind: ActivityKind::WaitingForResponse,
                started_at: now,
            });
        }
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    pub(crate) fn clear_cancelling(&mut self) {
        self.cancelling_started_at = None;
    }

    pub(crate) fn set_ui_operation(&mut self, operation: Option<UiOperation>, now: Instant) {
        self.ui_operation = operation.map(|kind| OperationState {
            kind,
            started_at: now,
        });
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    pub(crate) fn set_permission_waiting(&mut self, waiting: bool, now: Instant) {
        self.permission_started_at = waiting.then_some(now);
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    pub(crate) fn clear(&mut self) {
        self.turn_started_at = None;
        self.activity = None;
        self.latest_retry_request = None;
        self.retired_retry_requests.clear();
        self.running_tools.clear();
        self.writing_tool_names.clear();
        self.shell_operation = None;
        self.reviews.clear();
        self.cancelling_started_at = None;
        self.permission_started_at = None;
    }

    pub(crate) fn animation_active(&self) -> bool {
        self.activity.is_some()
            || !self.running_tools.is_empty()
            || self.shell_operation.is_some()
            || !self.reviews.is_empty()
            || self.ui_operation.is_some()
            || self.cancelling_started_at.is_some()
            || self.permission_started_at.is_some()
    }

    pub(crate) fn animation_tick(&self) -> u64 {
        self.animation_tick
    }

    pub(crate) fn streaming_reply_active(&self) -> bool {
        if self.permission_started_at.is_some()
            || self.cancelling_started_at.is_some()
            || self.ui_operation.is_some()
            || self.shell_operation.is_some()
            || !self.reviews.is_empty()
            || !self.running_tools.is_empty()
        {
            return false;
        }
        matches!(
            self.activity.as_ref().map(|a| &a.kind),
            Some(ActivityKind::Responding)
        )
    }

    pub(crate) fn advance(&mut self, now: Instant) -> bool {
        if !self.animation_active()
            || now.saturating_duration_since(self.last_animation_frame) < STATUS_ANIMATION_INTERVAL
        {
            return false;
        }
        self.animation_tick = self.animation_tick.wrapping_add(1);
        self.last_animation_frame = now;
        true
    }

    #[cfg(test)]
    pub(crate) fn line(
        &self,
        now: Instant,
        width: usize,
        used_tokens: Option<u64>,
    ) -> Option<Line<'static>> {
        self.line_for_theme(
            now,
            width,
            used_tokens,
            ThemePreference::Oscura,
            ActivityCounts::default(),
        )
    }

    pub(super) fn line_for_theme(
        &self,
        now: Instant,
        width: usize,
        used_tokens: Option<u64>,
        theme: ThemePreference,
        counts: ActivityCounts,
    ) -> Option<Line<'static>> {
        let colors = palette(theme);
        let dim = Style::default().fg(rgb(colors.dim));
        let Some(visible) = self.visible_line(now, &colors, width) else {
            return counts.idle_line(width, dim);
        };
        let elapsed_at = if visible.operation {
            visible.started_at
        } else {
            self.turn_started_at.unwrap_or(visible.started_at)
        };
        let elapsed = format_elapsed(now.saturating_duration_since(elapsed_at));
        let spinner_text = format!("{} ", visible.spinner);
        let mut rights = vec![elapsed];
        if let Some(used) = used_tokens {
            rights.push(format!("⇣{}", fmt_tokens(used)));
        }
        if visible.show_stop {
            rights.push("Ctrl+C stop".to_string());
        }
        let spinner_w = UnicodeWidthStr::width(spinner_text.as_str());
        let hint = counts.turn_suffix(width, &spinner_text, &visible, &rights);
        let width = width.saturating_sub(hint.width());
        while !rights.is_empty() && status_cols(&spinner_text, &visible.label, &rights) > width {
            rights.pop();
        }
        let right = rights.join("  ");
        let right_w = UnicodeWidthStr::width(right.as_str());
        let gap = usize::from(!right.is_empty());
        let label_budget = width
            .saturating_sub(spinner_w)
            .saturating_sub(gap)
            .saturating_sub(right_w);
        let label = if hint.is_empty() {
            truncate_cols(&visible.label, label_budget)
        } else {
            truncate_ellipsis(&visible.label, label_budget)
        };
        let left_w = spinner_w + UnicodeWidthStr::width(label.as_str());
        let pad = if right.is_empty() {
            0
        } else {
            width.saturating_sub(left_w).saturating_sub(right_w)
        };
        let mut spans = vec![Span::styled(
            spinner_text,
            Style::default()
                .fg(visible.color)
                .add_modifier(Modifier::BOLD),
        )];
        spans.extend(sweep_spans(
            &label,
            visible.accent,
            self.animation_tick,
            theme,
        ));
        if !hint.is_empty() {
            spans.push(Span::styled(hint, dim));
        }
        if pad > 0 || !right.is_empty() {
            spans.push(Span::styled(format!("{}{right}", " ".repeat(pad)), dim));
        }
        Some(Line::from(spans))
    }

    fn visible_line(&self, now: Instant, colors: &Palette, width: usize) -> Option<VisibleLine> {
        let spinner =
            STATUS_SPINNER_FRAMES[self.animation_tick as usize % STATUS_SPINNER_FRAMES.len()];
        if let Some(started_at) = self.permission_started_at {
            return Some(VisibleLine {
                spinner: "◆",
                color: pulse_color(self.animation_tick, colors),
                accent: colors.accent_primary,
                label: "Waiting for approval…".to_string(),
                can_shorten: false,
                started_at,
                show_stop: false,
                operation: false,
            });
        }
        if let Some(started_at) = self.cancelling_started_at {
            return Some(VisibleLine {
                spinner,
                color: rgb(colors.failed),
                accent: colors.failed,
                label: "Cancelling…".to_string(),
                can_shorten: false,
                started_at,
                show_stop: false,
                operation: false,
            });
        }
        if let Some(op) = self.ui_operation.as_ref() {
            let yield_to_compacting = matches!(op.kind, UiOperation::SwitchingModel { .. })
                && matches!(
                    self.shell_operation.as_ref().map(|shell| shell.kind),
                    Some(SessionOperation::Compacting)
                );
            if !yield_to_compacting {
                let (color, label, show_stop) = ui_operation_style(&op.kind, colors);
                return Some(VisibleLine {
                    spinner,
                    color: rgb(color),
                    accent: color,
                    label,
                    can_shorten: false,
                    started_at: op.started_at,
                    show_stop,
                    operation: true,
                });
            }
        }
        if let Some(op) = self
            .shell_operation
            .as_ref()
            .or_else(|| self.reviews.last())
        {
            let (color, label, show_stop) = shell_operation_style(op.kind, colors);
            return Some(VisibleLine {
                spinner,
                color: rgb(color),
                accent: color,
                label,
                can_shorten: false,
                started_at: op.started_at,
                show_stop,
                operation: true,
            });
        }
        if let Some(tool) = self.running_tools.last() {
            return Some(VisibleLine {
                spinner,
                color: rgb(colors.ok),
                accent: colors.ok,
                label: tool.label.clone(),
                can_shorten: true,
                started_at: tool.started_at,
                show_stop: true,
                operation: false,
            });
        }
        let activity = self.activity.as_ref()?;
        let label_width = width.saturating_sub(spinner.width() + 1);
        let (color, label) = activity_style_and_label(&activity.kind, now, colors, label_width);
        Some(VisibleLine {
            spinner,
            color: rgb(color),
            accent: color,
            label,
            can_shorten: !matches!(activity.kind, ActivityKind::Retrying { .. }),
            started_at: activity.started_at,
            show_stop: true,
            operation: false,
        })
    }

    fn start_shell_operation(&mut self, operation: SessionOperation, now: Instant) {
        let op = OperationState {
            kind: operation,
            started_at: now,
        };
        // Concurrent tool calls can complete out of order.
        if matches!(
            operation,
            SessionOperation::ReviewingCommand | SessionOperation::ReviewingTool
        ) {
            self.reviews.push(op);
        } else {
            self.shell_operation = Some(op);
        }
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    fn finish_shell_operation(&mut self, operation: SessionOperation) {
        if let Some(i) = self.reviews.iter().position(|op| op.kind == operation) {
            self.reviews.remove(i);
            return;
        }
        if self
            .shell_operation
            .as_ref()
            .is_some_and(|current| current.kind == operation)
        {
            self.shell_operation = None;
        }
    }

    fn start_running_tool(&mut self, call_id: &str, name: &str, summary: &str, now: Instant) {
        self.running_tools.retain(|tool| tool.call_id != call_id);
        self.running_tools.push(RunningToolState {
            call_id: call_id.to_string(),
            label: running_tool_label(name, summary),
            started_at: now,
        });
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    fn remove_running_tool(&mut self, call_id: &str) -> bool {
        let before = self.running_tools.len();
        self.running_tools.retain(|tool| tool.call_id != call_id);
        self.running_tools.len() != before
    }
}

fn activity_style_and_label(
    kind: &ActivityKind,
    now: Instant,
    colors: &Palette,
    label_width: usize,
) -> ((u8, u8, u8), String) {
    match kind {
        ActivityKind::WaitingForResponse => (colors.dim, "Waiting for response…".to_string()),
        ActivityKind::Thinking => (colors.accent_primary, "Thinking…".to_string()),
        ActivityKind::Responding => (colors.running, "Responding…".to_string()),
        ActivityKind::WritingToolCall { name, .. } => {
            (colors.writing, writing_tool_label(name.as_deref()))
        }
        ActivityKind::Retrying {
            attempt,
            max_retries,
            delay,
            wait_started_at,
            reason,
            ..
        } => {
            let remaining = delay.saturating_sub(now.saturating_duration_since(*wait_started_at));
            let full = reason.format_retry_line(*attempt, *max_retries, remaining);
            if full.width() <= label_width {
                return (colors.retrying, full);
            }
            let secs = remaining.as_millis().div_ceil(1000);
            let short = format!("retry {attempt}/{max_retries} in {secs}s");
            if short.width() <= label_width {
                (colors.retrying, short)
            } else {
                (colors.retrying, format!("{attempt}/{max_retries} {secs}s"))
            }
        }
    }
}

fn running_tool_label(name: &str, summary: &str) -> String {
    if name == "todo_write" {
        return writing_tool_label(Some(name));
    }
    if name == "ask_user" && matches!(summary.trim(), "" | "ask_user") {
        return "Asking user…".into();
    }
    if let Some(action) = subagent_action(name, summary) {
        return format!("{action}…");
    }
    summary
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map_or_else(|| format!("Running {name}…"), str::to_owned)
}

fn writing_tool_label(name: Option<&str>) -> String {
    match name {
        Some("write_file" | "write") => "Writing file…".to_string(),
        Some("edit_file" | "edit" | "apply_patch" | "hashline_edit") => "Writing edit…".to_string(),
        Some("bash" | "run_terminal_command" | "run_terminal_cmd") => {
            "Writing command…".to_string()
        }
        Some("todo_write") => "Updating todos…".to_string(),
        Some(name) => match subagent_action(name, "") {
            Some(action) => format!("{action}…"),
            None => format!("Preparing {}…", name.replace('_', " ")),
        },
        None => "Preparing tool…".to_string(),
    }
}

fn ui_operation_style(kind: &UiOperation, colors: &Palette) -> ((u8, u8, u8), String, bool) {
    match kind {
        UiOperation::Loading => (colors.accent_primary, "Loading session…".to_string(), false),
        UiOperation::Clearing => (colors.writing, "Clearing session…".to_string(), false),
        UiOperation::Forking => (colors.accent_primary, "Forking session…".to_string(), false),
        UiOperation::SwitchingModel { target } => (
            colors.accent_primary,
            format!("Preparing context for {target}…"),
            true,
        ),
    }
}

fn shell_operation_style(kind: SessionOperation, colors: &Palette) -> ((u8, u8, u8), String, bool) {
    match kind {
        SessionOperation::ReviewingCommand => {
            (colors.accent_primary, "Reviewing command…".to_owned(), true)
        }
        SessionOperation::ReviewingTool => {
            (colors.accent_primary, "Reviewing tool…".to_owned(), true)
        }
        SessionOperation::Compacting => (colors.accent_primary, "Compacting…".to_string(), true),
        SessionOperation::Rewinding => (colors.retrying, "Rewinding…".to_string(), false),
    }
}

fn status_cols(spinner: &str, label: &str, rights: &[String]) -> usize {
    let left = UnicodeWidthStr::width(spinner) + UnicodeWidthStr::width(label);
    if rights.is_empty() {
        return left;
    }
    left + 1 + UnicodeWidthStr::width(rights.join("  ").as_str())
}

fn truncate_cols(text: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    for grapheme in text.graphemes(true) {
        let w = grapheme.width();
        if cols.saturating_add(w) > max_cols {
            break;
        }
        out.push_str(grapheme);
        cols = cols.saturating_add(w);
    }
    out
}

fn format_elapsed(duration: Duration) -> String {
    super::transcript::format_worked(duration)
}

fn pulse_color(animation_tick: u64, colors: &Palette) -> Color {
    let phase = animation_tick % PULSE_STEPS;
    let half = PULSE_STEPS / 2;
    let strength = if phase <= half {
        phase
    } else {
        PULSE_STEPS - phase
    };
    let dim = colors.dim;
    let accent = colors.accent_primary;
    Color::Rgb(
        blend_channel(dim.0, accent.0, strength, half),
        blend_channel(dim.1, accent.1, strength, half),
        blend_channel(dim.2, accent.2, strength, half),
    )
}

fn blend_channel(from: u8, to: u8, numerator: u64, denominator: u64) -> u8 {
    let from = u64::from(from);
    let to = u64::from(to);
    ((from * (denominator - numerator) + to * numerator) / denominator) as u8
}

const SWEEP_TICKS: u64 = 15;

fn sweep_spans(
    text: &str,
    accent: (u8, u8, u8),
    tick: u64,
    theme: ThemePreference,
) -> Vec<Span<'static>> {
    if text.is_empty() {
        return Vec::new();
    }
    let label_width = UnicodeWidthStr::width(text) as f64;
    let half = (label_width * 0.1).max(3.0);
    let period = label_width + 2.0 * half;
    let t = (tick % SWEEP_TICKS) as f64 / SWEEP_TICKS as f64;
    let pos = t * period;
    let trough_rgb = theme_paint(theme).blend_bg;
    let trough = (
        blend_channel(accent.0, trough_rgb.0, 1, 2),
        blend_channel(accent.1, trough_rgb.1, 1, 2),
        blend_channel(accent.2, trough_rgb.2, 1, 2),
    );
    let mut col = 0.0;
    let mut spans = Vec::new();
    for grapheme in text.graphemes(true) {
        let w = grapheme.width() as f64;
        let center = col + w / 2.0;
        let dist = ((center - pos).abs() / half).min(1.0);
        let intensity = 0.5 * (1.0 + (std::f64::consts::PI * dist).cos());
        let num = (intensity * 256.0).round() as u64;
        let num = num.min(256);
        let rgb = (
            blend_channel(trough.0, accent.0, num, 256),
            blend_channel(trough.1, accent.1, num, 256),
            blend_channel(trough.2, accent.2, num, 256),
        );
        spans.push(Span::styled(
            grapheme.to_owned(),
            Style::default().fg(Color::Rgb(rgb.0, rgb.1, rgb.2)),
        ));
        col += w;
    }
    spans
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

#[cfg(test)]
mod tests {
    #[test]
    fn paid_source_before_start_terminal_keeps_running_status() {
        let started = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(started);
        status.apply_event(
            &SessionEvent::TextDelta {
                text: "current".into(),
            },
            started,
        );
        status.apply_event(
            &SessionEvent::PromptCompletedBeforeStart {
                report_idle: false,
                prompt_id: "queued".into(),
                outcome: shell::TurnOutcome::Cancelled,
            },
            started,
        );
        assert_eq!(status.turn_started_at, Some(started));
        assert_eq!(
            status.activity.as_ref().unwrap().kind,
            ActivityKind::Responding
        );
    }

    use std::time::Duration;

    use shell::{SessionEvent, SessionOperation, TurnOutcome};

    use crate::ui::UiOperation;

    use super::*;

    fn line_text(
        status: &TurnStatus,
        now: Instant,
        width: usize,
        used_tokens: Option<u64>,
    ) -> String {
        status
            .line(now, width, used_tokens)
            .expect("status line")
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn activity_hint_fits_the_column_without_splitting_commands_or_counts() {
        let now = Instant::now();
        let counts = ActivityCounts {
            subagents: 3,
            tasks: 2,
        };
        let mut status = TurnStatus::default();
        let render = |status: &TurnStatus, width| {
            let line = status
                .line_for_theme(now, width, Some(1500), ThemePreference::Oscura, counts)
                .unwrap_or_default();
            assert!(line.width() <= width, "{width}: {line:?}");
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        for width in 2..=80 {
            let text = render(&status, width);
            if text.contains('/') {
                assert!(
                    text.contains("/subagents") && text.ends_with("/tasks"),
                    "{text}"
                );
            }
        }
        assert_eq!(render(&status, 36), "• 3 subagents · 2 tasks");
        status.start_running_tool("c", "bash", "检查当前工作区中等待提交的文件", now);
        let text = render(&status, 45);
        assert!(
            text.starts_with("⠋ 检查") && text.ends_with("… · 3 subagents · 2 tasks"),
            "{text}"
        );
        status.start_running_tool("emoji", "bash", "👩‍💻abcdefghij0123456789", now);
        for width in 2..=100 {
            let text = render(&status, width);
            if text.contains('👩') {
                assert!(text.contains("👩‍💻"), "{text}");
            }
        }
        status.clear();
        status.begin_turn(now);
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "limited".into(),
                attempt: 2,
                max_retries: 3,
                delay: Duration::from_secs(4),
                reason: sampler::RetryReasonKind::RateLimited,
            },
            now,
        );
        for width in 10..=100 {
            let text = render(&status, width);
            assert!(
                text.contains("2/3") && text.contains("4s"),
                "{width}: {text}"
            );
        }
    }

    #[test]
    fn automatic_reviews_overlap_and_yield_to_a_real_prompt() {
        let now = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(now);
        let command = SessionOperation::ReviewingCommand;
        let tool = SessionOperation::ReviewingTool;
        for operation in [command, tool, command] {
            status.apply_event(&SessionEvent::OperationStarted { operation }, now);
        }
        status.apply_event(&SessionEvent::OperationFinished { operation: command }, now);
        assert!(line_text(&status, now, 80, None).contains("Reviewing command…"));
        status.set_permission_waiting(true, now);
        assert!(line_text(&status, now, 80, None).contains("Waiting for approval…"));
        status.set_permission_waiting(false, now);
        status.apply_event(&SessionEvent::OperationFinished { operation: command }, now);
        assert!(line_text(&status, now, 80, None).contains("Reviewing tool…"));
        status.apply_event(&SessionEvent::OperationFinished { operation: tool }, now);
        assert!(line_text(&status, now, 80, None).contains("Waiting for response…"));
        status.apply_event(&SessionEvent::OperationStarted { operation: command }, now);
        status.clear();
        assert!(!status.animation_active());
    }

    #[test]
    fn operation_temporarily_masks_and_then_restores_activity() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        assert!(
            line_text(&status, t0, 80, None).contains("Waiting for response…"),
            "turn should start in waiting activity"
        );

        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: SessionOperation::Compacting,
            },
            t0,
        );
        let compacting = line_text(&status, t0, 80, None);
        assert!(
            compacting.contains("Compacting…"),
            "operation should mask activity: {compacting:?}"
        );
        assert!(
            !compacting.contains("Waiting for response…"),
            "activity must be masked, not shown beside operation: {compacting:?}"
        );

        status.apply_event(
            &SessionEvent::OperationFinished {
                operation: SessionOperation::Compacting,
            },
            t0 + Duration::from_secs(1),
        );
        let restored = line_text(&status, t0 + Duration::from_secs(1), 80, None);
        assert!(
            restored.contains("Waiting for response…"),
            "matching finish should restore masked activity: {restored:?}"
        );
        assert!(
            !restored.contains("Compacting…"),
            "finished operation must leave the status line: {restored:?}"
        );
    }

    #[test]
    fn mismatched_or_duplicate_finish_is_noop() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: SessionOperation::Compacting,
            },
            t0,
        );

        status.apply_event(
            &SessionEvent::OperationFinished {
                operation: SessionOperation::Rewinding,
            },
            t0,
        );
        let still_compacting = line_text(&status, t0, 80, None);
        assert!(
            still_compacting.contains("Compacting…"),
            "mismatched finish must be a no-op: {still_compacting:?}"
        );

        status.apply_event(
            &SessionEvent::OperationFinished {
                operation: SessionOperation::Compacting,
            },
            t0,
        );
        let waiting = line_text(&status, t0, 80, None);
        assert!(
            waiting.contains("Waiting for response…"),
            "matching finish should restore activity: {waiting:?}"
        );

        status.apply_event(
            &SessionEvent::OperationFinished {
                operation: SessionOperation::Compacting,
            },
            t0,
        );
        let after_duplicate = line_text(&status, t0, 80, None);
        assert!(
            after_duplicate.contains("Waiting for response…"),
            "duplicate finish must be a no-op: {after_duplicate:?}"
        );
        assert!(
            !after_duplicate.contains("Compacting…"),
            "duplicate finish must not resurrect the operation: {after_duplicate:?}"
        );
    }

    #[test]
    fn turn_end_keeps_ui_operation() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.set_ui_operation(Some(UiOperation::Loading), t0);
        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: SessionOperation::Compacting,
            },
            t0,
        );
        status.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "p1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: String::new(),
                },
            },
            t0,
        );

        let text = line_text(&status, t0, 80, None);
        assert!(
            text.contains("Loading session…"),
            "TurnEnded must keep the UI operation: {text:?}"
        );
        assert!(
            !text.contains("Compacting…"),
            "TurnEnded must clear shell operation: {text:?}"
        );
        assert!(
            !text.contains("Waiting for response…"),
            "TurnEnded must clear turn activity: {text:?}"
        );
        assert!(
            !text.contains("Ctrl+C stop"),
            "load must not show a stop hint: {text:?}"
        );
    }

    #[test]
    fn permission_precedes_cancelling() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.set_permission_waiting(true, t0);
        status.set_cancelling(t0);

        let text = line_text(&status, t0, 80, None);
        assert!(
            text.contains("Waiting for approval…"),
            "permission must outrank cancelling: {text:?}"
        );
        assert!(
            !text.contains("Cancelling…"),
            "cancelling may only mask after permission is cleared: {text:?}"
        );
        assert!(
            !text.contains("Ctrl+C stop"),
            "permission must not show a stop hint: {text:?}"
        );
    }

    #[test]
    fn visible_operation_elapsed_ignores_turn_clock() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        let compact_at = t0 + Duration::from_secs(10);
        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: SessionOperation::Compacting,
            },
            compact_at,
        );

        let text = line_text(&status, compact_at, 80, None);
        assert!(
            text.contains("Compacting…"),
            "compact should be the visible state: {text:?}"
        );
        assert!(
            text.contains("<1s"),
            "visible operation elapsed must start at operation start, not turn start: {text:?}"
        );
        assert!(
            !text.contains("10s"),
            "must not use the whole-turn clock while compact is visible: {text:?}"
        );

        let later = line_text(&status, compact_at + Duration::from_secs(2), 80, None);
        assert!(
            later.contains("2s"),
            "compact elapsed should advance from operation start: {later:?}"
        );
        assert!(
            !later.contains("12s"),
            "must not show turn elapsed during compact: {later:?}"
        );
    }

    #[test]
    fn compact_masks_thinking_restores_responding_and_turn_end_keeps_creating() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            t0,
        );
        assert!(
            line_text(&status, t0, 80, None).contains("Thinking…"),
            "live thought should be Thinking"
        );

        let compact_at = t0 + Duration::from_secs(10);
        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: SessionOperation::Compacting,
            },
            compact_at,
        );
        let compacting = line_text(&status, compact_at, 80, None);
        assert!(
            compacting.contains("Compacting…"),
            "compact should mask Thinking: {compacting:?}"
        );
        assert!(
            !compacting.contains("Thinking…"),
            "Thinking must be masked, not shown beside compact: {compacting:?}"
        );
        assert!(
            compacting.contains("<1s"),
            "compact elapsed is compact's clock: {compacting:?}"
        );
        assert!(
            !compacting.contains("10s"),
            "must not use the turn clock while compact is visible: {compacting:?}"
        );

        status.apply_event(
            &SessionEvent::TextDelta {
                text: "answer".into(),
            },
            compact_at + Duration::from_secs(1),
        );
        let still = line_text(&status, compact_at + Duration::from_secs(2), 80, None);
        assert!(
            still.contains("Compacting…"),
            "Responding during compact stays masked: {still:?}"
        );
        assert!(
            still.contains("2s"),
            "compact clock keeps advancing: {still:?}"
        );
        assert!(!still.contains("Responding…"), "{still:?}");

        status.apply_event(
            &SessionEvent::OperationFinished {
                operation: SessionOperation::Compacting,
            },
            compact_at + Duration::from_secs(2),
        );
        let restored = line_text(&status, compact_at + Duration::from_secs(2), 80, None);
        assert!(
            restored.contains("Responding…"),
            "finish compact restores Responding: {restored:?}"
        );
        assert!(!restored.contains("Compacting…"), "{restored:?}");

        status.set_ui_operation(Some(UiOperation::Loading), compact_at);
        status.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "p1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: String::new(),
                },
            },
            compact_at,
        );
        let creating = line_text(&status, compact_at, 80, None);
        assert!(
            creating.contains("Loading session…"),
            "TurnEnded must not clear UI Creating operation: {creating:?}"
        );
        assert!(
            !creating.contains("Responding…"),
            "TurnEnded still clears turn activity: {creating:?}"
        );
    }

    #[test]
    fn retry_replaces_unfinished_tool_label() {
        let now = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(now);
        status.start_running_tool("c", "docs__search", "MCP · docs / search · running", now);
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req".into(),
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_secs(1),
                reason: sampler::RetryReasonKind::TransientError,
            },
            now,
        );
        let text = line_text(&status, now, 80, None);
        assert!(
            text.contains("retry 1/2") && !text.contains("running"),
            "{text}"
        );
        assert_eq!(running_tool_label("todo_write", "todos"), "Updating todos…");
        assert_eq!(running_tool_label("ask_user", "ask_user"), "Asking user…");
    }

    #[test]
    fn running_label_uses_only_the_summary_first_line_or_a_fallback() {
        assert_eq!(
            running_tool_label("bash", " Run the daemon. \n$ daemon start"),
            "Run the daemon."
        );
        assert_eq!(
            running_tool_label("read_file", "Read README…"),
            "Read README…"
        );
        assert_eq!(
            running_tool_label("bash", "  \n$ daemon start"),
            "Running bash…"
        );
        assert_eq!(running_tool_label("grep", ""), "Running grep…");
    }

    #[test]
    fn prepared_registers_running_tool_like_started() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "cargo test".into(),
                display: None,
            },
            t0,
        );
        let text = line_text(&status, t0, 80, None);
        assert!(
            text.starts_with("⠋ cargo test "),
            "Prepared must register a running tool: {text:?}"
        );
    }

    #[test]
    fn phase_changed_does_not_clear_prepared_running_tool() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "cargo test".into(),
                display: None,
            },
            t0,
        );
        status.apply_event(
            &SessionEvent::ToolPhaseChanged {
                call_id: "c1".into(),
                phase: protocol::InvocationPhase::AwaitingPermission,
            },
            t0,
        );
        let text = line_text(&status, t0, 80, None);
        assert!(
            text.starts_with("⠋ cargo test "),
            "PhaseChanged must not clear the running tool: {text:?}"
        );

        status.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: protocol::InvocationOutcome::Succeeded,
                summary: "exit 0".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            t0,
        );
        let waiting = line_text(&status, t0, 80, None);
        assert!(
            waiting.contains("Waiting for response…"),
            "Finished still clears the running tool: {waiting:?}"
        );
    }

    #[test]
    fn skill_invocation_updated_does_not_enter_running_set() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.apply_event(
            &SessionEvent::SkillInvocationUpdated {
                prompt_id: "p1".into(),
                phase: Some(protocol::InvocationPhase::Running),
                outcome: None,
                display: None,
                error: None,
            },
            t0,
        );
        let text = line_text(&status, t0, 80, None);
        assert!(
            text.contains("Waiting for response…"),
            "Skill events must not enter the tool running set: {text:?}"
        );
        assert!(
            !text.contains("Running "),
            "Skill events must not look like a running tool: {text:?}"
        );
    }

    fn span_rgb(span: &Span<'_>) -> (u8, u8, u8) {
        match span.style.fg {
            Some(Color::Rgb(r, g, b)) => (r, g, b),
            other => panic!("expected rgb, got {other:?} in {span:?}"),
        }
    }

    fn dist2(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
        let dr = i32::from(a.0) - i32::from(b.0);
        let dg = i32::from(a.1) - i32::from(b.1);
        let db = i32::from(a.2) - i32::from(b.2);
        (dr * dr + dg * dg + db * db) as u32
    }

    fn trough(accent: (u8, u8, u8)) -> (u8, u8, u8) {
        let bg = crate::tui::BACKGROUND;
        (
            blend_channel(accent.0, bg.0, 1, 2),
            blend_channel(accent.1, bg.1, 1, 2),
            blend_channel(accent.2, bg.2, 1, 2),
        )
    }

    fn on_accent_segment(rgb: (u8, u8, u8), accent: (u8, u8, u8)) -> bool {
        let t = trough(accent);
        let channel = |p: u8, a: u8, b: u8| {
            let lo = a.min(b).saturating_sub(1);
            let hi = a.max(b).saturating_add(1);
            p >= lo && p <= hi
        };
        channel(rgb.0, t.0, accent.0)
            && channel(rgb.1, t.1, accent.1)
            && channel(rgb.2, t.2, accent.2)
    }

    fn brightest_col(spans: &[Span<'_>], accent: (u8, u8, u8)) -> usize {
        let mut col = 0usize;
        let mut best_col = 0usize;
        let mut best = u32::MAX;
        for span in spans {
            let d = dist2(span_rgb(span), accent);
            if d < best {
                best = d;
                best_col = col;
            }
            col += UnicodeWidthStr::width(span.content.as_ref());
        }
        best_col
    }

    #[test]
    fn sweep_spans_tick_zero_peaks_on_the_left() {
        let spans = sweep_spans("Thinking…", ACCENT_PRIMARY, 0, ThemePreference::Oscura);
        assert!(!spans.is_empty());
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "Thinking…");
        assert_eq!(spans.len(), "Thinking…".chars().count());
        let first = span_rgb(&spans[0]);
        let last = span_rgb(spans.last().expect("last"));
        assert!(
            dist2(first, ACCENT_PRIMARY) < dist2(last, ACCENT_PRIMARY),
            "tick 0 must peak on the left: first={first:?} last={last:?}"
        );
        for span in &spans {
            let rgb = span_rgb(span);
            assert!(
                on_accent_segment(rgb, ACCENT_PRIMARY),
                "off-segment {rgb:?} for {span:?}"
            );
        }
    }

    #[test]
    fn sweep_spans_band_moves_right() {
        let zero = sweep_spans("Thinking…", ACCENT_PRIMARY, 0, ThemePreference::Oscura);
        let half = sweep_spans("Thinking…", ACCENT_PRIMARY, 7, ThemePreference::Oscura);
        let c0 = brightest_col(&zero, ACCENT_PRIMARY);
        let c7 = brightest_col(&half, ACCENT_PRIMARY);
        assert!(c7 > c0, "band must travel right: tick0={c0} tick7={c7}");
    }

    #[test]
    fn sweep_spans_empty_is_empty() {
        assert!(sweep_spans("", ACCENT_PRIMARY, 0, ThemePreference::Oscura).is_empty());
    }

    #[test]
    fn sweep_spans_fullwidth_uses_column_centers() {
        let spans = sweep_spans("中文", ACCENT_PRIMARY, 0, ThemePreference::Oscura);
        assert_eq!(spans.len(), 2);
        let left = span_rgb(&spans[0]);
        let right = span_rgb(&spans[1]);
        assert!(
            dist2(left, ACCENT_PRIMARY) < dist2(right, ACCENT_PRIMARY),
            "tick 0 must light the left fullwidth char: left={left:?} right={right:?}"
        );
        assert!(on_accent_segment(left, ACCENT_PRIMARY));
        assert!(on_accent_segment(right, ACCENT_PRIMARY));
    }

    fn is_right_chrome(span: &Span<'_>) -> bool {
        span.style.fg == Some(rgb(DIM))
            && (span.content.contains("Ctrl+C stop")
                || span.content.contains("⇣")
                || span.content.as_ref().trim_start().ends_with('s'))
    }

    fn label_spans<'a>(line: &'a Line<'_>) -> &'a [Span<'a>] {
        let rest = line.spans.get(1..).unwrap_or(&[]);
        match rest.split_last() {
            Some((last, mid)) if is_right_chrome(last) => mid,
            _ => rest,
        }
    }

    #[test]
    fn thinking_line_sweeps_primary_accent_keeps_spinner_and_stop_dim() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.set_activity(ActivityKind::Thinking, t0);
        let line = status.line(t0, 80, None).expect("thinking");
        let spinner = &line.spans[0];
        assert_eq!(spinner.content.as_ref(), "⠋ ");
        assert_eq!(spinner.style.fg, Some(rgb(ACCENT_PRIMARY)));
        assert!(spinner.style.add_modifier.contains(Modifier::BOLD));
        let stop = line
            .spans
            .iter()
            .find(|s| s.content.contains("Ctrl+C stop"))
            .expect("stop");
        assert_eq!(stop.style.fg, Some(rgb(DIM)));
        let labels = label_spans(&line);
        assert!(!labels.is_empty());
        let joined: String = labels.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("Thinking…"), "{joined:?}");
        assert!(
            labels.iter().any(|s| span_rgb(s) != DIM),
            "label must not be a single DIM run: {labels:?}"
        );
        for span in labels {
            assert!(
                on_accent_segment(span_rgb(span), ACCENT_PRIMARY),
                "thinking label off-segment {span:?}"
            );
        }
    }

    #[test]
    fn cancelling_line_sweeps_failed() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.set_cancelling(t0);
        let line = status.line(t0, 80, None).expect("cancel");
        assert_eq!(line.spans[0].style.fg, Some(rgb(FAILED)));
        let labels = label_spans(&line);
        let joined: String = labels.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("Cancelling…"), "{joined:?}");
        for span in labels {
            assert!(
                on_accent_segment(span_rgb(span), FAILED),
                "cancel label off-segment {span:?}"
            );
        }
    }

    #[test]
    fn permission_line_pulses_spinner_sweeps_unpulsed_primary_accent() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.set_permission_waiting(true, t0);
        let line = status.line(t0, 80, None).expect("permission");
        assert!(line.spans[0].content.as_ref().contains('◆'));
        assert_eq!(
            line.spans[0].style.fg,
            Some(pulse_color(0, &crate::tui::OSCURA)),
            "spinner stays pulse_color at tick 0"
        );
        let labels = label_spans(&line);
        let joined: String = labels.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("Waiting for approval…"), "{joined:?}");
        for span in labels {
            let rgb = span_rgb(span);
            assert!(
                on_accent_segment(rgb, ACCENT_PRIMARY),
                "approval label must use unpulsed ACCENT_PRIMARY, got {rgb:?}"
            );
        }
    }

    #[test]
    fn truncated_label_is_swept_char_by_char() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.set_activity(ActivityKind::Thinking, t0);
        // spinner_text "⠋ " is 2 cols; width 6 drops the right side and budgets 4 cols.
        let line = status.line(t0, 6, None).expect("narrow");
        let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let expected = truncate_cols("Thinking…", 4);
        assert!(
            joined.contains(&expected),
            "truncated text must match truncate_cols: joined={joined:?} expected={expected:?}"
        );
        let labels = label_spans(&line);
        assert_eq!(
            labels.len(),
            expected.chars().count(),
            "one span per visible label char: {labels:?}"
        );
    }

    #[test]
    fn todo_write_arguments_say_updating_todos() {
        assert_eq!(writing_tool_label(Some("todo_write")), "Updating todos…");
    }

    #[test]
    fn turn_status_prefers_compacting_over_switching_model_and_restores_preparing_after() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.set_ui_operation(
            Some(UiOperation::SwitchingModel {
                target: "small-model".into(),
            }),
            t0,
        );

        let before = line_text(&status, t0, 80, None);
        assert!(
            before.contains("Preparing context for small-model…"),
            "expected Preparing progress while switching model: {before:?}"
        );
        assert!(
            before.contains("Ctrl+C stop"),
            "model switch progress must show stop hint: {before:?}"
        );
        let before_line = status.line(t0, 80, None).expect("switching line");
        for span in label_spans(&before_line) {
            let rgb = span_rgb(span);
            assert!(
                on_accent_segment(rgb, ACCENT_PRIMARY),
                "SwitchingModel label must use ACCENT_PRIMARY pulse, got {rgb:?}"
            );
        }

        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: SessionOperation::Compacting,
            },
            t0,
        );
        let during = line_text(&status, t0, 80, None);
        assert!(
            during.contains("Compacting…"),
            "Compacting shell operation must take priority over SwitchingModel: {during:?}"
        );
        assert!(
            !during.contains("Preparing context for small-model…"),
            "Preparing label must yield while Compacting is active: {during:?}"
        );
        assert!(
            during.contains("Ctrl+C stop"),
            "Compacting must keep stop hint: {during:?}"
        );

        status.apply_event(
            &SessionEvent::OperationFinished {
                operation: SessionOperation::Compacting,
            },
            t0,
        );
        let after = line_text(&status, t0, 80, None);
        assert!(
            after.contains("Preparing context for small-model…"),
            "SwitchingModel progress must restore after Compacting finishes: {after:?}"
        );
        assert!(
            !after.contains("Compacting…"),
            "Compacting label must clear when operation finishes: {after:?}"
        );
        assert!(
            after.contains("Ctrl+C stop"),
            "restored SwitchingModel progress must keep stop hint: {after:?}"
        );
    }

    #[test]
    fn retry_countdown_ticks_exits_before_response_and_drops_stale_events() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);

        // 1. Apply Retrying at t0 -> countdown renders 4s -> 3s -> 0s as clock advances.
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 2,
                max_retries: 3,
                delay: Duration::from_secs(4),
                reason: sampler::RetryReasonKind::RateLimited,
            },
            t0,
        );
        let at_0 = line_text(&status, t0, 80, None);
        assert!(
            at_0.contains("Rate limited · retry 2/3 in 4s"),
            "at +0s expected 4s countdown: {at_0:?}"
        );
        let at_1500ms = line_text(&status, t0 + Duration::from_millis(1500), 80, None);
        assert!(
            at_1500ms.contains("Rate limited · retry 2/3 in 3s"),
            "at +1.5s expected ceil(2.5s)=3s countdown: {at_1500ms:?}"
        );
        let at_4s = line_text(&status, t0 + Duration::from_secs(4), 80, None);
        assert!(
            at_4s.contains("Rate limited · retry 2/3 in 0s"),
            "at +4s expected 0s countdown: {at_4s:?}"
        );

        // 2. Matching RetryAttemptStarted exits countdown immediately to Waiting for response…
        status.apply_event(
            &SessionEvent::RetryAttemptStarted {
                request_id: "req-1".into(),
                attempt: 2,
            },
            t0 + Duration::from_secs(4),
        );
        let after_start = line_text(&status, t0 + Duration::from_secs(4), 80, None);
        assert!(
            after_start.contains("Waiting for response…"),
            "RetryAttemptStarted must switch to Waiting for response…: {after_start:?}"
        );
        assert!(
            !after_start.contains("in 0s"),
            "RetryAttemptStarted must exit retry label: {after_start:?}"
        );

        // 3. Stale RetryAttemptStarted or Retrying with lower attempt is ignored.
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 1,
                max_retries: 3,
                delay: Duration::from_secs(9),
                reason: sampler::RetryReasonKind::ServerError,
            },
            t0 + Duration::from_secs(4),
        );
        let after_stale_lower = line_text(&status, t0 + Duration::from_secs(4), 80, None);
        assert!(
            after_stale_lower.contains("Waiting for response…"),
            "lower attempt Retrying must be ignored: {after_stale_lower:?}"
        );

        // New higher attempt on req-1 works; stale RetryAttemptStarted for attempt 1 is ignored.
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 3,
                max_retries: 3,
                delay: Duration::from_secs(2),
                reason: sampler::RetryReasonKind::ServerError,
            },
            t0 + Duration::from_secs(5),
        );
        status.apply_event(
            &SessionEvent::RetryAttemptStarted {
                request_id: "req-1".into(),
                attempt: 1,
            },
            t0 + Duration::from_secs(5),
        );
        let still_attempt_3 = line_text(&status, t0 + Duration::from_secs(5), 80, None);
        assert!(
            still_attempt_3.contains("Server error · retry 3/3 in 2s"),
            "stale RetryAttemptStarted must be ignored: {still_attempt_3:?}"
        );

        // 4. New request_id replaces old retry state, and stale old request_id events are dropped.
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-2".into(),
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_secs(5),
                reason: sampler::RetryReasonKind::NetworkError,
            },
            t0 + Duration::from_secs(6),
        );
        let req2 = line_text(&status, t0 + Duration::from_secs(6), 80, None);
        assert!(
            req2.contains("Network error · retry 1/2 in 5s"),
            "new request_id must replace old retry state: {req2:?}"
        );
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 4,
                max_retries: 4,
                delay: Duration::from_secs(8),
                reason: sampler::RetryReasonKind::RateLimited,
            },
            t0 + Duration::from_secs(6),
        );
        status.apply_event(
            &SessionEvent::RetryAttemptStarted {
                request_id: "req-1".into(),
                attempt: 3,
            },
            t0 + Duration::from_secs(6),
        );
        let still_req2 = line_text(&status, t0 + Duration::from_secs(6), 80, None);
        assert!(
            still_req2.contains("Network error · retry 1/2 in 5s"),
            "events with superseded request_id must be ignored: {still_req2:?}"
        );

        // StreamStarted clears active retry wait back to Waiting for response…
        status.apply_event(&SessionEvent::StreamStarted, t0 + Duration::from_secs(7));
        assert!(line_text(&status, t0 + Duration::from_secs(7), 80, None)
            .contains("Waiting for response…"));

        // TurnEnded / Error / cancel / clear() reset retry state.
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-3".into(),
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_secs(3),
                reason: sampler::RetryReasonKind::StreamInterrupted,
            },
            t0 + Duration::from_secs(8),
        );
        status.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "p1".into(),
                outcome: TurnOutcome::Empty,
            },
            t0 + Duration::from_secs(8),
        );
        assert!(status.line(t0 + Duration::from_secs(8), 80, None).is_none());

        status.begin_turn(t0 + Duration::from_secs(9));
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-4".into(),
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_secs(3),
                reason: sampler::RetryReasonKind::TransientError,
            },
            t0 + Duration::from_secs(9),
        );
        status.apply_event(
            &SessionEvent::Error {
                message: "boom".into(),
            },
            t0 + Duration::from_secs(9),
        );
        assert!(status.line(t0 + Duration::from_secs(9), 80, None).is_none());

        status.begin_turn(t0 + Duration::from_secs(10));
        status.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-5".into(),
                attempt: 1,
                max_retries: 2,
                delay: Duration::from_secs(3),
                reason: sampler::RetryReasonKind::RateLimited,
            },
            t0 + Duration::from_secs(10),
        );
        status.set_cancelling(t0 + Duration::from_secs(10));
        assert!(line_text(&status, t0 + Duration::from_secs(10), 80, None).contains("Cancelling…"));
        status.clear_cancelling();
        assert!(line_text(&status, t0 + Duration::from_secs(10), 80, None)
            .contains("Waiting for response…"));

        status.clear();
        assert!(status
            .line(t0 + Duration::from_secs(10), 80, None)
            .is_none());
    }

    #[test]
    fn reasoning_started_enters_thinking_and_delta_preserves_elapsed_clock() {
        let mut status = TurnStatus::default();
        let t0 = Instant::now();
        status.begin_turn(t0);
        status.apply_event(&SessionEvent::ReasoningStarted, t0);
        let initial = line_text(&status, t0 + Duration::from_secs(4), 80, None);
        assert!(initial.contains("Thinking…"), "{initial:?}");
        assert!(initial.contains("4s"), "{initial:?}");

        status.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "summary".into(),
            },
            t0 + Duration::from_secs(5),
        );
        let after_delta = line_text(&status, t0 + Duration::from_secs(6), 80, None);
        assert!(after_delta.contains("Thinking…"), "{after_delta:?}");
        assert!(after_delta.contains("6s"), "{after_delta:?}");
    }
}
