//! Persistent display and tool ids. The internal key is session, executor, turn,
//! and invocation ordinal. A provider call id is only a correlation value.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chat::ProjectionJournal;
use protocol::{DisplayKind, DisplaySource, ExecutionOwner};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ToolKey {
    turn_id: String,
    ordinal: u64,
}

#[derive(Clone, Debug)]
struct StoredTool {
    display_id: String,
    #[allow(dead_code)]
    provider_call_id: String,
}

#[derive(Debug)]
pub struct EventIdentity {
    session_id: String,
    executor_id: String,
    path: Option<PathBuf>,
    history_epoch: u64,
    tools: BTreeMap<ToolKey, StoredTool>,
    displays: BTreeMap<(String, String), String>,
    fresh_counts: BTreeMap<(String, String), u64>,
    next_ordinal: BTreeMap<String, u64>,
    active_turn: String,
    pub(crate) presentation_source: Option<std::sync::Arc<super::processing::PresentationSource>>,
    native_assistants: BTreeMap<(u64, String), u64>,
    native_tools: BTreeMap<(u64, String), u64>,
    claimed_assistants: std::collections::BTreeSet<String>,
}

impl EventIdentity {
    pub fn new(session_id: impl Into<String>, executor_id: impl Into<String>) -> Self {
        let session_id = session_id.into();
        let executor_id = executor_id.into();
        Self {
            session_id,
            executor_id,
            path: None,
            history_epoch: 0,
            tools: BTreeMap::new(),
            displays: BTreeMap::new(),
            fresh_counts: BTreeMap::new(),
            next_ordinal: BTreeMap::new(),
            active_turn: String::new(),
            presentation_source: None,
            native_assistants: BTreeMap::new(),
            native_tools: BTreeMap::new(),
            claimed_assistants: Default::default(),
        }
    }

    pub fn set_history_epoch(&mut self, history_epoch: u64) {
        self.history_epoch = history_epoch;
    }

    pub fn history_epoch(&self) -> u64 {
        self.history_epoch
    }

