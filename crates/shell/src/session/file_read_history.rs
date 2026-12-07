//! Rebuild file-read evidence from retained, observed tool invocations.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use chat::ReplayHistoryBundle;
use protocol::{ConversationItem, InvocationOutcome, ToolCall, ToolResultItem};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use tools::implementations::{
    edit_file::EditFileArgs, read_file::ReadFileArgs, write_file::WriteFileArgs,
};
use tools::{
    admissible_track_key, file_read_digest, FileReadEvidence, FileReadKey, FileReadPathMode,
    FileReadSnapshot, FileReadState, ToolDisplayData, WorkspaceIdentity,
};

use super::tool_calls::{guarded_context, operation_policy, BatchFileReads};
use super::{TurnCtx, TurnOutcome};
use tools::FileReadInitialization;

const FORK_DIGESTS: &str = "fork_file_read_digests";
// A serialized SHA-256 array is at most 129 bytes. The ancestry field stays
// below 4.2 KiB even when every digest needs all three decimal digits per byte.
const MAX_FORK_DIGESTS: usize = 32;

fn fork_digests(value: &serde_json::Value) -> Option<Vec<[u8; 32]>> {
    let depth = value.as_array()?.len();
    if !(1..=MAX_FORK_DIGESTS).contains(&depth) {
        return None;
    }
    // Deserialize from the borrowed tree; malformed/nested input is never cloned.
    Vec::<[u8; 32]>::deserialize(value).ok()
}

fn can_copy_fork_digests(display: Option<&serde_json::Value>, digest: &[u8; 32]) -> bool {
    display
        .and_then(|d| d.get(FORK_DIGESTS))
        .is_none_or(|value| {
            fork_digests(value)
                .is_some_and(|caps| caps.len() < MAX_FORK_DIGESTS || caps.first() == Some(digest))
        })
}

/// (assistant row, raw call slot, observed result row).
fn observed_calls(bundle: &ReplayHistoryBundle) -> Vec<(usize, usize, usize)> {
    bundle.observed_calls()
}

