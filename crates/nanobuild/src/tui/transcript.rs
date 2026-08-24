use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use nanobuild_shell::{SessionEvent, TurnOutcome};
use nanobuild_types::ConversationItem;
use unicode_width::UnicodeWidthChar;

const TOOL_SUMMARY_COLS: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemKind {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptEntry {
    User {
        text: String,
        time: Option<String>,
    },
    Assistant {
        text: String,
        time: Option<String>,
    },
    Thought {
        duration: Option<Duration>,
        live: bool,
    },
    Tool {
        name: String,
        summary: String,
        status: ToolStatus,
    },
    Worked {
        duration: Duration,
    },
    System {
        text: String,
        kind: SystemKind,
    },
}

#[derive(Debug, Default)]
pub struct TranscriptModel {
    entries: Vec<TranscriptEntry>,
    turn_started: Option<Instant>,
    thought_started: Option<Instant>,
}

impl TranscriptModel {
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// Insert a User row only. Does not call `begin_turn` / does not touch `turn_started`.
    pub fn echo_user(&mut self, text: &str, now: DateTime<Local>) {
        self.entries.push(TranscriptEntry::User {
            text: text.to_string(),
            time: Some(format_timestamp(now)),
        });
    }

    pub fn apply_event(&mut self, event: &SessionEvent, now: DateTime<Local>, tick: Instant) {
        match event {
            SessionEvent::TextDelta { text } => {
                self.finish_thought(tick);
                self.append_assistant(text, now);
            }
            SessionEvent::ReasoningDelta { .. } => {
                self.ensure_live_thought(tick);
            }
            SessionEvent::ToolStarted { name, summary } => {
                self.finish_thought(tick);
                self.tool_started(name, summary);
            }
            SessionEvent::ToolFinished { ok, .. } => {
                self.finish_running(*ok);
            }
            SessionEvent::ToolOutputDelta { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::Usage { .. } => {}
            SessionEvent::Error { message } => {
                self.system(message, SystemKind::Error);
            }
            SessionEvent::TurnEnded { outcome, .. } => {
                self.finish_thought(tick);
                self.apply_turn_ended(outcome, tick);
                self.turn_started = None;
            }
        }
    }

    pub fn system(&mut self, text: &str, kind: SystemKind) {
        self.entries.push(TranscriptEntry::System {
            text: text.to_string(),
            kind,
        });
    }

    pub fn set_permission_ask(&mut self, name: &str, summary: &str) {
        self.entries.push(TranscriptEntry::Tool {
            name: name.to_string(),
            summary: summary.to_string(),
            status: ToolStatus::Running,
        });
    }

    pub fn permission_resolved(&mut self, allowed: bool) {
        if allowed {
            return;
        }
        if let Some(TranscriptEntry::Tool { status, .. }) = self.last_running_mut() {
            *status = ToolStatus::Failed;
        }
    }

    pub fn replace_items(&mut self, items: &[ConversationItem]) {
        self.entries.clear();
        self.turn_started = None;
        self.thought_started = None;

        let mut results = HashMap::new();
        for item in items {
            if let ConversationItem::ToolResult(result) = item {
                results.insert(result.tool_call_id.as_str(), result.content.as_str());
            }
        }

        for item in items {
            match item {
                ConversationItem::System(_)
                | ConversationItem::SystemReminder(_)
                | ConversationItem::BackendToolCall(_)
                | ConversationItem::ToolResult(_) => {}
                ConversationItem::User(user) => {
                    self.entries.push(TranscriptEntry::User {
                        text: user.content.clone(),
                        time: None,
                    });
                }
                ConversationItem::Reasoning(_) => {
                    self.entries.push(TranscriptEntry::Thought {
                        duration: None,
                        live: false,
                    });
                }
                ConversationItem::Assistant(assistant) => {
                    if !assistant.content.is_empty() {
                        self.entries.push(TranscriptEntry::Assistant {
                            text: assistant.content.clone(),
                            time: None,
                        });
                    }
                    for call in &assistant.tool_calls {
                        let status = match results.get(call.id.as_str()) {
                            None => ToolStatus::Failed,
                            Some(content) if tool_result_failed(content) => ToolStatus::Failed,
                            Some(_) => ToolStatus::Ok,
                        };
                        self.entries.push(TranscriptEntry::Tool {
                            name: call.name.clone(),
                            summary: tool_summary_from_arguments(&call.arguments),
                            status,
                        });
                    }
                }
            }
        }
    }

    pub fn begin_turn(&mut self, at: Instant) {
        self.turn_started = Some(at);
    }

    fn append_assistant(&mut self, text: &str, now: DateTime<Local>) {
        if let Some(TranscriptEntry::Assistant { text: buf, .. }) = self.entries.last_mut() {
            buf.push_str(text);
            return;
        }
        self.entries.push(TranscriptEntry::Assistant {
            text: text.to_string(),
            time: Some(format_timestamp(now)),
        });
    }

    fn ensure_live_thought(&mut self, tick: Instant) {
        if self
            .entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Thought { live: true, .. }))
        {
            return;
        }
        self.thought_started = Some(tick);
        self.entries.push(TranscriptEntry::Thought {
            duration: None,
            live: true,
        });
    }

    fn finish_thought(&mut self, tick: Instant) {
        let started = self.thought_started.take();
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Thought { live, duration } = entry {
                if *live {
                    *live = false;
                    *duration = Some(
                        started
                            .map(|at| tick.saturating_duration_since(at))
                            .unwrap_or(Duration::ZERO),
                    );
                    break;
                }
            }
        }
    }

    fn tool_started(&mut self, name: &str, summary: &str) {
        if let Some(TranscriptEntry::Tool {
            name: last_name,
            summary: last_summary,
            status: ToolStatus::Running,
        }) = self.last_running_mut()
        {
            if last_name == name {
                *last_summary = summary.to_string();
                return;
            }
        }
        self.entries.push(TranscriptEntry::Tool {
            name: name.to_string(),
            summary: summary.to_string(),
            status: ToolStatus::Running,
        });
    }

    fn last_running_mut(&mut self) -> Option<&mut TranscriptEntry> {
        self.entries.iter_mut().rev().find(|e| {
            matches!(
                e,
                TranscriptEntry::Tool {
                    status: ToolStatus::Running,
                    ..
                }
            )
        })
    }

    fn finish_running(&mut self, ok: bool) {
        if let Some(TranscriptEntry::Tool { status, .. }) = self.last_running_mut() {
            *status = if ok {
                ToolStatus::Ok
            } else {
                ToolStatus::Failed
            };
        }
    }

    fn apply_turn_ended(&mut self, outcome: &TurnOutcome, tick: Instant) {
        match outcome {
            TurnOutcome::Completed { .. } | TurnOutcome::Empty => {
                if let Some(started) = self.turn_started {
                    self.entries.push(TranscriptEntry::Worked {
                        duration: tick.saturating_duration_since(started),
                    });
                }
            }
            TurnOutcome::Cancelled => self.system("cancelled", SystemKind::Info),
            // Same copy as session_ui::print_turn_outcome.
            TurnOutcome::StationarityEnded => {
                self.system(
                    "stopped after repeated identical tool calls",
                    SystemKind::Info,
                );
            }
            TurnOutcome::MaxTurnsReached { limit } => {
                self.system(&format!("max turns reached ({limit})"), SystemKind::Info);
            }
            TurnOutcome::Error { .. } => {}
        }
    }
}

