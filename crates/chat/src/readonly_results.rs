//! Request-local references to complete, visible tool results. Rebuild from
//! observed pairs in order so dropping a source row always restores the text.
use std::collections::{BTreeSet, HashMap};

use protocol::{ConversationItem, InvocationOutcome, ToolCall, ToolResultItem};
use serde::Deserialize;
use serde_json::Value;
use tools::implementations::read_file::ReadFileArgs;
use tools::{parse_executed_tool_metadata, ExecutedToolOrigin, FileReadEvidence, FileReadKey};

use crate::history_items::HistoryItems;
use crate::{LiveRequestRow, TokenLedger};

/// Row numbers refer to visible history before any request-only system insertion.
/// The ledger anchor, in contrast, counts persisted rows.
#[derive(Default)]
pub(crate) struct RequestProjection {
    pub(crate) shortened: Vec<(usize, &'static str)>,
    pub(crate) search_rows: Vec<usize>,
    sources: HashMap<usize, usize>,
    saved_bytes: usize,
    saved_since_sample: u64,
}

impl RequestProjection {
    pub(crate) fn new(
        items: &HistoryItems,
        is_v4: bool,
        excluded: &BTreeSet<u64>,
        anchor: u64,
    ) -> Self {
        let mut projected = Self::default();
        let selected = protocol::RequestBuilder::selected_indices(items, excluded);
        if !selected.clone().any(|i| {
            let ConversationItem::Assistant(assistant) = &items[i] else {
                return false;
            };
            assistant.tool_calls.iter().any(|call| {
                matches!(
                    call.name.as_str(),
                    "tool_search" | "tool_call" | "list_dir" | "grep" | "read_file"
                )
            })
        }) {
            return projected;
        }
        let mut visible = vec![None; items.len()];
        for (row, index) in selected.enumerate() {
            visible[index] = Some(row);
        }
        let mut results = ReadonlyResults::default();
        for (owner, slot, index) in crate::observed_call_triples(
            items,
            is_v4 || items.has_v4_metadata(),
            |i| items.tool_batch(i),
            |i| items.tool_result_binding(i),
        ) {
            let (Some(_), Some(row)) = (visible[owner], visible[index]) else {
                continue;
            };
            let (ConversationItem::Assistant(a), ConversationItem::ToolResult(result)) =
                (&items[owner], &items[index])
            else {
                continue;
            };
            let call = &a.tool_calls[slot];
            if call.name == "tool_search" {
                projected.search_rows.push(row);
                continue;
            }
            let Some(notice) = results.observe(call, result, row) else {
                continue;
            };
            if notice.len() >= result.content.len() {
                continue;
            }
            projected.shortened.push((row, notice));
            // Full-context estimates round once. Incremental ledger entries
            // round each appended item separately.
            projected.saved_bytes += result.content.len() - notice.len();
            if index as u64 >= anchor {
                projected.saved_since_sample +=
                    (result.content.len().div_ceil(4) - notice.len().div_ceil(4)) as u64;
            }
        }
        projected.sources = results.sources;
        projected
    }

    pub(crate) fn ledger(&self, ledger: &TokenLedger) -> TokenLedger {
        let mut projected = ledger.clone();
        projected.estimated_since_model = projected
            .estimated_since_model
            .saturating_sub(self.saved_since_sample);
        projected
    }

    pub(crate) fn apply(&self, visible: &mut [ConversationItem]) {
        for &(row, notice) in &self.shortened {
            if let ConversationItem::ToolResult(result) = &mut visible[row] {
                result.content.clear();
                result.content.push_str(notice);
            }
        }
    }

    pub(crate) fn estimate(
        items: &HistoryItems,
        is_v4: bool,
        excluded: &BTreeSet<u64>,
        extension_context: &str,
    ) -> u64 {
        let projection = Self::new(items, is_v4, excluded, u64::MAX);
        let selected =
            protocol::RequestBuilder::selected_indices(items, excluded).map(|i| &items[i]);
        crate::usage::estimate_visible_tokens(selected, extension_context, projection.saved_bytes)
    }

    pub(crate) fn live_row(
        &self,
        row: usize,
        insert: usize,
        marker: LiveRequestRow,
    ) -> LiveRequestRow {
        match (marker, self.sources.get(&row)) {
            (LiveRequestRow::ObservedTool(submitted), Some(&source_row)) => {
                LiveRequestRow::RepeatedRead {
                    submitted,
                    source_row: source_row + insert,
                }
            }
            (other, _) => other,
        }
    }
}

#[derive(Default)]
struct ReadonlyResults<'a> {
    queries: HashMap<(String, Value), &'a str>,
    files: HashMap<FileReadKey, FileViews<'a>>,
    sources: HashMap<usize, usize>,
}

struct FileViews<'a> {
    digest: [u8; 32],
    // Each view points directly to a full result, never to another placeholder.
    pages: HashMap<Value, (usize, &'a ToolResultItem)>,
}