pub(crate) fn sync_reviewed_from_bundle(
    reviewed: &tools::ReviewedDeclarations,
    bundle: &ReplayHistoryBundle,
    excluded: &BTreeSet<u64>,
) {
    let retained = retained_rows(&bundle.items, excluded);
    let results: Vec<&ToolResultItem> = bundle
        .observed_calls()
        .into_iter()
        .filter_map(|(row, slot, result_row)| {
            if !retained.get(row).copied().unwrap_or(false)
                || !retained.get(result_row).copied().unwrap_or(false)
            {
                return None;
            }
            let ConversationItem::Assistant(a) = &bundle.items[row] else {
                return None;
            };
            let ConversationItem::ToolResult(result) = &bundle.items[result_row] else {
                return None;
            };
            (a.tool_calls
                .get(slot)
                .is_some_and(|c| c.name == "tool_search"))
            .then_some(result)
        })
        .collect();
    reviewed.sync_from_tool_search_results(results);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileReadReplayMode<'a> {
    AfterExclusion(&'a FileReadSnapshot),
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
    session_home: Option<std::path::PathBuf>,
    workspace: Option<&'a WorkspaceIdentity>,
    path_mode: FileReadPathMode,
    native_fallback: bool,
}

impl ReplayScope<'_> {
    #[cfg(test)]
    fn key(&self, path: &str) -> Option<FileReadKey> {
        self.key_for_home(path, self.session_home.as_deref())
    }

    fn key_for_home(&self, raw: &str, home: Option<&Path>) -> Option<FileReadKey> {
        let resolved = tools::resolve_session_path(self.cwd, home, raw);
        admissible_track_key(
            self.cwd,
            self.workspace,
            self.path_mode,
            &resolved,
            self.native_fallback,
        )
    }

    fn resolve_call_key(
        &self,
        raw: &str,
        proof_key: Option<&FileReadKey>,
    ) -> Option<(FileReadKey, Option<&Path>)> {
        let key_without_home = self.key_for_home(raw, None);
        let home = self.session_home.as_deref();
        match proof_key {
            Some(pk) => {
                if let Some(h) = home {
                    if let Some(with_home) = self.key_for_home(raw, Some(h)) {
                        if &with_home == pk {
                            return Some((with_home, Some(h)));
                        }
                    }
                }
                key_without_home.map(|k| (k, None))
            }
            None => key_without_home.map(|k| (k, None)),
        }
    }

    fn open_edit_candidates(&self, raw: &str) -> Vec<FileReadKey> {
        let mut keys = Vec::new();
        if let Some(k) = self.key_for_home(raw, None) {
            keys.push(k);
        }
        if let Some(h) = self.session_home.as_deref() {
            if let Some(k) = self.key_for_home(raw, Some(h)) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        keys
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
    mode: FileReadReplayMode<'_>,
    retained: &[bool],
) -> ReplayCandidates {
    let observed = observed_calls(bundle);
    let needs_bodies = observed.iter().any(|&(row, slot, result_row)| {
        retained[row]
            && retained[result_row]
            && matches!(
                (&bundle.items[row], &bundle.items[result_row]),
                (ConversationItem::Assistant(a), ConversationItem::ToolResult(r))
                    if matches!(effective_observed_file_tool_call(&a.tool_calls[slot], r), Some(("edit_file", _)))
                        && r.display.as_ref().and_then(|d| d.get("file_read_evidence")).is_none()
            )
    });
    let mut lanes = std::array::from_fn(|_| ReplayLane {
        needs_bodies,
        ..Default::default()
    });
    let mut last_used = HashMap::new();
    let mut fork_limits = HashMap::<FileReadKey, Vec<[u8; 32]>>::new();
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
        if result
            .display
            .as_ref()
            .and_then(|d| d.get("file_read_evidence"))
            .is_some_and(serde_json::Value::is_null)
        {
            continue;
        }
        let call = &a.tool_calls[slot];
        let mut limited_key = None;
        let limits = result.display.as_ref().and_then(|d| d.get(FORK_DIGESTS));
        if limits.is_some() || !fork_limits.is_empty() {
            if let Some(key) = observed_call_key(scope, call, result) {
                let next: Vec<[u8; 32]> = match limits {
                    Some(value) => match fork_digests(value) {
                        Some(limits) => limits,
                        None => continue,
                    },
                    None => Vec::new(),
                };
                if let Some(previous) = fork_limits.remove(&key) {
                    let common = previous
                        .iter()
                        .zip(&next)
                        .take_while(|(a, b)| a == b)
                        .count();
                    enforce_fork_limits(&mut lanes, &key, &previous[common..]);
                }
                if !next.is_empty() {
                    limited_key = Some(key.clone());
                    fork_limits.insert(key, next);
                }
            }
        }
        if let Some(key) = apply_call(&mut lanes, scope, mode, call, result) {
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
                fork_limits.remove(&oldest);
                for lane in &mut lanes {
                    lane.remove(&oldest);
                }
            }
        }
        if let Some(key) = limited_key {
            if lanes.iter().all(|lane| lane.state.get(&key).is_none()) {
                fork_limits.remove(&key);
            }
        }
    }
    ReplayCandidates(lanes.map(|lane| {
        let mut snapshot = lane.state.snapshot();
        snapshot.retain(|key, entry| {
            fork_limits
                .get(key)
                .is_none_or(|limits| limits.iter().all(|d| *d == entry.digest))
        });
        snapshot
    }))
}

// A retained prefix can reconstruct an older version used by a copied edit.
// It may leave the copied region only at the version authorized by that fork.
fn enforce_fork_limits(lanes: &mut [ReplayLane; 2], key: &FileReadKey, limits: &[[u8; 32]]) {
    for lane in lanes {
        if lane
            .state
            .get(key)
            .is_some_and(|e| limits.iter().any(|d| *d != e.digest))
        {
            lane.remove(key);
        }
    }
}