pub fn format_worked(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 1 {
        format!("{:.1}s", duration.as_secs_f64())
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

pub fn format_thought(duration: Duration) -> String {
    if duration.as_secs() < 1 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        format!("{}s", duration.as_secs())
    }
}

fn format_timestamp(now: DateTime<Local>) -> String {
    now.format("%-I:%M %p").to_string().trim().to_string()
}

fn tool_result_failed(content: &str) -> bool {
    content == "interrupted" || content.contains("permission denied")
}

fn tool_summary_from_arguments(arguments: &str) -> String {
    if serde_json::from_str::<serde_json::Value>(arguments).is_err() {
        return String::new();
    }
    let one_line = arguments.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_display(&one_line, TOOL_SUMMARY_COLS)
}

fn truncate_display(text: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if cols.saturating_add(w) > max_cols {
            break;
        }
        out.push(c);
        cols = cols.saturating_add(w);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::DateTime<chrono::Local> {
        chrono::Local::now()
    }
    fn tick() -> std::time::Instant {
        std::time::Instant::now()
    }

    #[test]
    fn text_deltas_merge_then_tool_opens_new_assistant() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::TextDelta { text: "A".into() }, now(), tick());
        t.apply_event(&SessionEvent::TextDelta { text: "B".into() }, now(), tick());
        t.apply_event(
            &SessionEvent::ToolStarted {
                name: "list_dir".into(),
                summary: ".".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::TextDelta { text: "C".into() }, now(), tick());
        match &t.entries()[0] {
            TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "AB"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(t.entries()[1], TranscriptEntry::Tool { .. }));
        match &t.entries()[2] {
            TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "C"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn drops_tool_output_and_prompt_queued() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                name: "bash".into(),
                text: "nope".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::PromptQueued {
                prompt_id: "x".into(),
                preview: "p".into(),
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());
    }

    #[test]
    fn completed_adds_worked_cancelled_does_not() {
        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.echo_user("hi", now());
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));

        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.echo_user("hi", now());
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Cancelled,
            },
            now(),
            tick(),
        );
        assert!(!t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));
        assert!(t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System { text, .. } if text == "cancelled")));
    }

    #[test]
    fn permission_preview_then_deny_marks_failed_without_tool_started() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("search_replace", "--- a\n+++ b\n");
        t.permission_resolved(false);
        match t.entries() {
            [TranscriptEntry::Tool {
                name,
                summary,
                status: ToolStatus::Failed,
            }] => {
                assert_eq!(name, "search_replace");
                assert!(summary.contains("+++ b"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn allow_then_same_tool_started_does_not_duplicate() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("write_file", "a.rs (1 lines)");
        t.permission_resolved(true);
        t.apply_event(
            &SessionEvent::ToolStarted {
                name: "write_file".into(),
                summary: "a.rs (1 lines)".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                name: "write_file".into(),
                ok: true,
            },
            now(),
            tick(),
        );
        assert_eq!(t.entries().len(), 1);
        assert!(matches!(
            t.entries()[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn allow_then_user_then_same_tool_started_does_not_duplicate() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("write_file", "a.rs (1 lines)");
        t.permission_resolved(true);
        t.echo_user("queued while waiting", now());
        t.apply_event(
            &SessionEvent::ToolStarted {
                name: "write_file".into(),
                summary: "a.rs (1 lines)".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                name: "write_file".into(),
                ok: true,
            },
            now(),
            tick(),
        );
        let tools: Vec<_> = t
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Tool { .. }))
            .collect();
        assert_eq!(tools.len(), 1, "preview must merge across a User row: {tools:?}");
        assert!(matches!(
            tools[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn replay_skips_system_and_maps_tools() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("q"),
            ConversationItem::assistant(
                "ans",
                vec![nanobuild_types::ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok files"),
            ConversationItem::system_reminder("nudge"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        assert!(t
            .entries()
            .iter()
            .all(|e| !matches!(e, TranscriptEntry::System { .. })));
        assert!(matches!(t.entries()[0], TranscriptEntry::User { .. }));
        assert!(matches!(t.entries()[1], TranscriptEntry::Assistant { .. }));
        assert!(matches!(
            t.entries()[2],
            TranscriptEntry::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn empty_assistant_still_replays_tools() {
        let items = vec![
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: r#"{"path":"."}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "permission denied: no"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        assert!(t
            .entries()
            .iter()
            .all(|e| !matches!(e, TranscriptEntry::Assistant { .. })));
        assert!(matches!(
            t.entries()[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                ..
            }
        ));
    }

    #[test]
    fn queued_user_does_not_reset_worked_clock() {
        let mut t = TranscriptModel::default();
        let start = std::time::Instant::now() - std::time::Duration::from_millis(80);
        t.begin_turn(start);
        t.echo_user("first", now());
        t.echo_user("queued", now());
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            std::time::Instant::now(),
        );
        match t
            .entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Worked { .. }))
        {
            Some(TranscriptEntry::Worked { duration }) => {
                assert!(*duration >= std::time::Duration::from_millis(50));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reasoning_delta_inserts_live_thought_then_text_closes_it() {
        let mut t = TranscriptModel::default();
        let start = Instant::now();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "secret".into(),
            },
            now(),
            start,
        );
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                live: true,
                duration: None,
            } => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(t.entries().len(), 1);
        let later = start + Duration::from_millis(50);
        t.apply_event(&SessionEvent::TextDelta { text: "hi".into() }, now(), later);
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                live: false,
                duration: Some(d),
            } => {
                assert!(*d >= Duration::from_millis(50));
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "hi"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tool_finished_without_running_is_ignored() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolFinished {
                name: "bash".into(),
                ok: true,
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());
    }

    #[test]
    fn worked_and_thought_copy() {
        assert_eq!(format_worked(Duration::from_secs(3)), "3s");
        assert_eq!(format_worked(Duration::from_secs(59)), "59s");
        assert_eq!(format_worked(Duration::from_secs(88)), "1m28s");
        assert_eq!(format_thought(Duration::from_millis(800)), "0.8s");
        assert_eq!(format_thought(Duration::from_secs(2)), "2s");
    }

    #[test]
    fn subsecond_turn_does_not_render_worked_zero() {
        assert_eq!(format_worked(Duration::from_millis(800)), "0.8s");
        assert_eq!(format_worked(Duration::from_millis(80)), "0.1s");

        let mut t = TranscriptModel::default();
        let start = Instant::now() - Duration::from_millis(800);
        t.begin_turn(start);
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            Instant::now(),
        );
        match t
            .entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Worked { .. }))
        {
            Some(TranscriptEntry::Worked { duration }) => {
                assert!(*duration >= Duration::from_millis(700));
                let text = format_worked(*duration);
                assert_ne!(
                    text, "0s",
                    "sub-second work must not collapse to 0s ({duration:?})"
                );
                assert!(text.ends_with('s'), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn turn_ended_copies_error_skips_row_and_ignores_usage() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::StationarityEnded,
            },
            now(),
            tick(),
        );
        assert!(t.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::System { text, kind: SystemKind::Info }
                if text == "stopped after repeated identical tool calls"
        )));

        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::MaxTurnsReached { limit: 3 },
            },
            now(),
            tick(),
        );
        assert!(t.entries().iter().any(
            |e| matches!(e, TranscriptEntry::System { text, .. } if text == "max turns reached (3)")
        ));

        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Error {
                    message: "nope".into(),
                },
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());

        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::Error {
                message: "boom".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::System {
                text,
                kind: SystemKind::Error,
            } => assert_eq!(text, "boom"),
            other => panic!("{other:?}"),
        }

        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::Usage { used_tokens: 9 }, now(), tick());
        t.apply_event(
            &SessionEvent::PromptQueueState {
                running_prompt_id: None,
                queued_count: 1,
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());
    }

    #[test]
    fn empty_outcome_adds_worked_missing_clock_does_not() {
        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Empty,
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));

        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            tick(),
        );
        assert!(!t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));
    }

    #[test]
    fn replay_failed_without_result_and_interrupted() {
        let items = vec![
            ConversationItem::assistant(
                "a",
                vec![
                    nanobuild_types::ToolCall {
                        id: "m".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                    nanobuild_types::ToolCall {
                        id: "i".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
            ConversationItem::tool_result("i", "interrupted"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        match &t.entries()[1] {
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        match &t.entries()[2] {
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn replay_flattens_and_truncates_tool_summary() {
        let long = format!("{{\"x\":\"{}\"}}", "a".repeat(200));
        let items = vec![
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "c1".into(),
                    name: "write_file".into(),
                    arguments: "{\n  \"path\": \".\"\n}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok"),
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "c2".into(),
                    name: "bash".into(),
                    arguments: long,
                }],
            ),
            ConversationItem::tool_result("c2", "ok"),
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "c3".into(),
                    name: "bash".into(),
                    arguments: "not-json".into(),
                }],
            ),
            ConversationItem::tool_result("c3", "ok"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                summary,
                status: ToolStatus::Ok,
                ..
            } => {
                assert_eq!(summary, r#"{ "path": "." }"#);
                assert!(!summary.contains('\n'));
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Tool { summary, .. } => {
                assert!(unicode_width::UnicodeWidthStr::width(summary.as_str()) <= 80);
                assert!(!summary.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[2] {
            TranscriptEntry::Tool { summary, .. } => assert_eq!(summary, ""),
            other => panic!("{other:?}"),
        }
    }
}
