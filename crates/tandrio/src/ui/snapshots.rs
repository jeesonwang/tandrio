use std::path::PathBuf;
use std::time::SystemTime;

use mcp::McpServerStatus;
use shell::{QueuedPromptView, SessionEvent};
use skills::{SkillDiagnostic, SkillInfo};

use crate::extensions_ui::SkillModalGroup;
#[allow(unused_imports)]
pub use tools::{TaskLogPage, TaskRecordSnapshot};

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
pub struct McpsOverlayRow {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub last_error: Option<String>,
    pub tools: Vec<String>,
}

pub type McpsServerSnapshot = McpsOverlayRow;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillsOverlayItem {
    Skill {
        skill: SkillInfo,
        group: SkillModalGroup,
    },
    Diagnostic(SkillDiagnostic),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptQueueView {
    pub running_prompt_id: Option<String>,
    pub queued: Vec<QueuedPromptView>,
    pub unconfirmed: Vec<String>,
}

impl PromptQueueView {
    pub fn apply(&mut self, event: &SessionEvent) {
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
            ..
        } = event
        {
            self.running_prompt_id = running_prompt_id.clone();
            self.queued = queued.clone();
            self.unconfirmed.retain(|id| {
                self.running_prompt_id.as_deref() != Some(id.as_str())
                    && !self.queued.iter().any(|row| row.prompt_id == *id)
            });
        }
    }

    pub fn note_unconfirmed(&mut self, prompt_id: String) {
        if self.running_prompt_id.as_deref() == Some(prompt_id.as_str()) {
            return;
        }
        if self.queued.iter().any(|row| row.prompt_id == prompt_id) {
            return;
        }
        if self.unconfirmed.iter().any(|id| id == &prompt_id) {
            return;
        }
        self.unconfirmed.push(prompt_id);
    }

    pub fn clear_unconfirmed(&mut self) {
        self.unconfirmed.clear();
    }

    pub fn has_unconfirmed(&self) -> bool {
        !self.unconfirmed.is_empty()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Danger,
    Permission,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSlashEntry {
    pub command: String,
    pub help: String,
    pub tab: String,
}