fn read_display(
    result: &ToolResultItem,
    args: &ReadFileArgs,
    scope: &ReplayScope<'_>,
    effective_session_home: Option<&Path>,
    has_proof: bool,
    truncated_for_context: bool,
) -> Option<(tools::ReadDisplay, Option<std::ops::RangeInclusive<usize>>)> {
    let ToolDisplayData::Read(display) =
        ToolDisplayData::deserialize(result.display.as_ref()?).ok()?
    else {
        return None;
    };
    let resolved =
        tools::resolve_session_path(scope.cwd, effective_session_home, &args.target_file);
    let expected_modern = if matches!(scope.path_mode, FileReadPathMode::Logical) {
        tools::format_session_display_path_lexical(scope.cwd, effective_session_home, &resolved)
    } else {
        tools::format_session_display_path(scope.cwd, effective_session_home, &resolved)
    };
    let expected_legacy = tools::workspace_display_path(scope.cwd, &resolved.to_string_lossy());
    if !result.images.is_empty()
        || (display.path != expected_modern
            && !((has_proof || effective_session_home.is_none())
                && display.path == expected_legacy))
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
        return (!truncated_for_context
            && !display.truncated
            && total == 0
            && display.start_line == 0
            && display.content.is_empty()
            && result.content.is_empty())
        .then_some((display, None));
    }
    if display.start_line != start + 1 || display.content.len() > tools::MAX_DISPLAY_BYTES {
        return None;
    }
    let range = Some(start + 1..=end);
    if truncated_for_context {
        // The numbered output has a bounded head/tail marker after truncation.
        // Neither its partial text nor the display prefix can prove any range.
        let bytes = result.content.len();
        return (bytes > tools::MAX_DISPLAY_BYTES
            && bytes <= tools::MAX_DISPLAY_BYTES + 64
            && result.content.starts_with(&format!("{}|", start + 1)))
        .then_some((display, range));
    }
    if display.truncated || result.content.len() > tools::MAX_DISPLAY_BYTES {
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
    (lines.next().is_none() && raw.next().is_none()).then_some((display, range))
}

fn builtin_args<T: serde::de::DeserializeOwned>(call: &ToolCall) -> Result<T, serde_json::Error> {
    serde_json::from_str(&call.arguments).or_else(|err| {
        let repaired = protocol::repaired_tool_arguments(&call.arguments).ok_or(err)?;
        serde_json::from_str(&repaired)
    })
}

fn canonical_builtin_file_tool(name: &str, allow_ascii_case_fold: bool) -> Option<&'static str> {
    let trimmed = tools::strip_matching_quotes(name.trim()).trim();
    if allow_ascii_case_fold {
        if trimmed.eq_ignore_ascii_case("read_file") {
            return Some("read_file");
        }
        if trimmed.eq_ignore_ascii_case("write_file") {
            return Some("write_file");
        }
        if trimmed.eq_ignore_ascii_case("edit_file") {
            return Some("edit_file");
        }
        return None;
    }
    match trimmed {
        "read_file" => Some("read_file"),
        "write_file" => Some("write_file"),
        "edit_file" => Some("edit_file"),
        _ => None,
    }
}

