//! Rebuild file-read evidence from retained, observed tool invocations.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use chat::{ReplayHistoryBundle, ToolResultSource};
use protocol::{ConversationItem, InvocationOutcome, ToolCall, ToolResultItem};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use tools::implementations::{
    read_file::ReadFileArgs, search_replace::SearchReplaceArgs, write_file::WriteFileArgs,
};
use tools::{
    file_read_digest, track_key, FileReadEvidence, FileReadKey, FileReadPathMode, FileReadSnapshot,
    FileReadState, ToolDisplayData, WorkspaceIdentity,
};

use super::tool_calls::{guarded_context, operation_policy, BatchFileReads};
use super::{TurnCtx, TurnOutcome};
use tools::FileReadInitialization;

/// (assistant row, raw call slot, observed result row).
fn observed_calls(bundle: &ReplayHistoryBundle) -> Vec<(usize, usize, usize)> {
    if !bundle.is_v4 {
        return legacy_calls(&bundle.items);
    }
    let batches: HashMap<_, _> = bundle.tool_batches.iter().map(|(i, b)| (*i, b)).collect();
    let results: HashMap<_, _> = bundle
        .tool_result_bindings
        .iter()
        .map(|(i, b)| (*i, b))
        .collect();
    let mut active = None;
    let mut slots = HashMap::new();
    let mut observed = Vec::new();
    for (i, item) in bundle.items.iter().enumerate() {
        match item {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => {
                active = None;
                slots.clear();
            }
            ConversationItem::Assistant(_) => {
                slots.clear();
                active = batches
                    .get(&i)
                    .copied()
                    .filter(|b| b.version == chat::TOOL_BATCH_IDENTITY_VERSION);
                if let Some(batch) = active {
                    if batch.assistant_count > i + 1 {
                        continue;
                    }
                    if let Ok(rows) = chat::batch_assistant_indices(
                        &bundle.items,
                        |j| batches.contains_key(&j),
                        i,
                        batch.assistant_count,
                    ) {
                        for entry in batch.entries.iter().filter(|entry| entry.selected) {
                            let Some(&row) = rows.get(entry.assistant_offset) else {
                                continue;
                            };
                            let ConversationItem::Assistant(a) = &bundle.items[row] else {
                                continue;
                            };
                            if a.tool_calls
                                .get(entry.raw_index)
                                .is_some_and(|c| c.id == entry.provider_call_id)
                            {
                                slots.insert(
                                    (entry.assistant_offset, entry.raw_index),
                                    (row, entry),
                                );
                            }
                        }
                    }
                }
            }
            ConversationItem::ToolResult(result) => {
                let (Some(batch), Some(binding)) = (active, results.get(&i)) else {
                    continue;
                };
                if binding.version != chat::TOOL_RESULT_BINDING_VERSION
                    || binding.batch_id != batch.batch_id
                    || binding.provider_call_id != result.tool_call_id
                {
                    continue;
                }
                let slot = (binding.assistant_offset, binding.raw_index);
                let Some(&(row, entry)) = slots.get(&slot) else {
                    continue;
                };
                if entry.provider_call_id == binding.provider_call_id
                    && entry.display_id.as_deref() == Some(&binding.display_id)
                {
                    slots.remove(&slot);
                    if binding.source == ToolResultSource::Observed {
                        observed.push((row, entry.raw_index, i));
                    }
                }
            }
            _ => {}
        }
    }
    observed
}

