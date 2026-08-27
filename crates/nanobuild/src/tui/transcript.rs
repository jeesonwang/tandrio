use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use nanobuild_shell::{SessionEvent, TurnOutcome};
use nanobuild_types::ConversationItem;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

const TOOL_SUMMARY_COLS: usize = 80;
const TOOL_OUTPUT_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyPayload {
    Thought(String),
    Tool(String),
    ThoughtUnavailable,
}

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
        id: EntryId,
        text: String,
        time: Option<String>,
    },
    Assistant {
        id: EntryId,
        text: String,
        time: Option<String>,
    },
    Thought {
        id: EntryId,
        text: Option<String>,
        duration: Option<Duration>,
        live: bool,
        collapsed: bool,
    },
    Tool {
        id: EntryId,
        call_id: Option<String>,
        name: String,
        summary: String,
        output: String,
        output_base_offset: u64,
        output_truncated: bool,
        collapsed: bool,
        status: ToolStatus,
    },
    Worked {
        id: EntryId,
        duration: Duration,
    },
    System {
        id: EntryId,
        text: String,
        kind: SystemKind,
    },
}

impl TranscriptEntry {
    pub fn id(&self) -> EntryId {
        match self {
            Self::User { id, .. }
            | Self::Assistant { id, .. }
            | Self::Thought { id, .. }
            | Self::Tool { id, .. }
            | Self::Worked { id, .. }
            | Self::System { id, .. } => *id,
        }
    }
}

#[derive(Debug, Default)]
pub struct TranscriptModel {
    entries: Vec<TranscriptEntry>,
    next_entry_id: u64,
    content_revision: u64,
    turn_started: Option<Instant>,
    thought_started: Option<Instant>,
}

impl TranscriptModel {
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    pub fn entry(&self, id: EntryId) -> Option<&TranscriptEntry> {
        self.entries.iter().find(|entry| entry.id() == id)
    }

    #[allow(dead_code)]
    pub fn entry_index(&self, id: EntryId) -> Option<usize> {
        self.entries.iter().position(|entry| entry.id() == id)
    }

    pub fn interactive_ids(&self) -> Vec<EntryId> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Thought { id, .. } | TranscriptEntry::Tool { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    pub fn set_collapsed(&mut self, id: EntryId, collapsed: bool) {
        match self.entry_mut(id) {
            Some(TranscriptEntry::Thought {
                collapsed: flag, ..
            })
            | Some(TranscriptEntry::Tool {
                collapsed: flag, ..
            }) => *flag = collapsed,
            _ => {}
        }
    }

    pub fn toggle_collapsed(&mut self, id: EntryId) {
        match self.entry_mut(id) {
            Some(TranscriptEntry::Thought { collapsed, .. })
            | Some(TranscriptEntry::Tool { collapsed, .. }) => *collapsed = !*collapsed,
            _ => {}
        }
    }

    pub(crate) fn copy_payload(&self, id: EntryId) -> Option<CopyPayload> {
        match self.entry(id)? {
            TranscriptEntry::Thought { text: None, .. } => Some(CopyPayload::ThoughtUnavailable),
            TranscriptEntry::Thought {
                text: Some(text), ..
            } => Some(CopyPayload::Thought(text.clone())),
            TranscriptEntry::Tool {
                name,
                summary,
                output,
                output_truncated,
                ..
            } => Some(CopyPayload::Tool(format_tool_copy(
                name,
                summary,
                output,
                *output_truncated,
            ))),
            _ => None,
        }
    }

    /// Insert a User row only. Does not call `begin_turn` / does not touch `turn_started`.
    pub fn echo_user(&mut self, text: &str, now: DateTime<Local>) {
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::User {
            id,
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
            SessionEvent::ReasoningDelta { text } => {
                self.ensure_live_thought(tick);
                self.append_thought_text(text);
            }
            SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
            } => {
                self.finish_thought(tick);
                self.tool_started(call_id, name, summary);
            }
            SessionEvent::ToolFinished {
                call_id,
                name,
                ok,
                summary,
                preview,
                preview_truncated,
            } => {
                self.finish_running(call_id, name, *ok, summary, preview, *preview_truncated);
            }
            SessionEvent::ToolOutputDelta {
                call_id,
                name,
                text,
            } => {
                self.append_tool_output(call_id, name, text);
            }
            SessionEvent::StreamStarted
            | SessionEvent::ToolCallWriting { .. }
            | SessionEvent::Retrying { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. } => {}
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
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::System {
            id,
            text: text.to_string(),
            kind,
        });
    }

