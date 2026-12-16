//! Turns excluded from the next model context. Display history keeps them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use protocol::ConversationItem;
use serde::{Deserialize, Serialize};

use crate::ChatResult;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelContextBoundary {
    #[serde(default)]
    prompts: BTreeMap<String, u64>,
    /// Display metadata only. Never insert an outcome into model-visible messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_turn: Option<(u64, serde_json::Value)>,
    #[serde(default)]
    excluded: BTreeSet<String>,
    /// Epoch this boundary was written for. A mismatch means the indexes belong
    /// to a replaced history and must not exclude the restored turns.
    #[serde(default)]
    history_epoch: u64,
}

impl ModelContextBoundary {
    pub fn load(session: &Path) -> Self {
        let path = boundary_path(session);
        let Ok(bytes) = fs::read(&path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn associate(&mut self, prompt_id: &str, prompt_index: u64) {
        self.prompts.insert(prompt_id.to_string(), prompt_index);
    }

    /// Resolve the actor's existing execution ID association without copying it.
    pub(crate) fn associated_prompt_index(&self, prompt_id: &str) -> Option<u64> {
        self.prompts.get(prompt_id).copied()
    }

    pub(crate) fn associated_prompt_index_at_epoch(
        &self,
        prompt_id: &str,
        epoch: u64,
    ) -> Option<u64> {
        (self.history_epoch == epoch)
            .then(|| self.associated_prompt_index(prompt_id))
            .flatten()
    }

    pub fn exclude(&mut self, prompt_id: &str, items: &[ConversationItem], history_epoch: u64) {
        if self.history_epoch != history_epoch {
            self.rebind(items, history_epoch);
        }
        self.history_epoch = history_epoch;
        self.excluded.insert(prompt_id.to_string());
    }

    pub(crate) fn trailing_tool_is_visible(&self, items: &[ConversationItem], epoch: u64) -> bool {
        if self.history_epoch != epoch || self.excluded.is_empty() {
            return true;
        }
        let index = items
            .iter()
            .rev()
            .find_map(|item| match item {
                ConversationItem::User(user) => Some(user.prompt_index),
                _ => None,
            })
            .flatten();
        index.is_none_or(|index| {
            !self
                .excluded
                .iter()
                .any(|id| self.associated_prompt_index(id) == Some(index))
        })
    }

    pub fn excluded_indexes(&self) -> BTreeSet<u64> {
        self.excluded
            .iter()
            .filter_map(|prompt_id| self.prompts.get(prompt_id).copied())
            .collect()
    }

    /// Indexes that still name a user turn in `items` for this epoch.
    pub fn applicable_indexes(
        &self,
        items: &[ConversationItem],
        history_epoch: u64,
    ) -> BTreeSet<u64> {
        if self.history_epoch != history_epoch {
            return BTreeSet::new();
        }
        let live = live_user_indexes(items);
        self.excluded_indexes()
            .into_iter()
            .filter(|index| live.contains(index))
            .collect()
    }

    /// Drop exclusions whose prompt index is not on the current items, and stamp
    /// the epoch that replaced or rewound the history.
    pub fn rebind(&mut self, items: &[ConversationItem], history_epoch: u64) {
        let live = live_user_indexes(items);
        self.prompts.retain(|_, index| live.contains(index));
        if self
            .last_turn
            .as_ref()
            .is_some_and(|(index, _)| !live.contains(index))
        {
            self.last_turn = None;
        }
        self.excluded.retain(|prompt_id| {
            self.prompts
                .get(prompt_id)
                .is_some_and(|index| live.contains(index))
        });
        self.history_epoch = history_epoch;
    }

    pub(crate) fn record_outcome(
        &mut self,
        session: &Path,
        prompt_id: &str,
        outcome: crate::LastTurn,
    ) -> ChatResult<()> {
        let Some(index) = self.associated_prompt_index(prompt_id) else {
            return Ok(());
        };
        self.last_turn = Some((index, serde_json::to_value(outcome)?));
        self.store(session)
    }

    pub fn store(&self, session: &Path) -> ChatResult<()> {
        let path = boundary_path(session);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                crate::persist::ensure_private_session_dir(parent)?;
            }
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        crate::persist::write_private_bytes_atomic(&path, &bytes)?;
        Ok(())
    }
}

/// Read only the result for this history's latest indexed user prompt.
/// Ignore older sessions, stale metadata after rewind, and unsupported values.
pub(crate) fn recorded_outcome(session: &Path, index: u64) -> Option<crate::LastTurn> {
    #[derive(Deserialize)]
    struct Summary {
        last_turn: (u64, crate::LastTurn),
    }
    let bytes =
        crate::persist::read_regular_bounded(&boundary_path(session), 4 * 1024 * 1024).ok()?;
    let summary: Summary = serde_json::from_slice(&bytes).ok()?;
    (summary.last_turn.0 == index).then_some(summary.last_turn.1)
}

pub fn boundary_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".model-context");
    session.with_file_name(name)
}

fn live_user_indexes(items: &[ConversationItem]) -> BTreeSet<u64> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => user.prompt_index,
            _ => None,
        })
        .collect()
}

pub fn omit_excluded_turns(
    items: &[ConversationItem],
    excluded_indexes: &BTreeSet<u64>,
) -> Vec<ConversationItem> {
    if excluded_indexes.is_empty() {
        return items.to_vec();
    }
    let mut skipping = false;
    let mut kept = Vec::with_capacity(items.len());
    for item in items {
        if let ConversationItem::User(user) = item {
            skipping = user
                .prompt_index
                .is_some_and(|index| excluded_indexes.contains(&index));
            if skipping {
                continue;
            }
            kept.push(item.clone());
            continue;
        }
        if matches!(
            item,
            ConversationItem::System(_)
                | ConversationItem::SessionMeta(_)
                | ConversationItem::Route(_)
        ) {
            kept.push(item.clone());
            continue;
        }
        if skipping {
            continue;
        }
        kept.push(item.clone());
    }
    kept
}