/// Older JSONL has no slot identity. Require the whole group to close, with one
/// unique nonempty provider ID on each side, before admitting any of its proof.
fn legacy_calls(items: &[ConversationItem]) -> Vec<(usize, usize, usize)> {
    let mut calls = HashMap::new();
    let mut results = Vec::new();
    let mut ambiguous = false;
    let mut output = Vec::new();
    let flush = |calls: &mut HashMap<&str, (usize, usize)>,
                 results: &mut Vec<(usize, usize, usize)>,
                 ambiguous: &mut bool,
                 output: &mut Vec<_>| {
        if calls.is_empty() && !*ambiguous {
            output.append(results);
        }
        calls.clear();
        results.clear();
        *ambiguous = false;
    };
    let mut saw_result = false;
    for (i, item) in items.iter().enumerate() {
        match item {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => {
                flush(&mut calls, &mut results, &mut ambiguous, &mut output);
                saw_result = false;
            }
            ConversationItem::Assistant(assistant) => {
                if saw_result {
                    flush(&mut calls, &mut results, &mut ambiguous, &mut output);
                    saw_result = false;
                }
                for (j, call) in assistant.tool_calls.iter().enumerate() {
                    if call.id.is_empty() || calls.insert(call.id.as_str(), (i, j)).is_some() {
                        ambiguous = true;
                    }
                }
            }
            ConversationItem::ToolResult(result) => {
                saw_result = true;
                if let Some((i_call, j)) = calls.remove(result.tool_call_id.as_str()) {
                    results.push((i_call, j, i));
                } else {
                    ambiguous = true;
                }
            }
            _ => {}
        }
    }
    flush(&mut calls, &mut results, &mut ambiguous, &mut output);
    output
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileReadReplayMode {
    Cold,
    Compact,
    Fork,
    Rewind,
}

#[derive(Default)]
struct ReplayLane {
    state: FileReadState,
    // Only legacy exact-edit replay needs predecessor text. Drop this
    // temporary reconstruction when the replay is finished.
    bodies: HashMap<FileReadKey, String>,
    needs_bodies: bool,
}

impl ReplayLane {
    fn remember_full(&mut self, key: &FileReadKey, text: &str) {
        self.state.apply(&FileReadEvidence::Write {
            key: key.clone(),
            digest: file_read_digest(text),
            total_lines: text.lines().count(),
        });
        if !self.needs_bodies {
            return;
        }
        if self.bodies.len() >= tools::MAX_FILE_READS && !self.bodies.contains_key(key) {
            let live = self.state.snapshot();
            self.bodies.retain(|k, _| live.contains_key(k));
        }
        self.bodies.insert(key.clone(), text.to_owned());
    }
    fn remove(&mut self, key: &FileReadKey) {
        self.state.remove(key);
        self.bodies.remove(key);
    }
}

// Legacy numbered output strips the terminal newline. Carry both candidates
// through exact edits until an authoritative digest selects the matching one.
struct ReplayCandidates([FileReadSnapshot; 2]);

impl ReplayCandidates {
    fn matching(
        &self,
        key: &FileReadKey,
        digest: [u8; 32],
        lines: usize,
    ) -> Option<tools::FileReadEntry> {
        self.0
            .iter()
            .filter_map(|map| map.get(key))
            .find(|e| e.digest == digest && e.total_lines == lines)
            .cloned()
    }
    fn intersect(&self, current: &FileReadSnapshot) -> FileReadSnapshot {
        current
            .iter()
            .filter_map(|(k, e)| Some((k.clone(), self.matching(k, e.digest, e.total_lines)?)))
            .collect()
    }
}

struct ReplayScope<'a> {
    cwd: &'a Path,
    workspace: Option<&'a WorkspaceIdentity>,
    path_mode: FileReadPathMode,
}

impl ReplayScope<'_> {
    fn key(&self, path: &str) -> FileReadKey {
        track_key(self.cwd, self.workspace, self.path_mode, Path::new(path))
    }
}

fn retained_rows(items: &[ConversationItem], excluded: &BTreeSet<u64>) -> Vec<bool> {
    let mut skipping = false;
    items
        .iter()
        .map(|item| {
            if let ConversationItem::User(user) = item {
                skipping = user.prompt_index.is_some_and(|p| excluded.contains(&p));
            }
            !skipping
                || matches!(
                    item,
                    ConversationItem::System(_)
                        | ConversationItem::SessionMeta(_)
                        | ConversationItem::Route(_)
                )
        })
        .collect()
}