    pub fn set_permission_ask(&mut self, name: &str, summary: &str) {
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Tool {
            id,
            call_id: None,
            name: name.to_string(),
            summary: summary.to_string(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: false,
            status: ToolStatus::Running,
        });
    }

    pub fn permission_resolved(&mut self, allowed: bool) {
        if allowed {
            return;
        }
        let mut failed = false;
        if let Some(TranscriptEntry::Tool { status, .. }) = self.last_running_mut() {
            *status = ToolStatus::Failed;
            failed = true;
        }
        if failed {
            self.bump_revision();
        }
    }

    pub fn replace_items(&mut self, items: &[ConversationItem]) {
        self.turn_started = None;
        self.thought_started = None;

        let mut results = HashMap::new();
        for item in items {
            if let ConversationItem::ToolResult(result) = item {
                results.insert(result.tool_call_id.as_str(), result.content.as_str());
            }
        }

        let mut entries = Vec::new();
        for item in items {
            match item {
                ConversationItem::System(_)
                | ConversationItem::SystemReminder(_)
                | ConversationItem::BackendToolCall(_)
                | ConversationItem::ToolResult(_) => {}
                ConversationItem::User(user) => {
                    entries.push(TranscriptEntry::User {
                        id: self.alloc_id(),
                        text: user.content.clone(),
                        time: None,
                    });
                }
                ConversationItem::Reasoning(item) => {
                    let text = match item.text.as_deref() {
                        Some(body) if !body.is_empty() => Some(body.to_string()),
                        _ => None,
                    };
                    entries.push(TranscriptEntry::Thought {
                        id: self.alloc_id(),
                        text,
                        duration: None,
                        live: false,
                        collapsed: true,
                    });
                }
                ConversationItem::Assistant(assistant) => {
                    if !assistant.content.is_empty() {
                        entries.push(TranscriptEntry::Assistant {
                            id: self.alloc_id(),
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
                        let mut output = String::new();
                        let mut output_truncated = false;
                        let mut output_base_offset = 0u64;
                        if call.name != "read_file" {
                            if let Some(content) = results.get(call.id.as_str()) {
                                output_base_offset =
                                    output_base_offset.saturating_add(append_capped_output(
                                        &mut output,
                                        &mut output_truncated,
                                        content,
                                    ));
                            }
                        }
                        entries.push(TranscriptEntry::Tool {
                            id: self.alloc_id(),
                            call_id: Some(call.id.clone()),
                            name: call.name.clone(),
                            summary: tool_summary_from_arguments(&call.name, &call.arguments),
                            output,
                            output_base_offset,
                            output_truncated,
                            collapsed: false,
                            status,
                        });
                    }
                }
            }
        }
        self.entries = entries;
        self.bump_revision();
    }

    pub fn begin_turn(&mut self, at: Instant) {
        self.turn_started = Some(at);
    }

    fn alloc_id(&mut self) -> EntryId {
        let id = EntryId(self.next_entry_id);
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        id
    }

    fn push_entry(&mut self, entry: TranscriptEntry) {
        self.entries.push(entry);
        self.bump_revision();
    }

    fn bump_revision(&mut self) {
        self.content_revision = self.content_revision.saturating_add(1);
    }

    fn entry_mut(&mut self, id: EntryId) -> Option<&mut TranscriptEntry> {
        self.entries.iter_mut().find(|entry| entry.id() == id)
    }

    fn append_assistant(&mut self, text: &str, now: DateTime<Local>) {
        let mut merged = false;
        if let Some(TranscriptEntry::Assistant { text: buf, .. }) = self.entries.last_mut() {
            buf.push_str(text);
            merged = true;
        }
        if merged {
            self.bump_revision();
            return;
        }
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Assistant {
            id,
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
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Thought {
            id,
            text: Some(String::new()),
            duration: None,
            live: true,
            collapsed: true,
        });
    }

    fn append_thought_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut appended = false;
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Thought {
                live: true,
                text: buf,
                ..
            } = entry
            {
                buf.get_or_insert_with(String::new).push_str(text);
                appended = true;
                break;
            }
        }
        if appended {
            self.bump_revision();
        }
    }

