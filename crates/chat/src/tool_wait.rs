//! Short-lived recovery evidence. Only the history writer changes this metadata.
//! Neither the prompt nor the user's response is copied into it.
use protocol::ConversationItem;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::history_items::HistoryItems;

/// The interaction blocking this tool call.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolWait {
    Approval,
    Answer,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PendingToolWait {
    index: usize,
    fingerprint: [u8; 32],
    phase: ToolWait,
}

/// One native stream's unambiguous early-to-final provider IDs. The
/// dispatcher resolves them before submitting the sample to the writer.
#[derive(Clone, Default)]
pub struct StreamedToolIds(
    std::sync::Arc<std::sync::OnceLock<std::collections::HashMap<String, String>>>,
);

impl StreamedToolIds {
    pub fn resolve(&self, ids: std::collections::HashMap<String, String>) {
        let _ = self.0.set(ids);
    }
}

pub(crate) struct WaitCall {
    pub id: String,
    pub stream: Option<StreamedToolIds>,
}

impl WaitCall {
    pub fn final_id(&self) -> Option<&str> {
        match &self.stream {
            Some(stream) => stream.0.get()?.get(&self.id).map(String::as_str),
            None => Some(&self.id),
        }
    }
}

pub(crate) struct AmbiguousCall;

pub(crate) type ToolWaits = std::collections::BTreeMap<u64, PendingToolWait>;

fn fingerprint(assistant: &protocol::AssistantItem, id: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(crate::native_append::assistant_digest(assistant));
    hash.update(assistant.created_at.as_deref().unwrap_or_default());
    hash.update([0]);
    hash.update(id);
    hash.finalize().into()
}

impl PendingToolWait {
    pub(crate) fn capture_streamed(
        items: &HistoryItems,
        sample_start: usize,
        id: &str,
    ) -> Option<Self> {
        let mut calls = items[sample_start..]
            .iter()
            .flat_map(|item| match item {
                ConversationItem::Assistant(a) => a.tool_calls.as_slice(),
                _ => &[],
            })
            .filter(|call| call.id == id);
        let call = calls.next()?;
        // Ambiguous or discarded calls must keep the conservative repair.
        if calls.next().is_some()
            || !matches!(call.name.as_str(), "read_file" | "grep" | "list_dir")
        {
            return None;
        }
        Self::capture(items, id, false, ToolWait::Approval)
            .ok()
            .flatten()
    }

    /// A missing call may still be streaming. An ambiguous one must never
    /// become a deferred approval for a later sample with the same id.
    pub(crate) fn capture(
        items: &HistoryItems,
        call_id: &str,
        reliable: bool,
        phase: ToolWait,
    ) -> Result<Option<Self>, AmbiguousCall> {
        let mut matched = None;
        for (index, item) in items.iter().enumerate().rev() {
            let assistant = match item {
                ConversationItem::User(_)
                | ConversationItem::TurnAborted(_)
                | ConversationItem::ToolResult(_) => break,
                ConversationItem::Assistant(a) => a,
                _ => continue,
            };
            // A v4 batch covers all assistant rows in the sample. Reliable
            // clients address a display id. Native clients only know the
            // provider id, which may be empty on multiple selected entries.
            if let Some(batch) = items.tool_batch(index) {
                let mut entries = batch.entries.iter().filter(|entry| {
                    entry.selected
                        && if reliable {
                            entry.display_id.as_deref() == Some(call_id)
                        } else {
                            entry.provider_call_id == call_id
                        }
                });
                if let Some(entry) = entries.next() {
                    if entries.next().is_some() || matched.is_some() {
                        return Err(AmbiguousCall);
                    }
                    let display = entry.display_id.as_deref().ok_or(AmbiguousCall)?;
                    matched = Some((index, assistant, display));
                }
                break;
            }
            if !reliable {
                for call in &assistant.tool_calls {
                    if call.id == call_id && matched.replace((index, assistant, call_id)).is_some()
                    {
                        return Err(AmbiguousCall);
                    }
                }
            }
        }
        Ok(matched.map(|(index, assistant, id)| Self {
            index,
            fingerprint: fingerprint(assistant, id),
            phase,
        }))
    }
}

pub(crate) fn interrupted_result(
    waits: &ToolWaits,
    index: usize,
    assistant: &protocol::AssistantItem,
    id: &str,
) -> &'static str {
    let mut key = None;
    for wait in waits.values().filter(|wait| wait.index == index) {
        if wait.fingerprint == *key.get_or_insert_with(|| fingerprint(assistant, id)) {
            return match wait.phase {
                ToolWait::Approval => protocol::INTERRUPTED_APPROVAL_RESULT,
                ToolWait::Answer => protocol::INTERRUPTED_QUESTION_RESULT,
            };
        }
    }
    protocol::INTERRUPTED_TOOL_RESULT
}