fn replay_file_reads(
    bundle: &ReplayHistoryBundle,
    scope: &ReplayScope<'_>,
    mode: FileReadReplayMode,
    retained: &[bool],
) -> ReplayCandidates {
    let observed = observed_calls(bundle);
    let needs_bodies = observed.iter().any(|&(row,slot,result_row)| {
        retained[row] && retained[result_row]
            && matches!(&bundle.items[row], ConversationItem::Assistant(a) if a.tool_calls[slot].name == "search_replace")
            && matches!(&bundle.items[result_row], ConversationItem::ToolResult(r) if r.display.as_ref().and_then(|d| d.get("file_read_evidence")).is_none())
    });
    let mut lanes = std::array::from_fn(|_| ReplayLane {
        needs_bodies,
        ..Default::default()
    });
    let mut last_used = HashMap::new();
    for (row, slot, result_row) in observed {
        if !retained[row] || !retained[result_row] {
            continue;
        }
        let ConversationItem::Assistant(a) = &bundle.items[row] else {
            continue;
        };
        let ConversationItem::ToolResult(result) = &bundle.items[result_row] else {
            continue;
        };
        if result.ok == Some(false)
            || !match result.outcome {
                Some(o) => o == InvocationOutcome::Succeeded,
                None => result.ok == Some(true),
            }
        {
            continue;
        }
        if let Some(key) = apply_call(&mut lanes, scope, mode, &a.tool_calls[slot], result) {
            // Newline variants can have different valid keys. Bound their union,
            // using the actual chronological result index for eviction.
            if lanes.iter().any(|lane| lane.state.get(&key).is_some()) {
                last_used.insert(key, result_row);
            } else {
                last_used.remove(&key);
            }
            if last_used.len() > tools::MAX_FILE_READS {
                let oldest = last_used
                    .iter()
                    .min_by_key(|(_, row)| *row)
                    .unwrap()
                    .0
                    .clone();
                last_used.remove(&oldest);
                for lane in &mut lanes {
                    lane.remove(&oldest);
                }
            }
        }
    }
    ReplayCandidates(lanes.map(|lane| lane.state.snapshot()))
}

fn read_display(
    result: &ToolResultItem,
    args: &ReadFileArgs,
    scope: &ReplayScope<'_>,
) -> Option<(tools::ReadDisplay, Option<std::ops::RangeInclusive<usize>>)> {
    let ToolDisplayData::Read(display) =
        ToolDisplayData::deserialize(result.display.as_ref()?).ok()?
    else {
        return None;
    };
    if display.truncated
        || !result.images.is_empty()
        || display.path != tools::workspace_display_path(scope.cwd, &args.target_file)
    {
        return None;
    }
    let total = display.total_lines;
    let start = match args.offset.unwrap_or(1) {
        n if n < 0 => total.saturating_sub(n.unsigned_abs() as usize),
        n => (n as usize).saturating_sub(1),
    }
    .min(total);
    let end = start.saturating_add(args.limit.unwrap_or(1000)).min(total);
    if start == end {
        return (total == 0
            && display.start_line == 0
            && display.content.is_empty()
            && result.content.is_empty())
        .then_some((display, None));
    }
    if display.start_line != start + 1 || result.content.len() > tools::MAX_DISPLAY_BYTES {
        return None;
    }
    let mut lines = result.content.split('\n');
    let mut raw = display.content.split('\n');
    for index in start + 1..=end {
        let (number, line) = lines.next()?.split_once('|')?;
        if number != index.to_string() || Some(line) != raw.next() {
            return None;
        }
    }
    (lines.next().is_none() && raw.next().is_none()).then_some((display, Some(start + 1..=end)))
}

fn builtin_args<T: serde::de::DeserializeOwned>(call: &ToolCall) -> Result<T, serde_json::Error> {
    serde_json::from_str(&call.arguments).or_else(|err| {
        let repaired = protocol::repaired_tool_arguments(&call.arguments).ok_or(err)?;
        serde_json::from_str(&repaired)
    })
}