    fn finish_thought(&mut self, tick: Instant) {
        let started = self.thought_started.take();
        let mut finished = false;
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Thought { live, duration, .. } = entry {
                if *live {
                    *live = false;
                    *duration = Some(
                        started
                            .map(|at| tick.saturating_duration_since(at))
                            .unwrap_or(Duration::ZERO),
                    );
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.bump_revision();
        }
    }

    fn tool_started(&mut self, call_id: &str, name: &str, summary: &str) {
        let mut merged = false;
        if let Some(TranscriptEntry::Tool {
            call_id: last_call_id,
            name: last_name,
            summary: last_summary,
            ..
        }) = self.last_running_mut()
        {
            if last_name == name && last_call_id.is_none() {
                *last_call_id = Some(call_id.to_string());
                *last_summary = summary.to_string();
                merged = true;
            }
        }
        if merged {
            self.bump_revision();
            return;
        }
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Tool {
            id,
            call_id: Some(call_id.to_string()),
            name: name.to_string(),
            summary: summary.to_string(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: false,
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

    fn append_tool_output(&mut self, call_id: &str, name: &str, text: &str) {
        let mut found = false;
        if let Some(TranscriptEntry::Tool {
            output,
            output_base_offset,
            output_truncated,
            ..
        }) = self.tool_mut(call_id, name)
        {
            *output_base_offset = output_base_offset.saturating_add(append_capped_output(
                output,
                output_truncated,
                text,
            ));
            found = true;
        }
        if found {
            self.bump_revision();
        }
    }

    fn tool_mut(&mut self, call_id: &str, name: &str) -> Option<&mut TranscriptEntry> {
        let index = self
            .entries
            .iter()
            .rposition(|entry| {
                matches!(
                    entry,
                    TranscriptEntry::Tool {
                        call_id: Some(tool_call_id),
                        ..
                    } if tool_call_id == call_id
                )
            })
            .or_else(|| {
                self.entries.iter().rposition(|entry| {
                    matches!(
                        entry,
                        TranscriptEntry::Tool {
                            call_id: None,
                            name: tool_name,
                            ..
                        } if tool_name == name
                    )
                })
            })?;
        self.entries.get_mut(index)
    }

    fn finish_running(
        &mut self,
        call_id: &str,
        name: &str,
        ok: bool,
        final_summary: &str,
        preview: &str,
        preview_truncated: bool,
    ) {
        let mut found = false;
        if let Some(TranscriptEntry::Tool {
            output,
            output_base_offset,
            output_truncated,
            summary,
            status,
            ..
        }) = self.tool_mut(call_id, name)
        {
            if matches!(name, "read_file" | "list_dir") && !final_summary.is_empty() {
                *summary = final_summary.to_string();
            }
            let preview_already_present = if preview_truncated {
                output.ends_with(preview)
            } else {
                output == preview
            };
            if !preview.is_empty() && !preview_already_present {
                let prior_base_offset = *output_base_offset;
                output.clear();
                *output_base_offset = prior_base_offset.saturating_add(append_capped_output(
                    output,
                    output_truncated,
                    preview,
                ));
            }
            *output_truncated |= preview_truncated;
            *status = if ok {
                ToolStatus::Ok
            } else {
                ToolStatus::Failed
            };
            found = true;
        }
        if found {
            self.bump_revision();
        }
    }

    fn apply_turn_ended(&mut self, outcome: &TurnOutcome, tick: Instant) {
        match outcome {
            TurnOutcome::Completed { .. } | TurnOutcome::Empty => {
                if let Some(started) = self.turn_started {
                    let id = self.alloc_id();
                    self.push_entry(TranscriptEntry::Worked {
                        id,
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

fn append_capped_output(output: &mut String, truncated: &mut bool, text: &str) -> u64 {
    output.extend(text.chars().filter_map(|c| {
        if c == '\r' {
            Some('\n')
        } else if c == '\n' || c == '\t' || !c.is_control() {
            Some(c)
        } else {
            None
        }
    }));
    if output.len() <= TOOL_OUTPUT_BYTES {
        return 0;
    }

    let mut start = output.len() - TOOL_OUTPUT_BYTES;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    start = output
        .grapheme_indices(true)
        .find_map(|(idx, _)| (idx >= start).then_some(idx))
        .unwrap_or(output.len());
    output.drain(..start);
    *truncated = true;
    start as u64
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
    let secs = duration.as_secs();
    if secs >= 1 && duration.subsec_millis() == 0 {
        format!("{secs}s")
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

fn format_tool_copy(name: &str, summary: &str, output: &str, truncated: bool) -> String {
    let mut text = if summary.is_empty() {
        super::render::tool_label(name).to_string()
    } else {
        format!("{}  {summary}", super::render::tool_label(name))
    };
    if !output.is_empty() {
        text.push('\n');
        text.push_str(output);
    }
    if truncated {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[output truncated]");
    }
    text
}

fn format_timestamp(now: DateTime<Local>) -> String {
    now.format("%-I:%M %p").to_string().trim().to_string()
}

fn tool_result_failed(content: &str) -> bool {
    content == "interrupted" || content.contains("permission denied")
}

fn tool_summary_from_arguments(name: &str, arguments: &str) -> String {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return String::new();
    };
    let key = match name {
        "read_file" => Some("target_file"),
        "list_dir" => Some("target_directory"),
        _ => None,
    };
    if let Some(key) = key {
        return args
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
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
    use crate::tui::render::render_entry;
    use nanobuild_types::{ApiBackend, ProviderScope, ReasoningItem};

    fn now() -> chrono::DateTime<chrono::Local> {
        chrono::Local::now()
    }
    fn tick() -> std::time::Instant {
        std::time::Instant::now()
    }

    fn reasoning_item(text: Option<&str>) -> ConversationItem {
        ConversationItem::Reasoning(ReasoningItem {
            scope: ProviderScope::new(ApiBackend::Responses, "test", "test-model"),
            text: text.map(str::to_string),
            encrypted: Some("opaque".into()),
            id: None,
            raw: None,
        })
    }

    fn entry_id(entry: &TranscriptEntry) -> EntryId {
        match entry {
            TranscriptEntry::User { id, .. }
            | TranscriptEntry::Assistant { id, .. }
            | TranscriptEntry::Thought { id, .. }
            | TranscriptEntry::Tool { id, .. }
            | TranscriptEntry::Worked { id, .. }
            | TranscriptEntry::System { id, .. } => *id,
        }
    }

    #[test]
    fn text_deltas_merge_then_tool_opens_new_assistant() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::TextDelta { text: "A".into() }, now(), tick());
        t.apply_event(&SessionEvent::TextDelta { text: "B".into() }, now(), tick());
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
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
    fn tool_output_updates_matching_running_tool_and_is_bounded() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: format!("start\n{}", "x".repeat(TOOL_OUTPUT_BYTES + 32)),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                summary: "exit 0".into(),
                preview: "final output".into(),
                preview_truncated: false,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "\rlater终".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                output,
                output_truncated,
                ..
            } => {
                assert!(*output_truncated);
                assert!(output.len() <= TOOL_OUTPUT_BYTES);
                assert!(output.ends_with("later终"));
                assert!(output.contains('\n'));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn final_previews_are_attached_by_call_id_for_same_named_tools() {
        let mut t = TranscriptModel::default();
        for (call_id, summary) in [("c1", "first.rs"), ("c2", "second.rs")] {
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: call_id.into(),
                    name: "list_dir".into(),
                    summary: summary.into(),
                },
                now(),
                tick(),
            );
        }
        for (call_id, summary, preview) in [
            ("c2", "second.rs", "second body"),
            ("c1", "first.rs", "first body"),
        ] {
            t.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: call_id.into(),
                    name: "list_dir".into(),
                    ok: true,
                    summary: summary.into(),
                    preview: preview.into(),
                    preview_truncated: false,
                },
                now(),
                tick(),
            );
        }

        let tools: Vec<_> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Tool {
                    summary, output, ..
                } => Some((summary.as_str(), output.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            [("first.rs", "first body"), ("second.rs", "second body")]
        );
    }

    #[test]
    fn unmatched_tool_output_and_prompt_queue_metadata_do_not_add_entries() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "missing".into(),
                name: "bash".into(),
                text: "ignored".into(),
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
                ..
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
                call_id: "c1".into(),
                name: "write_file".into(),
                summary: "a.rs (1 lines)".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "write_file".into(),
                ok: true,
                summary: "1 lines".into(),
                preview: "wrote a.rs".into(),
                preview_truncated: false,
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
                call_id: "c1".into(),
                name: "write_file".into(),
                summary: "a.rs (1 lines)".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "write_file".into(),
                ok: true,
                summary: "1 lines".into(),
                preview: "wrote a.rs".into(),
                preview_truncated: false,
            },
            now(),
            tick(),
        );
        let tools: Vec<_> = t
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Tool { .. }))
            .collect();
        assert_eq!(
            tools.len(),
            1,
            "preview must merge across a User row: {tools:?}"
        );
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
            &t.entries()[2],
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                output,
                status: ToolStatus::Ok,
                ..
            } if call_id == "c1" && output == "ok files"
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
            Some(TranscriptEntry::Worked { duration, .. }) => {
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
            &SessionEvent::ReasoningDelta { text: "sec".into() },
            now(),
            start,
        );
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "ret".into() },
            now(),
            start,
        );
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                text,
                live: true,
                duration: None,
                collapsed: true,
                ..
            } => {
                assert_eq!(text.as_deref(), Some("secret"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(t.entries().len(), 1);
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thinking…"]);

        let later = start + Duration::from_millis(3200);
        t.apply_event(&SessionEvent::TextDelta { text: "hi".into() }, now(), later);
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                text,
                live: false,
                duration: Some(d),
                collapsed: true,
                ..
            } => {
                assert_eq!(*d, Duration::from_millis(3200));
                assert_eq!(text.as_deref(), Some("secret"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thought: 3.2s"]);
        match &t.entries()[1] {
            TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "hi"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn replay_reasoning_text_none_and_empty_are_unavailable() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            reasoning_item(Some("visible thought")),
            reasoning_item(None),
            reasoning_item(Some("")),
        ]);
        assert_eq!(t.entries().len(), 3);

        match &t.entries()[0] {
            TranscriptEntry::Thought {
                text,
                live: false,
                duration: None,
                collapsed: true,
                ..
            } => assert_eq!(text.as_deref(), Some("visible thought")),
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Thought {
                text: None,
                live: false,
                duration: None,
                collapsed: true,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        match &t.entries()[2] {
            TranscriptEntry::Thought {
                text: None,
                live: false,
                duration: None,
                collapsed: true,
                ..
            } => {}
            other => panic!("{other:?}"),
        }

        let empty_id = entry_id(&t.entries()[1]);
        t.toggle_collapsed(empty_id);
        assert_eq!(
            render_entry(&t.entries()[1], 80),
            ["◆ Thought", "Thought details unavailable"]
        );
    }

    #[test]
    fn tool_finished_without_running_is_ignored() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "missing".into(),
                name: "bash".into(),
                ok: true,
                summary: "exit 0".into(),
                preview: "ignored".into(),
                preview_truncated: false,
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
        assert_eq!(format_thought(Duration::from_millis(3200)), "3.2s");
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
            Some(TranscriptEntry::Worked { duration, .. }) => {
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
            TranscriptEntry::System { text, kind: SystemKind::Info, .. }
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
                ..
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

    #[test]
    fn running_and_replay_tools_default_expanded() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: false,
                output_base_offset: 0,
                status: ToolStatus::Running,
                ..
            } => {}
            other => panic!("{other:?}"),
        }

        let mut replay = TranscriptModel::default();
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok files"),
        ]);
        match &replay.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: false,
                status: ToolStatus::Ok,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finish_keeps_user_fold_and_output_base_offset() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        let emoji = "👨‍👩‍👧‍👦";
        let prefix = "x".repeat(50);
        let suffix = "y".repeat(TOOL_OUTPUT_BYTES - 10);
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: format!("{prefix}{emoji}{suffix}"),
            },
            now(),
            tick(),
        );

        let (id, offset_before) = match &t.entries()[0] {
            TranscriptEntry::Tool {
                id,
                output,
                output_base_offset,
                output_truncated: true,
                collapsed: false,
                ..
            } => {
                assert!(
                    output.chars().all(|c| c == 'y'),
                    "eviction must land on a grapheme boundary, got {output:?}"
                );
                assert_eq!(
                    *output_base_offset,
                    (prefix.len() + emoji.len()) as u64,
                    "output_base_offset should count the evicted normalized prefix"
                );
                (*id, *output_base_offset)
            }
            other => panic!("{other:?}"),
        };

        let revision = t.content_revision();
        t.set_collapsed(id, true);
        assert_eq!(t.content_revision(), revision);

        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                summary: "exit 0".into(),
                preview: "final output".into(),
                preview_truncated: false,
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: true,
                output_base_offset,
                status: ToolStatus::Ok,
                ..
            } => {
                assert_eq!(*output_base_offset, offset_before);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(render_entry(&t.entries()[0], 80).len(), 1);
    }