    pub fn bind_session(&mut self, session_path: &Path, history_epoch: u64) {
        self.history_epoch = history_epoch;
        let path = identity_path(session_path);
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                let Some(kind) = value.get("kind").and_then(|kind| kind.as_str()) else {
                    continue;
                };
                let Some(turn_id) = value.get("turn_id").and_then(|turn| turn.as_str()) else {
                    continue;
                };
                let Some(display_id) = value.get("display_id").and_then(|id| id.as_str()) else {
                    continue;
                };
                if kind == "tool" {
                    let ordinal = value
                        .get("ordinal")
                        .and_then(|ordinal| ordinal.as_u64())
                        .unwrap_or(0);
                    let provider_call_id = value
                        .get("provider_call_id")
                        .and_then(|id| id.as_str())
                        .unwrap_or("")
                        .to_string();
                    self.tools.insert(
                        ToolKey {
                            turn_id: turn_id.to_string(),
                            ordinal,
                        },
                        StoredTool {
                            display_id: display_id.to_string(),
                            provider_call_id,
                        },
                    );
                    let next = self.next_ordinal.entry(turn_id.to_string()).or_insert(0);
                    *next = (*next).max(ordinal.saturating_add(1));
                } else {
                    self.displays.insert(
                        (turn_id.to_string(), kind.to_string()),
                        display_id.to_string(),
                    );
                }
            }
        }
        self.path = Some(path);
    }

    pub fn set_turn(&mut self, turn_id: &str) {
        if self.active_turn() == turn_id { return; }
        self.presentation_source = None;
        self.active_turn = turn_id.to_string();
    }

    pub(crate) fn active_turn(&self) -> &str {
        self.presentation_source.as_ref().and_then(|source| source.source.owner.turn_id.as_deref())
            .unwrap_or(&self.active_turn)
    }
    pub(crate) fn activate_source(&mut self, source: std::sync::Arc<super::processing::PresentationSource>) {
        self.active_turn = String::new();
        self.presentation_source = Some(source);
    }
    pub(crate) fn source_bytes(&self) -> usize { self.source_bytes_for_turn(self.active_turn()) }
    pub(crate) fn source_bytes_for_turn(&self, turn: &str) -> usize {
        self.session_id.len().saturating_add(self.executor_id.len()).saturating_add(turn.len())
    }
    pub(crate) fn session_id(&self) -> &str { &self.session_id }
    pub(crate) fn executor_id(&self) -> &str { &self.executor_id }
    pub fn source(&self) -> DisplaySource { self.source_for_turn(self.active_turn()) }
    pub(crate) fn source_for_turn(&self, turn: &str) -> DisplaySource {
        DisplaySource {
            owner: ExecutionOwner {
                session_id: self.session_id.clone(),
                executor_id: Some(self.executor_id.clone()),
                turn_id: Some(turn.to_owned()),
            },
            history_epoch: self.history_epoch,
        }
    }

    pub fn alloc_tool_display_id(&mut self, provider_call_id: &str) -> Result<String, String> {
        let turn = self.active_turn().to_owned();
        let ordinal = self
            .next_ordinal
            .entry(turn)
            .or_insert(0);
        let occurrence = *ordinal;
        *ordinal = occurrence.saturating_add(1);
        self.tool_display_id(occurrence, provider_call_id)
    }

    /// Assign a tool display id before the first visible event for this occurrence.
    fn tool_display_id(
        &mut self,
        occurrence: u64,
        provider_call_id: &str,
    ) -> Result<String, String> {
        let key = ToolKey {
            turn_id: self.active_turn().to_owned(),
            ordinal: occurrence,
        };
        if let Some(stored) = self.tools.get(&key) {
            return Ok(stored.display_id.clone());
        }
        let display_id = format!(
            "tool:{}:{}:{}:{occurrence}",
            self.session_id, self.executor_id, self.active_turn()
        );
        self.persist_line(&serde_json::json!({
            "kind": "tool",
            "turn_id": self.active_turn(),
            "ordinal": occurrence,
            "provider_call_id": provider_call_id,
            "display_id": display_id,
        }))?;
        self.reserve_projection(&display_id, DisplayKind::Tool)?;
        let native_ordinal = self
            .native_tools
            .entry((self.history_epoch, self.active_turn().to_owned()))
            .or_default();
        let native_index = *native_ordinal;
        *native_ordinal += 1;
        if let Some(path) = &self.path {
            ProjectionJournal::open(&session_path_from_identity(path)).and_then(|journal|journal.append_public(DisplayKind::Tool,self.source(),serde_json::json!({"nativeProjection":{"kind":"tool","ordinal":native_index,"displayId":display_id}}))).map_err(|error|error.to_string())?;
        }
        self.tools.insert(
            key,
            StoredTool {
                display_id: display_id.clone(),
                provider_call_id: provider_call_id.to_string(),
            },
        );
        Ok(display_id)
    }

    pub fn display_id(&mut self, kind: DisplayKind) -> Result<String, String> {
        let kind_name = kind_name(kind);
        let key = (self.active_turn().to_owned(), kind_name.to_string());
        if kind == DisplayKind::Compaction {
            let seen = self.fresh_counts.entry(key).or_insert(0);
            *seen = seen.saturating_add(1);
            let seen = *seen;
            let display_id = format!(
                "{kind_name}:{}:{}:{}:{seen}",
                self.session_id, self.executor_id, self.active_turn()
            );
            self.persist_line(&serde_json::json!({
                "kind": kind_name,
                "turn_id": self.active_turn(),
                "display_id": display_id,
                "ordinal": seen,
            }))?;
            self.reserve_projection(&display_id, kind)?;
            return Ok(display_id);
        }
        if matches!(kind, DisplayKind::Assistant | DisplayKind::Thought) {
            let seen = self.fresh_counts.entry(key.clone()).or_insert(0);
            *seen = seen.saturating_add(1);
            let seen = *seen;
            if seen > 1 {
                let display_id = format!(
                    "{kind_name}:{}:{}:{}:{seen}",
                    self.session_id, self.executor_id, self.active_turn()
                );
                self.persist_line(&serde_json::json!({
                    "kind": kind_name,
                    "turn_id": self.active_turn(),
                    "display_id": display_id,
                }))?;
                self.reserve_projection(&display_id, kind)?;
                return Ok(display_id);
            }
        }
        if let Some(id) = self.displays.get(&key) {
            return Ok(id.clone());
        }
        let display_id = format!(
            "{kind_name}:{}:{}:{}",
            self.session_id, self.executor_id, self.active_turn()
        );
        self.persist_line(&serde_json::json!({
            "kind": kind_name,
            "turn_id": self.active_turn(),
            "display_id": display_id,
        }))?;
        self.reserve_projection(&display_id, kind)?;
        self.displays.insert(key, display_id.clone());
        Ok(display_id)
    }

    pub fn bind_native_assistant(&mut self, item: &protocol::AssistantItem) -> Result<u64, String> {
        let key = (self.active_turn().to_owned(), "assistant".to_string());
        let seen = self.fresh_counts.get(&key).copied().unwrap_or(0);
        let latest = if seen > 1 {
            Some(format!(
                "assistant:{}:{}:{}:{seen}",
                self.session_id, self.executor_id, self.active_turn()
            ))
        } else {
            self.displays.get(&key).cloned()
        };
        let id = match latest {
            Some(id) if !self.claimed_assistants.contains(&id) => id,
            _ => self.display_id(DisplayKind::Assistant)?,
        };
        self.claimed_assistants.insert(id.clone());
        let ordinal = self
            .native_assistants
            .entry((self.history_epoch, self.active_turn().to_owned()))
            .or_default();
        let index = *ordinal;
        *ordinal += 1;
        if let Some(path) = &self.path {
            ProjectionJournal::open(&session_path_from_identity(path)).and_then(|journal|journal.append_public(DisplayKind::Assistant,self.source(),serde_json::json!({"nativeProjection":{"kind":"assistant","ordinal":index,"displayId":id,"digest":chat::assistant_projection_digest(item)}}))).map_err(|error|error.to_string())?;
        }
        Ok(index + 1)
    }

    fn persist_line(&self, value: &serde_json::Value) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| error.to_string())?;
        let mut line = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        line.push(b'\n');
        file.write_all(&line).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        Ok(())
    }

    fn reserve_projection(&self, id: &str, kind: DisplayKind) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let session = session_path_from_identity(path);
        let journal = ProjectionJournal::open(&session).map_err(|error| error.to_string())?;
        journal
            .reserve_exact(id.to_string(), kind, self.source())
            .map_err(|error| error.to_string())
    }
}