fn apply_call(
    lanes: &mut [ReplayLane; 2],
    scope: &ReplayScope<'_>,
    mode: FileReadReplayMode,
    call: &ToolCall,
    result: &ToolResultItem,
) -> Option<FileReadKey> {
    let metadata = result
        .display
        .as_ref()
        .and_then(|v| v.get("file_read_evidence"));
    let proof = match metadata {
        Some(v) if v["version"] == 1 => match FileReadEvidence::deserialize(v) {
            Ok(proof) if proof.fits_display_metadata() => Some(proof),
            _ => return None,
        },
        Some(_) => return None,
        None => None,
    };
    match call.name.as_str() {
        "read_file" => {
            let Ok(args) = builtin_args::<ReadFileArgs>(call) else {
                return None;
            };
            let key = scope.key(&args.target_file);
            let Some((display, range)) = read_display(result, &args, scope) else {
                return None;
            };
            let full = display.total_lines == 0 || range == Some(1..=display.total_lines);
            let mut terminated = display.content.clone();
            if display.total_lines > 0 {
                terminated.push('\n');
            }
            match proof {
                Some(
                    ref p @ FileReadEvidence::Read {
                        key: ref k,
                        digest,
                        total_lines,
                        covered_range: ref covered,
                        truncated_for_context: false,
                    },
                ) if *k == key && covered == &range && total_lines == display.total_lines => {
                    let full_body = full
                        .then(|| {
                            [&display.content, &terminated].into_iter().find(|body| {
                                body.lines().count() == total_lines
                                    && file_read_digest(body) == digest
                            })
                        })
                        .flatten();
                    if full && full_body.is_none() {
                        return None;
                    }
                    for lane in lanes {
                        if !full && mode == FileReadReplayMode::Cold {
                            if lane.state.get(&key).is_some_and(|e| e.digest != digest) {
                                lane.remove(&key);
                            }
                        } else {
                            lane.state.apply(p);
                            if let Some(body) = full_body {
                                lane.remember_full(&key, body);
                            } else {
                                lane.bodies.remove(&key);
                            }
                        }
                    }
                }
                None if full => {
                    for (lane, text) in lanes.iter_mut().zip([display.content, terminated]) {
                        if text.lines().count() == display.total_lines {
                            lane.remember_full(&key, &text);
                        } else {
                            lane.remove(&key);
                        }
                    }
                }
                None => {
                    for lane in lanes {
                        lane.remove(&key);
                    }
                }
                _ => {}
            }
            Some(key)
        }
        "write_file" => {
            let Ok(args) = builtin_args::<WriteFileArgs>(call) else {
                return None;
            };
            let key = scope.key(&args.path);
            if let Some(p) = proof {
                if !matches!(p,FileReadEvidence::Write{key:ref k,digest,total_lines} if *k == key && digest == file_read_digest(&args.content) && total_lines == args.content.lines().count())
                {
                    return None;
                }
            }
            for lane in lanes {
                lane.remember_full(&key, &args.content);
            }
            Some(key)
        }
        "search_replace" => {
            let Ok(args) = builtin_args::<SearchReplaceArgs>(call) else {
                return None;
            };
            if args.old_string.is_empty() {
                return None;
            }
            let key = scope.key(&args.file_path);
            for lane in lanes {
                let predecessor = lane.state.get(&key);
                let body = lane.bodies.remove(&key).filter(|s| {
                    predecessor
                        .as_ref()
                        .is_some_and(|p| p.full_read && p.digest == file_read_digest(s))
                });
                let after = body.and_then(|s| args.apply_exact(&s).ok());
                match proof {
                    Some(
                        ref p @ FileReadEvidence::Replace {
                            key: ref k,
                            before_digest,
                            after_digest,
                            total_lines,
                            retain_partial_ranges,
                        },
                    ) if *k == key => {
                        if retain_partial_ranges
                            && (args.old_string.contains('\n') || args.new_string.contains('\n'))
                        {
                            lane.remove(&key);
                            continue;
                        }
                        if mode != FileReadReplayMode::Compact
                            && predecessor
                                .as_ref()
                                .is_none_or(|e| e.digest != before_digest)
                        {
                            lane.remove(&key);
                            continue;
                        }
                        lane.state.apply(p);
                        if let Some(s) = after.filter(|s| {
                            predecessor
                                .as_ref()
                                .is_some_and(|entry| entry.digest == before_digest)
                                && file_read_digest(s) == after_digest
                                && s.lines().count() == total_lines
                        }) {
                            lane.remember_full(&key, &s);
                        }
                    }
                    None => {
                        if let Some(s) = after {
                            lane.remember_full(&key, &s);
                        } else {
                            lane.remove(&key);
                        }
                    }
                    _ => {}
                }
            }
            Some(key)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;

fn scope(ctx: &TurnCtx) -> ReplayScope<'_> {
    ReplayScope {
        cwd: &ctx.cwd,
        workspace: ctx.workspace.as_ref(),
        path_mode: FileReadPathMode::for_workspace(
            ctx.workspace.as_ref(),
            ctx.bridge.files().as_deref(),
        ),
    }
}

pub(crate) async fn ensure_file_reads_restored(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> Result<(), TurnOutcome> {
    let mut ready = tokio::select! {
        biased;
        _ = cancel.cancelled()=> return Err(TurnOutcome::Cancelled),
        guard = ctx.bridge.file_read_initialization().lock()=>guard,
    };
    if *ready == FileReadInitialization::UnconfirmedRewind {
        return Err(TurnOutcome::Error {
            message: "file read history awaits rewind recovery".into(),
        });
    }
    if *ready == FileReadInitialization::Pending {
        let (bundle, _) = tokio::select! {
            biased;
            _ = cancel.cancelled()=> return Err(TurnOutcome::Cancelled),
            result = ctx.chat.working_replay_bundle(true) => result.map_err(|err| super::turn::persistence_outcome(&ctx.events,err))?,
        };
        let restored = rebuild_file_reads_from_history(
            ctx,
            &bundle,
            &BTreeSet::new(),
            FileReadReplayMode::Cold,
            cancel,
        )
        .await?;
        ctx.bridge.file_reads().replace(restored);
        *ready = FileReadInitialization::Ready;
    }
    Ok(())
}

async fn rebuild_file_reads_from_history(
    ctx: &TurnCtx,
    bundle: &ReplayHistoryBundle,
    excluded: &BTreeSet<u64>,
    mode: FileReadReplayMode,
    cancel: &CancellationToken,
) -> Result<FileReadSnapshot, TurnOutcome> {
    let candidates = replay_file_reads(
        bundle,
        &scope(ctx),
        mode,
        &retained_rows(&bundle.items, excluded),
    );
    let keys: HashSet<_> = candidates
        .0
        .iter()
        .flat_map(|map| {
            map.iter()
                .filter(|(_, e)| mode != FileReadReplayMode::Cold || e.full_read)
                .map(|(k, _)| k)
        })
        .collect();
    let reads = BatchFileReads::new(ctx, FileReadState::default());
    let mut restored = FileReadSnapshot::new();
    for key in keys {
        if cancel.is_cancelled() {
            return Err(TurnOutcome::Cancelled);
        }
        let policy = operation_policy(ctx, false);
        let tc = guarded_context(
            ctx,
            &policy,
            cancel,
            None,
            tools::ReadGuardPhase::Preview,
            false,
            &reads,
        );
        match tc.read_text_snapshot(key.path()).await {
            Ok(tools::TextSnapshot::Present { text, .. }) => {
                if let Some(entry) = candidates
                    .matching(key, file_read_digest(&text), text.lines().count())
                    .filter(|e| mode != FileReadReplayMode::Cold || e.full_read)
                {
                    restored.insert(key.clone(), entry);
                }
            }
            Ok(tools::TextSnapshot::Missing) => {}
            Err(err) if err.kind() == tools::BackendErrorKind::Cancelled => {
                return Err(TurnOutcome::Cancelled)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    tools::BackendErrorKind::Denied
                        | tools::BackendErrorKind::NotFound
                        | tools::BackendErrorKind::Unsupported
                ) => {}
            Err(err) => {
                return Err(TurnOutcome::Error {
                    message: format!("failed to restore file reads: {}", err.user_message()),
                })
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    Ok(restored)
}

pub(crate) async fn compact_file_reads(
    ctx: &TurnCtx,
    committed: &chat::CommittedCompaction,
    ready: &mut FileReadInitialization,
    cancel: &CancellationToken,
) -> chat::ChatResult<()> {
    let bundle = match committed.items.replay_bundle(committed.is_v4) {
        Ok(bundle) => bundle,
        Err(err) => {
            ctx.bridge.file_reads().replace(Default::default());
            *ready = FileReadInitialization::Pending;
            return Err(err);
        }
    };
    if *ready == FileReadInitialization::UnconfirmedRewind {
        return Ok(());
    }
    let entries = if *ready == FileReadInitialization::Ready {
        replay_file_reads(
            &bundle,
            &scope(ctx),
            FileReadReplayMode::Compact,
            &retained_rows(&bundle.items, &committed.excluded_prompt_indexes),
        )
        .intersect(&ctx.bridge.file_reads().snapshot())
    } else {
        match rebuild_file_reads_from_history(
            ctx,
            &bundle,
            &committed.excluded_prompt_indexes,
            FileReadReplayMode::Cold,
            cancel,
        )
        .await
        {
            Ok(entries) => entries,
            Err(_) => {
                ctx.bridge.file_reads().replace(Default::default());
                return Ok(());
            }
        }
    };
    ctx.bridge.file_reads().replace(entries);
    *ready = FileReadInitialization::Ready;
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct ForkReadHistory {
    bundle: ReplayHistoryBundle,
    excluded: BTreeSet<u64>,
    committed: FileReadSnapshot,
    cwd: std::path::PathBuf,
    workspace: Option<WorkspaceIdentity>,
    path_mode: FileReadPathMode,
}

impl ForkReadHistory {
    pub(crate) fn new(ctx: &TurnCtx, bundle: ReplayHistoryBundle, excluded: BTreeSet<u64>) -> Self {
        Self {
            bundle,
            excluded,
            committed: ctx.bridge.file_reads().snapshot(),
            cwd: ctx.cwd.clone(),
            workspace: ctx.workspace.clone(),
            path_mode: scope(ctx).path_mode,
        }
    }

    pub(crate) fn inherited(
        self,
        copied: &[(usize, usize)],
        child: &[ConversationItem],
        mid_turn: bool,
    ) -> FileReadSnapshot {
        if copied.is_empty() || self.committed.is_empty() {
            return Default::default();
        }
        let scope = ReplayScope {
            cwd: &self.cwd,
            workspace: self.workspace.as_ref(),
            path_mode: self.path_mode,
        };
        let visible = retained_rows(&self.bundle.items, &self.excluded);
        let mut retained = vec![false; visible.len()];
        for &(parent, index) in copied {
            // The fork filter edits user prompt indexes. File proof can originate
            // only at unchanged assistant/result rows, before image relocation.
            if visible[parent] && child.get(index) == self.bundle.items.get(parent) {
                retained[parent] = true;
            }
        }
        let replay = replay_file_reads(&self.bundle, &scope, FileReadReplayMode::Fork, &retained);
        let mut inherited = replay.intersect(&self.committed);
        if mid_turn {
            for key in open_edit_keys(&self.bundle, &scope) {
                inherited.remove(&key);
            }
        }
        inherited
    }
}

fn open_edit_keys(bundle: &ReplayHistoryBundle, scope: &ReplayScope<'_>) -> Vec<FileReadKey> {
    let closed: HashSet<_> = observed_calls(bundle)
        .into_iter()
        .map(|(row, slot, _)| (row, slot))
        .collect();
    let mut targets = Vec::new();
    let mut in_assistant_group = false;
    for (row, item) in bundle.items.iter().enumerate().rev() {
        match item {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => break,
            ConversationItem::ToolResult(_) if in_assistant_group => break,
            ConversationItem::Assistant(a) => {
                in_assistant_group = true;
                for (slot, call) in a.tool_calls.iter().enumerate() {
                    if closed.contains(&(row, slot)) {
                        continue;
                    }
                    let path = match call.name.as_str() {
                        "search_replace" => builtin_args::<SearchReplaceArgs>(call)
                            .ok()
                            .map(|a| a.file_path),
                        "write_file" => builtin_args::<WriteFileArgs>(call).ok().map(|a| a.path),
                        _ => None,
                    };
                    if let Some(path) = path {
                        targets.push(scope.key(&path));
                    }
                }
            }
            _ => {}
        }
    }
    targets
}

pub(crate) async fn rewound_file_reads(ctx: &TurnCtx) -> Result<FileReadSnapshot, TurnOutcome> {
    let (bundle, _) = ctx
        .chat
        .working_replay_bundle(true)
        .await
        .map_err(|err| super::turn::persistence_outcome(&ctx.events, err))?;
    rebuild_file_reads_from_history(
        ctx,
        &bundle,
        &BTreeSet::new(),
        FileReadReplayMode::Rewind,
        &CancellationToken::new(),
    )
    .await
}