fn effective_observed_file_tool_call(
    call: &ToolCall,
    result: &ToolResultItem,
) -> Option<(&'static str, serde_json::Value)> {
    if result
        .display
        .as_ref()
        .and_then(|d| d.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some("mcp")
    {
        return None;
    }
    if let Some(meta) = tools::parse_executed_tool_metadata(result.display.as_ref()) {
        if meta.origin != tools::ExecutedToolOrigin::Builtin {
            return None;
        }
        let canonical = canonical_builtin_file_tool(&meta.name, false)?;
        let args = if call.name == "tool_call" {
            let envelope: tools::ToolCallArgs = builtin_args(call).ok()?;
            serde_json::Value::Object(envelope.arguments)
        } else {
            builtin_args(call).ok()?
        };
        return Some((canonical, args));
    }
    effective_file_tool_call(call)
}

fn effective_file_tool_call(call: &ToolCall) -> Option<(&'static str, serde_json::Value)> {
    if call.name == "tool_call" {
        let envelope: tools::ToolCallArgs = builtin_args(call).ok()?;
        let name = canonical_builtin_file_tool(&envelope.name, true)?;
        return Some((name, serde_json::Value::Object(envelope.arguments)));
    }
    let name = canonical_builtin_file_tool(&call.name, false)?;
    let args = builtin_args(call).ok()?;
    Some((name, args))
}

fn apply_call(
    lanes: &mut [ReplayLane; 2],
    scope: &ReplayScope<'_>,
    mode: FileReadReplayMode<'_>,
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
    let (effective_name, raw_args) = effective_observed_file_tool_call(call, result)?;
    match effective_name {
        "read_file" => {
            let Ok(args) = serde_json::from_value::<ReadFileArgs>(raw_args) else {
                return None;
            };
            let proof_key = proof.as_ref().map(FileReadEvidence::key);
            let (key, effective_home) = scope.resolve_call_key(&args.target_file, proof_key)?;
            let truncated_for_context = matches!(
                proof,
                Some(FileReadEvidence::Read {
                    truncated_for_context: true,
                    ..
                })
            );
            let (display, range) = read_display(
                result,
                &args,
                scope,
                effective_home,
                proof.is_some(),
                truncated_for_context,
            )?;
            let full = !truncated_for_context
                && (display.total_lines == 0 || range == Some(1..=display.total_lines));
            let terminated = if full && display.total_lines > 0 {
                format!("{}\n", display.content)
            } else {
                String::new()
            };
            match proof {
                Some(
                    ref p @ FileReadEvidence::Read {
                        key: ref k,
                        digest,
                        total_lines,
                        covered_range: ref covered,
                        truncated_for_context,
                    },
                ) if *k == key && covered == &range && total_lines == display.total_lines => {
                    if truncated_for_context {
                        // Keep prior same-version coverage. A different version
                        // replaces the old baseline without adding any coverage.
                        for lane in lanes {
                            if lane.state.get(&key).is_none_or(|entry| {
                                entry.digest != digest || entry.total_lines != total_lines
                            }) {
                                lane.bodies.remove(&key);
                            }
                            lane.state.apply(p);
                        }
                        return Some(key);
                    }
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
                            if lane.state.get(&key).is_some_and(|entry| {
                                entry.digest != digest || entry.total_lines != total_lines
                            }) {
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
            let Ok(args) = serde_json::from_value::<WriteFileArgs>(raw_args) else {
                return None;
            };
            let proof_key = proof.as_ref().map(FileReadEvidence::key);
            let (key, _) = scope.resolve_call_key(&args.path, proof_key)?;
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
        "edit_file" => {
            let Ok(args) = serde_json::from_value::<EditFileArgs>(raw_args) else {
                return None;
            };
            if args.old_string.is_empty() {
                return None;
            }
            let proof_key = proof.as_ref().map(FileReadEvidence::key);
            let (key, _) = scope.resolve_call_key(&args.file_path, proof_key)?;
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
                        // A surviving compacted edit can retain its target version
                        // across a refusal if it was already authorized before this prompt.
                        let retained_version = match mode {
                            FileReadReplayMode::Compact => true,
                            FileReadReplayMode::AfterExclusion(prior) => {
                                prior.get(&key).is_some_and(|entry| {
                                    entry.digest == after_digest && entry.total_lines == total_lines
                                })
                            }
                            _ => false,
                        };
                        if !retained_version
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
        session_home: ctx.extensions.discovery_roots().home,
        native_fallback: ctx.bridge.files().is_none(),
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
    mode: FileReadReplayMode<'_>,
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

/// Refusal hides a whole prompt, including tool results already published by
/// earlier samples. Serialize the boundary change with their proof publication.
pub(crate) async fn exclude_file_read_turn(
    ctx: &TurnCtx,
    prompt_id: &str,
    prior: &FileReadSnapshot,
) -> chat::ChatResult<()> {
    let mut init = ctx.bridge.file_read_initialization().lock().await;
    let current = ctx.bridge.file_reads().snapshot();
    ctx.bridge.file_reads().replace(Default::default());
    *init = FileReadInitialization::Pending;
    ctx.chat.exclude_turn_from_model_context(prompt_id).await?;
    let (bundle, excluded) = ctx.chat.working_replay_bundle(true).await?;
    sync_reviewed_from_bundle(ctx.bridge.reviewed_declarations(), &bundle, &excluded);
    let candidates = replay_file_reads(
        &bundle,
        &scope(ctx),
        FileReadReplayMode::AfterExclusion(prior),
        &vec![true; bundle.items.len()],
    );
    ctx.bridge
        .file_reads()
        .replace(candidates.intersect(&current));
    *init = FileReadInitialization::Ready;
    Ok(())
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
    sync_reviewed_from_bundle(
        ctx.bridge.reviewed_declarations(),
        &bundle,
        &committed.excluded_prompt_indexes,
    );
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
    session_home: Option<std::path::PathBuf>,
    workspace: Option<WorkspaceIdentity>,
    path_mode: FileReadPathMode,
    native_fallback: bool,
}

impl ForkReadHistory {
    pub(crate) fn new(ctx: &TurnCtx, bundle: ReplayHistoryBundle, excluded: BTreeSet<u64>) -> Self {
        Self {
            bundle,
            excluded,
            committed: ctx.bridge.file_reads().snapshot(),
            cwd: ctx.cwd.clone(),
            session_home: ctx.extensions.discovery_roots().home,
            workspace: ctx.workspace.clone(),
            path_mode: scope(ctx).path_mode,
            native_fallback: ctx.bridge.files().is_none(),
        }
    }

    pub(crate) fn excluded_prompt_indexes(&self) -> &BTreeSet<u64> {
        &self.excluded
    }

    pub(crate) fn inherited(
        self,
        copied: &[(usize, usize)],
        child: &mut [ConversationItem],
        mid_turn: bool,
    ) -> (FileReadSnapshot, chat::ForkToolHistory) {
        if copied.is_empty() {
            return Default::default();
        }
        let scope = ReplayScope {
            cwd: &self.cwd,
            session_home: self.session_home.clone(),
            native_fallback: self.native_fallback,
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
        // If a new boundary cannot be encoded, remove this source before deriving
        // the child's live proof as well as before persisting its copied row.
        let observed = observed_calls(&self.bundle);
        for &(row, slot, index) in &observed {
            let ConversationItem::ToolResult(result) = &self.bundle.items[index] else {
                continue;
            };
            if result
                .display
                .as_ref()
                .and_then(|d| d.get(FORK_DIGESTS))
                .is_none()
            {
                continue;
            }
            let ConversationItem::Assistant(a) = &self.bundle.items[row] else {
                continue;
            };
            if let Some(entry) = observed_call_key(&scope, &a.tool_calls[slot], result)
                .and_then(|key| self.committed.get(&key))
            {
                retained[index] &= can_copy_fork_digests(result.display.as_ref(), &entry.digest);
            }
        }
        let replay = replay_file_reads(&self.bundle, &scope, FileReadReplayMode::Fork, &retained);
        let mut inherited = replay.intersect(&self.committed);
        if mid_turn {
            for key in open_edit_keys(&self.bundle, &scope) {
                inherited.remove(&key);
            }
        }
        let rows: HashMap<_, _> = copied.iter().copied().collect();
        let mut identities = chat::ForkToolHistory {
            is_v4: self.bundle.is_v4 || !inherited.is_empty(),
            ..Default::default()
        };
        for (row, batch) in self.bundle.tool_batches.iter() {
            if let Some(&index) = rows.get(row) {
                identities.tool_batches.push((index, batch.clone()));
            }
        }
        for (row, binding) in self.bundle.tool_result_bindings.iter() {
            if let Some(&index) = rows.get(row) {
                identities
                    .tool_result_bindings
                    .push((index, binding.clone()));
            }
        }
        let mut allowed = HashMap::new();
        for (row, slot, result_row) in observed {
            let (Some(&assistant_idx), Some(&result_idx)) = (rows.get(&row), rows.get(&result_row))
            else {
                continue;
            };
            if !self.bundle.is_v4 {
                identities
                    .legacy_observed
                    .push((assistant_idx, slot, result_idx));
            }
            if retained[row] && retained[result_row] {
                let ConversationItem::Assistant(a) = &self.bundle.items[row] else {
                    continue;
                };
                let ConversationItem::ToolResult(result_item) = &self.bundle.items[result_row]
                else {
                    continue;
                };
                if let Some(entry) = observed_call_key(&scope, &a.tool_calls[slot], result_item)
                    .and_then(|key| inherited.get(&key))
                {
                    allowed.insert(result_idx, entry.digest);
                }
            }
        }
        restrict_copied_file_reads(copied, child, &allowed);
        (inherited, identities)
    }
}

/// Copied model messages keep their presentation. Their local result metadata
/// additionally records the digest at the fork boundary, or disallows proof.
pub(crate) fn restrict_copied_file_reads(
    copied: &[(usize, usize)],
    child: &mut [ConversationItem],
    allowed: &HashMap<usize, [u8; 32]>,
) {
    let file_call_ids: HashSet<String> = child
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Assistant(a) => Some(&a.tool_calls),
            _ => None,
        })
        .flatten()
        .filter(|c| effective_file_tool_call(c).is_some())
        .map(|c| c.id.clone())
        .collect();
    for &(_, index) in copied {
        let ConversationItem::ToolResult(result) = &mut child[index] else {
            continue;
        };
        let is_non_builtin_result = result
            .display
            .as_ref()
            .and_then(|d| d.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("mcp")
            || tools::parse_executed_tool_metadata(result.display.as_ref())
                .is_some_and(|meta| meta.origin != tools::ExecutedToolOrigin::Builtin);
        if !file_call_ids.contains(&result.tool_call_id) || is_non_builtin_result {
            if let Some(fields) = result.display.as_mut().and_then(|d| d.as_object_mut()) {
                fields.remove(FORK_DIGESTS);
            }
            continue;
        }
        let digest = allowed
            .get(&index)
            .filter(|digest| can_copy_fork_digests(result.display.as_ref(), digest));
        let display = result.display.get_or_insert_with(|| serde_json::json!({}));
        if !display.is_object() {
            // Invalid presentation payloads have no typed rendering but still
            // need a restriction for legacy writes inferred from arguments.
            *display = serde_json::json!({});
        }
        let fields = display.as_object_mut().expect("object above");
        if let Some(digest) = digest {
            let caps = fields
                .entry(FORK_DIGESTS)
                .or_insert_with(|| serde_json::json!([]));
            if let Some(caps) = caps.as_array_mut() {
                let digest = serde_json::json!(digest);
                if caps.first() != Some(&digest) {
                    caps.insert(0, digest);
                }
            }
        } else {
            // An explicitly absent observation is never eligible for legacy inference.
            fields.remove(FORK_DIGESTS);
            fields.insert("file_read_evidence".into(), serde_json::Value::Null);
        }
    }
}

fn key_from_effective_call(
    scope: &ReplayScope<'_>,
    effective: Option<(&'static str, serde_json::Value)>,
    proof_key: Option<&FileReadKey>,
) -> Option<FileReadKey> {
    let (name, args) = effective?;
    let path = match name {
        "read_file" => {
            serde_json::from_value::<ReadFileArgs>(args)
                .ok()?
                .target_file
        }
        "write_file" => serde_json::from_value::<WriteFileArgs>(args).ok()?.path,
        "edit_file" => serde_json::from_value::<EditFileArgs>(args).ok()?.file_path,
        _ => return None,
    };
    scope.resolve_call_key(&path, proof_key).map(|(k, _)| k)
}

fn observed_call_key(
    scope: &ReplayScope<'_>,
    call: &ToolCall,
    result: &ToolResultItem,
) -> Option<FileReadKey> {
    let proof_key = result
        .display
        .as_ref()
        .and_then(|v| v.get("file_read_evidence"))
        .filter(|v| v["version"] == 1)
        .and_then(|v| FileReadEvidence::deserialize(v).ok())
        .filter(FileReadEvidence::fits_display_metadata)
        .map(|proof| proof.key().clone());
    key_from_effective_call(
        scope,
        effective_observed_file_tool_call(call, result),
        proof_key.as_ref(),
    )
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
                    let path = effective_file_tool_call(call).and_then(|(name, args)| match name {
                        "edit_file" => serde_json::from_value::<EditFileArgs>(args)
                            .ok()
                            .map(|a| a.file_path),
                        "write_file" => serde_json::from_value::<WriteFileArgs>(args)
                            .ok()
                            .map(|a| a.path),
                        _ => None,
                    });
                    if let Some(path) = path {
                        targets.extend(scope.open_edit_candidates(&path));
                    }
                }
            }
            _ => {}
        }
    }
    targets
}

pub(crate) async fn rewound_file_reads(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    synced_reviewed: &mut bool,
) -> Result<FileReadSnapshot, TurnOutcome> {
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    let (bundle, excluded) = ctx
        .chat
        .working_replay_bundle(true)
        .await
        .map_err(|err| super::turn::persistence_outcome(&ctx.events, err))?;
    sync_reviewed_from_bundle(ctx.bridge.reviewed_declarations(), &bundle, &excluded);
    *synced_reviewed = true;
    rebuild_file_reads_from_history(
        ctx,
        &bundle,
        &BTreeSet::new(),
        FileReadReplayMode::Rewind,
        cancel,
    )
    .await
}
