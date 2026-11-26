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
        if self.active_turn() == turn_id {
            return;
        }
        self.presentation_source = None;
        self.active_turn = turn_id.to_string();
    }

    pub(crate) fn active_turn(&self) -> &str {
        self.presentation_source
            .as_ref()
            .and_then(|source| source.source.owner.turn_id.as_deref())
            .unwrap_or(&self.active_turn)
    }
    pub(crate) fn activate_source(
        &mut self,
        source: std::sync::Arc<super::processing::PresentationSource>,
    ) {
        self.active_turn = String::new();
        self.presentation_source = Some(source);
    }
    pub(crate) fn source_bytes(&self) -> usize {
        self.source_bytes_for_turn(self.active_turn())
    }
    pub(crate) fn source_bytes_for_turn(&self, turn: &str) -> usize {
        self.session_id
            .len()
            .saturating_add(self.executor_id.len())
            .saturating_add(turn.len())
    }
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }
    pub(crate) fn executor_id(&self) -> &str {
        &self.executor_id
    }
    pub fn source(&self) -> DisplaySource {
        self.source_for_turn(self.active_turn())
    }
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
        let ordinal = self.next_ordinal.entry(turn).or_insert(0);
        let occurrence = *ordinal;
        *ordinal = occurrence
            .checked_add(1)
            .ok_or_else(|| "tool display identity ordinal exhausted".to_string())?;
        self.tool_display_id(occurrence, provider_call_id)
    }

    /// Finalize a tool display id already committed in a v4 `ToolBatchRecord`.
    pub fn finalize_reserved_tool_display_id(
        &mut self,
        display_id: &str,
        provider_call_id: &str,
        batch_id: &str,
        raw_index: usize,
    ) -> Result<String, String> {
        if display_id.is_empty() || batch_id.is_empty() {
            return Err("invalid v4 tool batch reservation".to_string());
        }
        if self
            .tools
            .values()
            .any(|stored| stored.display_id == display_id)
        {
            return Err(format!("duplicate tool display identity `{display_id}`"));
        }
        let turn = self.active_turn().to_owned();
        let occurrence = *self.next_ordinal.get(&turn).unwrap_or(&0);
        let next_occurrence = occurrence
            .checked_add(1)
            .ok_or_else(|| "tool display identity ordinal exhausted".to_string())?;
        let native_key = (self.history_epoch, turn.clone());
        let native_index = *self.native_tools.get(&native_key).unwrap_or(&0);
        let next_native = native_index
            .checked_add(1)
            .ok_or_else(|| "native tool ordinal exhausted".to_string())?;
        if let Some(path) = &self.path {
            ProjectionJournal::open(&session_path_from_identity(path))
                .and_then(|journal| {
                    journal.reserve_and_append_native_tool_verified(
                        display_id,
                        DisplayKind::Tool,
                        self.source(),
                        serde_json::json!({
                            "nativeProjection": {
                                "kind": "tool",
                                "ordinal": native_index,
                                "displayId": display_id,
                            }
                        }),
                    )
                })
                .map_err(|error| error.to_string())?;
        }
        self.persist_line(&serde_json::json!({
            "kind": "tool",
            "turn_id": turn,
            "ordinal": occurrence,
            "provider_call_id": provider_call_id,
            "display_id": display_id,
            "batch_id": batch_id,
            "raw_index": raw_index,
        }))?;
        self.next_ordinal.insert(turn.clone(), next_occurrence);
        self.native_tools.insert(native_key, next_native);
        self.tools.insert(
            ToolKey {
                turn_id: turn,
                ordinal: occurrence,
            },
            StoredTool {
                display_id: display_id.to_string(),
                provider_call_id: provider_call_id.to_string(),
            },
        );
        Ok(display_id.to_string())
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
            self.session_id,
            self.executor_id,
            self.active_turn()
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
                self.session_id,
                self.executor_id,
                self.active_turn()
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
                    self.session_id,
                    self.executor_id,
                    self.active_turn()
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
            self.session_id,
            self.executor_id,
            self.active_turn()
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

    pub fn claim_native_assistant(&mut self) -> Result<protocol::NativeAssistantDisplay, String> {
        let key = (self.active_turn().to_owned(), "assistant".to_string());
        let seen = self.fresh_counts.get(&key).copied().unwrap_or(0);
        let latest = if seen > 1 {
            Some(format!(
                "assistant:{}:{}:{}:{seen}",
                self.session_id,
                self.executor_id,
                self.active_turn()
            ))
        } else {
            self.displays.get(&key).cloned()
        };
        let id = match latest {
            Some(id) if !self.claimed_assistants.contains(&id) => id,
            _ => self.display_id(DisplayKind::Assistant)?,
        };
        self.claimed_assistants.insert(id.clone());
        Ok(protocol::NativeAssistantDisplay {
            id,
            source: self.source(),
        })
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
    #[test]
    fn exhausted_tool_ordinal_never_reuses_a_display_identity() {
        let mut identity = EventIdentity::new("session", "executor");
        identity.set_turn("turn");
        identity.next_ordinal.insert("turn".to_string(), u64::MAX);
        assert!(identity.alloc_tool_display_id("first").is_err());
        assert!(identity.alloc_tool_display_id("second").is_err());
        assert!(identity.tools.is_empty());
        assert_eq!(identity.next_ordinal.get("turn"), Some(&u64::MAX));
    }

    #[test]
    fn restored_exhausted_tool_ordinal_cannot_reuse_the_last_id() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("history.jsonl");
        let line = serde_json::json!({
            "kind": "tool", "turn_id": "turn", "ordinal": u64::MAX,
            "provider_call_id": "old", "display_id": "old-display"
        });
        std::fs::write(identity_path(&session), format!("{line}\n")).unwrap();
        let mut identity = EventIdentity::new("session", "executor");
        identity.bind_session(&session, 0);
        identity.set_turn("turn");
        assert!(identity.alloc_tool_display_id("new").is_err());
        assert_eq!(identity.next_ordinal.get("turn"), Some(&u64::MAX));
    }
    #[tokio::test]
    async fn native_claims_preserve_source_without_persisting_speculative_ordinal_bindings() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("history.jsonl");
        let mut identity = EventIdentity::new("session", "session");
        identity.bind_session(&path, 0);
        identity.set_turn("reused-turn");
        let first = identity.claim_native_assistant().unwrap();
        let second = identity.claim_native_assistant().unwrap();
        assert_ne!(first.id, second.id);
        identity.set_history_epoch(1);
        let third = identity.claim_native_assistant().unwrap();
        assert_ne!(first.id, third.id);
        assert_eq!(third.source.history_epoch, 1);
        let rows = ProjectionJournal::open(&path)
            .unwrap()
            .snapshot()
            .await
            .unwrap();
        assert!(
            rows.iter()
                .all(|row| row.payload.get("nativeProjection").is_none()),
            "an uncommitted native claim may reserve an ID, never bind an occurrence"
        );
    }

    #[test]
    fn finalize_reserved_tool_display_id_writes_projection_before_identity() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("history.jsonl");
        let mut identity = EventIdentity::new("session", "executor");
        identity.bind_session(&session, 0);
        identity.set_turn("turn-1");

        chat::projection_fault::fail_reserve_verified_after(&session, 0);
        let err = identity
            .finalize_reserved_tool_display_id(
                "tool:v4:0123456789abcdef0123456789abcdef:8:executor:0:1",
                "c1",
                "b:0123456789abcdef0123456789abcdef:1",
                0,
            )
            .unwrap_err();
        assert!(!err.is_empty());
        assert!(
            !identity_path(&session).exists(),
            "projection failure must not leave an unreserved line in .identity"
        );
    }
}