    #[test]
    fn concurrent_same_name_tools_finish_by_call_id_without_clobbering_fold() {
        let mut t = TranscriptModel::default();
        for (call_id, summary) in [("c1", "first"), ("c2", "second")] {
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    summary: summary.into(),
                },
                now(),
                tick(),
            );
        }
        let first_id = entry_id(&t.entries()[0]);
        t.set_collapsed(first_id, true);

        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c2".into(),
                name: "bash".into(),
                ok: true,
                summary: "second".into(),
                preview: "second body".into(),
                preview_truncated: false,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: false,
                summary: "first".into(),
                preview: "first body".into(),
                preview_truncated: false,
            },
            now(),
            tick(),
        );

        match &t.entries()[0] {
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                collapsed: true,
                status: ToolStatus::Failed,
                output,
                ..
            } => {
                assert_eq!(call_id, "c1");
                assert_eq!(output, "first body");
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                collapsed: false,
                status: ToolStatus::Ok,
                output,
                ..
            } => {
                assert_eq!(call_id, "c2");
                assert_eq!(output, "second body");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finish_thought_does_not_overwrite_user_collapsed() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            now(),
            tick(),
        );
        let id = entry_id(&t.entries()[0]);
        t.toggle_collapsed(id);
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                collapsed: false, ..
            } => {}
            other => panic!("{other:?}"),
        }
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "done".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                live: false,
                collapsed: false,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        let lines = render_entry(&t.entries()[0], 80);
        assert!(lines.iter().any(|line| line.contains("plan")));
    }

    #[test]
    fn replace_items_does_not_reuse_ids_and_revision_is_monotonic() {
        let mut t = TranscriptModel::default();
        t.echo_user("first", now());
        let old_id = entry_id(&t.entries()[0]);
        let after_echo = t.content_revision();
        assert!(after_echo > 0);

        t.replace_items(&[ConversationItem::user("second")]);
        let new_id = entry_id(&t.entries()[0]);
        assert_ne!(old_id, new_id);
        assert!(t.entry(old_id).is_none());
        assert_eq!(t.entry_index(new_id), Some(0));
        let after_replace = t.content_revision();
        assert!(after_replace > after_echo);

        t.replace_items(&[ConversationItem::user("third")]);
        let newer_id = entry_id(&t.entries()[0]);
        assert_ne!(newer_id, new_id);
        assert_ne!(newer_id, old_id);
        assert!(t.content_revision() > after_replace);
    }

    #[test]
    fn fold_lookups_do_not_bump_revision() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "hmm".into() },
            now(),
            tick(),
        );
        let revision = t.content_revision();
        let ids = t.interactive_ids();
        assert_eq!(ids.len(), 2);
        assert_eq!(t.content_revision(), revision);
        assert!(t.entry(ids[0]).is_some());
        assert_eq!(t.entry_index(ids[0]), Some(0));
        assert_eq!(t.entry_index(ids[1]), Some(1));

        t.set_collapsed(ids[0], true);
        t.toggle_collapsed(ids[1]);
        t.set_collapsed(EntryId(u64::MAX), true);
        t.toggle_collapsed(EntryId(u64::MAX));
        assert_eq!(t.content_revision(), revision);

        t.apply_event(&SessionEvent::TextDelta { text: "A".into() }, now(), tick());
        let after_text = t.content_revision();
        assert!(after_text > revision);
        t.apply_event(&SessionEvent::TextDelta { text: "B".into() }, now(), tick());
        assert!(t.content_revision() > after_text);
    }

    #[test]
    fn copy_thought_returns_raw_reasoning() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "sec".into() },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "ret".into() },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "visible answer".into(),
            },
            now(),
            tick(),
        );
        let id = t.entries()[0].id();
        match t.copy_payload(id) {
            Some(CopyPayload::Thought(text)) => {
                assert_eq!(text, "secret");
                assert!(!text.contains("Thought"));
                assert!(!text.contains("visible answer"));
            }
            other => panic!("{other:?}"),
        }
        assert!(t.copy_payload(t.entries()[1].id()).is_none());
    }

    #[test]
    fn copy_tool_includes_label_summary_and_full_bounded_preview() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        let mut output = String::new();
        for i in 0..12 {
            output.push_str(&format!("copy-row-{i:02}\n"));
        }
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: output,
            },
            now(),
            tick(),
        );
        let id = t.entries()[0].id();
        let payload = match t.copy_payload(id) {
            Some(CopyPayload::Tool(text)) => text,
            other => panic!("{other:?}"),
        };
        assert!(
            payload.starts_with("Bash  build\n"),
            "friendly label/summary must lead the payload: {payload:?}"
        );
        assert!(payload.contains("copy-row-00"));
        assert!(payload.contains("copy-row-11"));
        assert!(
            !payload.contains("◆"),
            "copy must not include the painted header mark: {payload:?}"
        );
        assert!(
            !payload.contains(" running") && !payload.contains(" ok"),
            "copy must not include tool status: {payload:?}"
        );

        let rendered = render_entry(&t.entries()[0], 80).join("\n");
        assert!(
            !rendered.contains("copy-row-00"),
            "visible tool preview is bounded to the last 8 lines: {rendered}"
        );
        assert!(rendered.contains("copy-row-11"));
    }

    #[test]
    fn copy_tool_appends_truncated_marker() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "read_file".into(),
                summary: "src/main.rs".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "read_file".into(),
                ok: true,
                summary: "src/main.rs".into(),
                preview: format!("start\n{}", "x".repeat(TOOL_OUTPUT_BYTES + 64)),
                preview_truncated: true,
            },
            now(),
            tick(),
        );
        let (output, truncated) = match &t.entries()[0] {
            TranscriptEntry::Tool {
                output,
                output_truncated,
                ..
            } => (output.clone(), *output_truncated),
            other => panic!("{other:?}"),
        };
        assert!(truncated);
        assert!(output.len() <= TOOL_OUTPUT_BYTES);

        let payload = match t.copy_payload(t.entries()[0].id()) {
            Some(CopyPayload::Tool(text)) => text,
            other => panic!("{other:?}"),
        };
        assert!(payload.starts_with("Read  src/main.rs\n"));
        assert!(payload.contains(&output));
        assert!(
            payload.ends_with("\n[output truncated]"),
            "truncated copy must append a marker line: {payload:?}"
        );
        let copied_output = payload
            .strip_prefix("Read  src/main.rs\n")
            .and_then(|rest| rest.strip_suffix("\n[output truncated]"))
            .expect("label and marker wrapping");
        assert!(copied_output.len() <= TOOL_OUTPUT_BYTES);
        assert_eq!(copied_output, output);
    }

    #[test]
    fn finish_replaces_partial_stream_with_authoritative_truncated_preview() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "partial prefix\n".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                summary: "exit 0".into(),
                preview: "authoritative tail\n".into(),
                preview_truncated: true,
            },
            now(),
            tick(),
        );

        let (id, output, truncated) = match &t.entries()[0] {
            TranscriptEntry::Tool {
                id,
                output,
                output_truncated,
                ..
            } => (*id, output.as_str(), *output_truncated),
            other => panic!("{other:?}"),
        };
        assert_eq!(output, "authoritative tail\n");
        assert!(truncated);

        let payload = match t.copy_payload(id) {
            Some(CopyPayload::Tool(text)) => text,
            other => panic!("{other:?}"),
        };
        assert!(!payload.contains("partial prefix"));
        assert!(payload.ends_with("authoritative tail\n[output truncated]"));
    }

    #[test]
    fn copy_thought_unavailable_when_text_is_none() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[reasoning_item(None), reasoning_item(Some(""))]);
        assert_eq!(t.entries().len(), 2);
        for entry in t.entries() {
            assert!(matches!(
                t.copy_payload(entry.id()),
                Some(CopyPayload::ThoughtUnavailable)
            ));
        }
    }
}
