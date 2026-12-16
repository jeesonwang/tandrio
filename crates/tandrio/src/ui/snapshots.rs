use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::SystemTime;

use agent::{AgentRole, PromptMode, RoleOutputSchema, RoleSource, RoleSourceKind};
use mcp::McpServerStatus;
use protocol::ThinkingLevel;
use shell::{QueuedPromptView, SessionEvent};
use skills::{SkillDiagnostic, SkillInfo};
use tools::{ForkTurns, ToolScope};

use crate::extensions_ui::SkillModalGroup;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPickerEntry {
    pub last_turn: Option<chat::LastTurn>,
    pub path: PathBuf,
    pub title: String,
    pub detail: String,
    pub modified: SystemTime,
    pub id: Option<String>,
    pub created_at: Option<SystemTime>,
    pub git_branch: Option<String>,
    pub creation_source: Option<protocol::SessionCreationSource>,
}

impl SessionPickerEntry {
    pub(crate) fn last_turn_label(&self) -> Option<&'static str> {
        self.last_turn.map(|turn| match turn {
            chat::LastTurn::NoFinalReply => "No final reply",
            chat::LastTurn::Replied => "Replied",
            chat::LastTurn::Cancelled => "Cancelled",
            chat::LastTurn::Interrupted => "Interrupted",
            chat::LastTurn::Failed => "Failed",
            chat::LastTurn::Denied => "Denied",
            chat::LastTurn::Waiting => "Awaiting input",
        })
    }

    pub fn session_id(&self) -> String {
        self.id
            .clone()
            .or_else(|| chat::session_file_id(&self.path))
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }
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

/// Display fields from an effective role definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleCatalogItem {
    pub name: String,
    pub description: String,
    pub source_kind: RoleSourceKind,
    pub source_location: String,
    pub default_model: Option<String>,
    pub default_reasoning_effort: Option<ThinkingLevel>,
    pub fork_turns: Option<ForkTurns>,
    pub can_delegate: bool,
    pub can_background_bash: bool,
    pub tool_scope_summary: String,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: BTreeSet<String>,
    pub max_turns: Option<u32>,
    pub prompt_mode: Option<PromptMode>,
    pub output_schema: Option<RoleOutputSchema>,
}

impl RoleCatalogItem {
    pub(crate) fn from_role(role: &AgentRole, source: Option<&RoleSource>) -> Self {
        let tool_scope_summary = match role.tool_scope() {
            ToolScope::All => "All tools".into(),
            ToolScope::AllowSet(names) => format!("{} allowed", names.len()),
            ToolScope::Exclude(names) => format!("All except {}", names.len()),
        };
        Self {
            name: role.name.clone(),
            description: role.description.clone(),
            source_kind: source.map_or(RoleSourceKind::Other, |source| source.kind),
            source_location: source
                .map_or_else(|| "unknown".into(), |source| source.location.clone()),
            default_model: role.default_model.clone(),
            default_reasoning_effort: role.default_reasoning_effort,
            fork_turns: role.fork_turns,
            can_delegate: role.can_delegate,
            can_background_bash: role.can_background_bash,
            tool_scope_summary,
            allowed_tools: role.allowed_tools.clone(),
            disallowed_tools: role.disallowed_tools.clone(),
            max_turns: role.max_turns,
            prompt_mode: role.prompt_mode,
            output_schema: role.output.clone(),
        }
    }

    pub(crate) fn source_label(kind: RoleSourceKind) -> &'static str {
        match kind {
            RoleSourceKind::Project => "Project",
            RoleSourceKind::User => "User",
            RoleSourceKind::Config => "Config",
            RoleSourceKind::BuiltIn => "Built-in",
            RoleSourceKind::Other => "Other",
        }
    }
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UiOperation {
    Loading,
    Clearing,
    Forking,
    SwitchingModel { target: String },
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