impl<'a> ReadonlyResults<'a> {
    fn observe(
        &mut self,
        call: &ToolCall,
        result: &'a ToolResultItem,
        row: usize,
    ) -> Option<&'static str> {
        // Even a write of the same bytes invalidates the earlier read. Older
        // histories may lack a key, so invalidate conservatively in that case.
        let executed = parse_executed_tool_metadata(result.display.as_ref());
        let name = executed
            .as_ref()
            .map_or(call.name.as_str(), |tool| &tool.name);
        if matches!(name, "write_file" | "edit_file") && result.ok == Some(true) {
            if let Some(proof) = evidence(result) {
                self.files.remove(proof.key());
            } else {
                self.files.clear();
            }
            return None;
        }
        let tool = executed?;
        if tool.origin != ExecutedToolOrigin::Builtin {
            return None;
        }
        let (kind, notice) = match tool.name.as_str() {
            "read_file" => {
                let args = arguments(call, &tool.name, tool.bridged)?;
                return self.read(result, row, args);
            }
            "list_dir" => (
                "list",
                "[list_dir unchanged] See the earlier identical listing.",
            ),
            "grep" => (
                "search",
                "[grep unchanged] See the earlier identical search result.",
            ),
            _ => return None,
        };
        let args = arguments(call, &tool.name, tool.bridged)?;
        let key = (tool.name, args);
        if !complete_text(result, kind) {
            self.queries.remove(&key);
            return None;
        }
        let previous = self.queries.insert(key, &result.content)?;
        (previous == result.content).then_some(notice)
    }

    fn read(
        &mut self,
        result: &'a ToolResultItem,
        row: usize,
        args: Value,
    ) -> Option<&'static str> {
        const NOTICE: &str = "[read_file unchanged] See the earlier read of this file and range.";
        let Some(proof) = evidence(result) else {
            // The file/version is unknown. Do not reuse an older view across
            // this observation (e.g. a switch to non-text content).
            self.files.clear();
            return None;
        };
        let FileReadEvidence::Read {
            key,
            digest,
            total_lines,
            covered_range,
            truncated_for_context,
            display_digest,
            raw_digest: None,
            raw_len: None,
            byte_range: None,
        } = &proof
        else {
            return None;
        };
        let views = self.files.entry(key.clone()).or_insert_with(|| FileViews {
            digest: *digest,
            pages: HashMap::new(),
        });
        // A change outside the requested lines still starts a new file version.
        if views.digest != *digest {
            views.digest = *digest;
            views.pages.clear();
        }
        let selection = ReadFileArgs::deserialize(&args).ok()?;
        let range = selection.line_range(*total_lines);
        // Only ordinary numbered text is quotable. A default page ending
        // before EOF isn't a full read even when it fits the byte budget.
        if !complete_text(result, "read")
            || result.content.len() <= NOTICE.len()
            || *truncated_for_context
            || range.is_empty()
            || (selection.limit.is_none() && range.end < *total_lines)
            || covered_range.as_ref() != Some(&(range.start + 1..=range.end))
            || display_digest.is_none()
            || result
                .content
                .split_once('|')
                .and_then(|(n, _)| n.parse::<usize>().ok())
                != Some(range.start + 1)
        {
            views.pages.remove(&args);
            return None;
        }
        if let Some(&(source, prior)) = views.pages.get(&args) {
            // Check the bound digest only for duplicate candidates. Identical
            // proof and text verify both rows without hashing unique pages.
            if prior.content == result.content
                && evidence(prior).as_ref() == Some(&proof)
                && proof.matches_read_content(&result.content)
            {
                self.sources.insert(row, source);
                return Some(NOTICE);
            }
        }
        views.pages.insert(args, (row, result));
        None
    }
}

fn evidence(result: &ToolResultItem) -> Option<FileReadEvidence> {
    let meta = result.display.as_ref()?.get("file_read_evidence")?;
    if meta["version"] != 1 {
        return None;
    }
    let proof = FileReadEvidence::deserialize(meta).ok()?;
    proof.fits_display_metadata().then_some(proof)
}

fn arguments(call: &ToolCall, name: &str, bridged: bool) -> Option<Value> {
    let mut args: Value = serde_json::from_str(&call.arguments).ok()?;
    if bridged {
        if call.name != "tool_call" || args.get("name")? != name {
            return None;
        }
        args = args.get_mut("arguments")?.take();
    } else if call.name != name {
        return None;
    }
    args.is_object().then_some(args)
}

fn complete_text(result: &ToolResultItem, kind: &str) -> bool {
    result.ok == Some(true)
        && result.outcome == Some(InvocationOutcome::Succeeded)
        && result.images.is_empty()
        && result.control.is_none()
        && result.display.as_ref().is_some_and(|display| {
            display["type"] == kind && display["data"]["truncated"] == false
                && display["file_read_excluded"] != true
        })
        // Outer shell and compaction caps can clip an otherwise complete result.
        && !result.content.contains("\n[truncated ")
        && !result.content.contains("\n[... truncated ")
}
