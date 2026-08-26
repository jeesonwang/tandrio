use std::collections::HashMap;
use std::time::{Duration, Instant};

use nanobuild_shell::SessionEvent;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{BRANCH, DIM, FAILED, OK, RETRYING, RUNNING, WRITING};

pub(crate) const STATUS_ANIMATION_INTERVAL: Duration = Duration::from_millis(133);
const STATUS_SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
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
        attempt: u32,
    },
}

struct ActivityState {
    kind: ActivityKind,
    started_at: Instant,
}

struct RunningToolState {
    call_id: String,
    name: String,
    summary: String,
    started_at: Instant,
}

pub(crate) struct TurnStatus {
    activity: Option<ActivityState>,
    running_tools: Vec<RunningToolState>,
    writing_tool_names: HashMap<u32, String>,
    cancelling_started_at: Option<Instant>,
    permission_started_at: Option<Instant>,
    animation_tick: u64,
    last_animation_frame: Instant,
}

impl Default for TurnStatus {
    fn default() -> Self {
        Self {
            activity: None,
            running_tools: Vec::new(),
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
        self.set_activity(ActivityKind::WaitingForResponse, now);
    }

    pub(crate) fn apply_event(&mut self, event: &SessionEvent, now: Instant) {
        if matches!(
            event,
            SessionEvent::Error { .. } | SessionEvent::TurnEnded { .. }
        ) {
            self.clear();
            return;
        }
        if self.cancelling_started_at.is_some() {
            if let SessionEvent::ToolFinished { call_id, .. } = event {
                self.remove_running_tool(call_id);
            }
            return;
        }
        match event {
            SessionEvent::StreamStarted => {
                self.writing_tool_names.clear();
                self.set_activity(ActivityKind::WaitingForResponse, now);
            }
            SessionEvent::ReasoningDelta { .. } => {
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
            SessionEvent::Retrying { attempt } => {
                self.set_activity(ActivityKind::Retrying { attempt: *attempt }, now);
            }
            SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
            } => {
                self.writing_tool_names.clear();
                self.start_running_tool(call_id, name, summary, now);
            }
            SessionEvent::ToolFinished { call_id, .. } => {
                if self.remove_running_tool(call_id) && self.running_tools.is_empty() {
                    self.set_activity(ActivityKind::WaitingForResponse, now);
                }
            }
            SessionEvent::Error { .. } | SessionEvent::TurnEnded { .. } => unreachable!(),
            SessionEvent::ToolOutputDelta { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. } => {}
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
        self.permission_started_at = None;
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    pub(crate) fn set_permission_waiting(&mut self, waiting: bool, now: Instant) {
        self.permission_started_at = waiting.then_some(now);
        self.animation_tick = 0;
        self.last_animation_frame = now;
    }

    pub(crate) fn clear(&mut self) {
        self.activity = None;
        self.running_tools.clear();
        self.writing_tool_names.clear();
        self.cancelling_started_at = None;
        self.permission_started_at = None;
    }

    pub(crate) fn animation_active(&self) -> bool {
        self.activity.is_some()
            || !self.running_tools.is_empty()
            || self.cancelling_started_at.is_some()
            || self.permission_started_at.is_some()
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

    pub(crate) fn line(&self, now: Instant) -> Option<Line<'static>> {
        let (spinner, color, label, started_at) = if let Some(started_at) =
            self.cancelling_started_at
        {
            (
                STATUS_SPINNER_FRAMES[self.animation_tick as usize % STATUS_SPINNER_FRAMES.len()],
                rgb(FAILED),
                "Cancelling…".to_string(),
                started_at,
            )
        } else if let Some(started_at) = self.permission_started_at {
            (
                "◆",
                pulse_color(self.animation_tick, BRANCH),
                "Waiting for approval…".to_string(),
                started_at,
            )
        } else if let Some(tool) = self.running_tools.last() {
            (
                STATUS_SPINNER_FRAMES[self.animation_tick as usize % STATUS_SPINNER_FRAMES.len()],
                rgb(OK),
                running_tool_label(tool),
                tool.started_at,
            )
        } else {
            let activity = self.activity.as_ref()?;
            let (color, label) = activity_style_and_label(&activity.kind);
            let frame =
                STATUS_SPINNER_FRAMES[self.animation_tick as usize % STATUS_SPINNER_FRAMES.len()];
            (frame, rgb(color), label, activity.started_at)
        };
        let elapsed = format_elapsed(now.saturating_duration_since(started_at));
        Some(Line::from(vec![
            Span::styled(
                format!("{spinner} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(label, Style::default().fg(rgb(DIM))),
            Span::styled(format!(" {elapsed}"), Style::default().fg(rgb(DIM))),
        ]))
    }

    fn start_running_tool(&mut self, call_id: &str, name: &str, summary: &str, now: Instant) {
        self.running_tools.retain(|tool| tool.call_id != call_id);
        self.running_tools.push(RunningToolState {
            call_id: call_id.to_string(),
            name: name.to_string(),
            summary: summary.to_string(),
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

fn activity_style_and_label(kind: &ActivityKind) -> ((u8, u8, u8), String) {
    match kind {
        ActivityKind::WaitingForResponse => (DIM, "Waiting for response…".to_string()),
        ActivityKind::Thinking => (BRANCH, "Thinking…".to_string()),
        ActivityKind::Responding => (RUNNING, "Responding…".to_string()),
        ActivityKind::WritingToolCall { name, .. } => {
            (WRITING, writing_tool_label(name.as_deref()))
        }
        ActivityKind::Retrying { attempt } => (RETRYING, format!("Retrying (attempt {attempt})…")),
    }
}

fn running_tool_label(tool: &RunningToolState) -> String {
    let subject = tool
        .summary
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .unwrap_or(&tool.name);
    format!("Running {subject}…")
}

fn writing_tool_label(name: Option<&str>) -> String {
    match name {
        Some("write_file" | "write") => "Writing file…".to_string(),
        Some("search_replace" | "edit" | "apply_patch" | "hashline_edit") => {
            "Writing edit…".to_string()
        }
        Some("bash" | "run_terminal_command" | "run_terminal_cmd") => {
            "Writing command…".to_string()
        }
        Some(name) => format!("Preparing {}…", name.replace('_', " ")),
        None => "Preparing tool…".to_string(),
    }
}

fn format_elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else {
        let total = duration.as_secs();
        format!("{}m{:02}s", total / 60, total % 60)
    }
}

fn pulse_color(animation_tick: u64, accent: (u8, u8, u8)) -> Color {
    let phase = animation_tick % PULSE_STEPS;
    let half = PULSE_STEPS / 2;
    let strength = if phase <= half {
        phase
    } else {
        PULSE_STEPS - phase
    };
    Color::Rgb(
        blend_channel(DIM.0, accent.0, strength, half),
        blend_channel(DIM.1, accent.1, strength, half),
        blend_channel(DIM.2, accent.2, strength, half),
    )
}

fn blend_channel(from: u8, to: u8, numerator: u64, denominator: u64) -> u8 {
    let from = u64::from(from);
    let to = u64::from(to);
    ((from * (denominator - numerator) + to * numerator) / denominator) as u8
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}
