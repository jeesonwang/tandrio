use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::SystemTime;

use mcp::McpServerStatus;
use shell::{QueuedPromptView, SessionEvent};
use skills::{SkillDiagnostic, SkillInfo};
use unicode_segmentation::UnicodeSegmentation;

use crate::config::ModelCatalogEntry;
use crate::extensions_ui::SkillModalGroup;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPickerEntry {
    pub path: PathBuf,
    pub title: String,
    pub detail: String,
    pub modified: SystemTime,
    pub id: Option<String>,
    pub created_at: Option<SystemTime>,
    pub git_branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindPick {
    pub prompt_index: u64,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewindOverlay {
    Picker {
        points: Vec<RewindPick>,
        selected: usize,
    },
    Confirm {
        target: u64,
        preview: String,
        selected: usize,
    },
}

impl RewindOverlay {
    pub fn picker(points: Vec<RewindPick>) -> Option<Self> {
        if points.is_empty() {
            return None;
        }
        let selected = points.len() - 1;
        Some(Self::Picker { points, selected })
    }

    pub fn confirm(target: u64, preview: impl Into<String>) -> Self {
        Self::Confirm {
            target,
            preview: preview.into(),
            selected: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteOverlay {
    Confirm { selected: usize },
}

impl DeleteOverlay {
    pub fn confirm() -> Self {
        Self::Confirm { selected: 0 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpOverlay {
    pub session_id: String,
    pub selected: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpsOverlayRow {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub last_error: Option<String>,
    pub tools: Vec<String>,
}

pub type McpsServerSnapshot = McpsOverlayRow;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpsOverlay {
    pub servers: Vec<McpsOverlayRow>,
    pub selected: usize,
    pub expanded: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillsOverlayItem {
    Skill {
        skill: SkillInfo,
        group: SkillModalGroup,
    },
    Diagnostic(SkillDiagnostic),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillsOverlay {
    pub items: Vec<SkillsOverlayItem>,
    pub selected: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOverlay {
    pub selected: usize,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusOverlay {
    pub selected: usize,
    pub lines: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOverlay {
    pub selected: usize,
    pub current: String,
    pub entries: Vec<ModelCatalogEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameOverlay {
    pub buffer: String,
    pub cursor: usize,
}

impl RenameOverlay {
    pub(crate) fn clamp_cursor(&mut self) {
        if self.cursor > self.buffer.len() {
            self.cursor = self.buffer.len();
        }
        if self.cursor < self.buffer.len() {
            self.cursor = self
                .buffer
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .take_while(|i| *i <= self.cursor)
                .last()
                .unwrap_or(0);
        }
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        let filtered: String = s
            .chars()
            .filter(|c| *c == '\t' || !c.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        self.clamp_cursor();
        self.buffer.insert_str(self.cursor, &filtered);
        self.cursor += filtered.len();
    }

    pub(crate) fn insert_char(&mut self, c: char) {
        if c.is_control() && c != '\t' {
            return;
        }
        self.clamp_cursor();
        self.buffer.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub(crate) fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        let start = self.cursor - prev;
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub(crate) fn delete(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.buffer.len() {
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.buffer
            .replace_range(self.cursor..self.cursor + next, "");
    }

    pub(crate) fn move_left(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        self.cursor -= prev;
    }

    pub(crate) fn move_right(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.buffer.len() {
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.cursor += next;
    }

    pub(crate) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_end(&mut self) {
        self.cursor = self.buffer.len();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuePane {
    pub selected: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptQueueView {
    pub running_prompt_id: Option<String>,
    pub queued: Vec<QueuedPromptView>,
}

impl PromptQueueView {
    pub fn apply(&mut self, event: &SessionEvent) {
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
        } = event
        {
            self.running_prompt_id = running_prompt_id.clone();
            self.queued = queued.clone();
        }
    }

    pub fn queued_count(&self) -> usize {
        self.queued.len()
    }

    pub fn busy(&self) -> bool {
        self.running_prompt_id.is_some() || self.queued_count() > 0
    }

    pub fn mark_submitted(&mut self, prompt_id: String) {
        if !self.busy() {
            self.running_prompt_id = Some(prompt_id);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiOperation {
    LoadingSession,
    ClearingSession,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemKind {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSlashEntry {
    pub command: String,
    pub help: String,
    pub tab: String,
}
