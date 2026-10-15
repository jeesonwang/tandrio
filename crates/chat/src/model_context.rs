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
    #[serde(default)]
    excluded: BTreeSet<String>,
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

    pub fn exclude(&mut self, prompt_id: &str) {
        self.excluded.insert(prompt_id.to_string());
    }

    pub fn excluded_indexes(&self) -> BTreeSet<u64> {
        self.excluded
            .iter()
            .filter_map(|prompt_id| self.prompts.get(prompt_id).copied())
            .collect()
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

pub fn boundary_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".model-context");
    session.with_file_name(name)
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