fn kind_name(kind: DisplayKind) -> &'static str {
    match kind {
        DisplayKind::User => "user",
        DisplayKind::Assistant => "assistant",
        DisplayKind::Thought => "thought",
        DisplayKind::Tool => "tool",
        DisplayKind::Plan => "plan",
        DisplayKind::Compaction => "compaction",
        DisplayKind::ChildSession => "child",
        DisplayKind::Terminal => "terminal",
    }
}

pub fn identity_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".identity");
    session.with_file_name(name)
}

fn session_path_from_identity(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let session_name = name.trim_end_matches(".identity");
    path.with_file_name(session_name)
}

#[cfg(test)]
mod native_projection_tests {
    use super::*;
    #[tokio::test]
    async fn native_ordinals_restart_per_epoch_without_reusing_display_ids() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("history.jsonl");
        let mut identity = EventIdentity::new("session", "session");
        identity.bind_session(&path, 0);
        identity.set_turn("reused-turn");
        let old = identity.alloc_tool_display_id("provider-reused").unwrap();
        let protocol::ConversationItem::Assistant(assistant) =
            protocol::ConversationItem::assistant("same", vec![])
        else {
            unreachable!()
        };
        assert_eq!(identity.bind_native_assistant(&assistant).unwrap(), 1);
        assert_eq!(identity.bind_native_assistant(&assistant).unwrap(), 2);
        identity.set_history_epoch(1);
        identity.set_turn("reused-turn");
        let fresh = identity.alloc_tool_display_id("provider-reused").unwrap();
        assert_eq!(identity.bind_native_assistant(&assistant).unwrap(), 1);
        assert_ne!(old, fresh);
        let rows = ProjectionJournal::open(&path)
            .unwrap()
            .snapshot()
            .await
            .unwrap();
        let current = rows
            .iter()
            .filter(|row| {
                row.source.history_epoch == 1 && row.payload.get("nativeProjection").is_some()
            })
            .collect::<Vec<_>>();
        assert_eq!(current.len(), 2);
        assert!(current
            .iter()
            .all(|row| row.payload["nativeProjection"]["ordinal"] == 0));
    }
}
