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

fn can_add_fork_digest(caps: &[[u8; 32]], digest: &[u8; 32]) -> bool {
    caps.len() < MAX_FORK_DIGESTS || caps.first() == Some(digest)
}

fn can_copy_fork_digests(display: Option<&serde_json::Value>, digest: &[u8; 32]) -> bool {
    display
        .and_then(|d| d.get(FORK_DIGESTS))
        .is_none_or(|value| {
            fork_digests(value).is_some_and(|caps| can_add_fork_digest(&caps, digest))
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
    Fork(&'a FileReadSnapshot),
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
    fn invalidate(&mut self, key: &FileReadKey) {
        self.state.invalidate(key);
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
    // Compaction can withdraw coverage but must never erase the version
    // against which the next exact edit is checked.
    fn compact(&self, mut current: FileReadSnapshot) -> FileReadSnapshot {
        for (key, entry) in current.iter_mut() {
            if let Some(replayed) = self.matching(key, entry.digest, entry.total_lines) {
                entry.intersect_coverage(&replayed);
            } else {
                entry.clear_coverage();
            }
        }
        self.inherit_invalidations(&mut current);
        current
    }

    fn inherit_invalidations(&self, into: &mut FileReadSnapshot) {
        for lane in &self.0 {
            into.inherit_invalidations(lane);
        }
    }

    fn intersect(&self, current: &FileReadSnapshot) -> FileReadSnapshot {
        let mut result = current
            .iter()
            .filter_map(|(key, entry)| {
                let mut replayed = self.matching(key, entry.digest, entry.total_lines)?;
                replayed.intersect_coverage(entry);
                Some((key.clone(), replayed))
            })
            .collect();
        self.inherit_invalidations(&mut result);
        result
    }

    // Neither a legacy newline ambiguity nor a rejected lane is a unique
    // historical version. Never promote the current disk text to a baseline.
    fn unambiguous_version(&self, key: &FileReadKey) -> Option<tools::FileReadEntry> {
        let first = self.0[0].get(key)?;
        let second = self.0[1].get(key)?;
        (first.digest == second.digest && first.total_lines == second.total_lines)
            .then(|| first.version_only())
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

// A result can be persisted before the next sampling request. Confirmed
// mutations already count, but an unseen read cannot grant any coverage.
fn excluded_file_observation(
    bundle: &ReplayHistoryBundle,
    row: usize,
    result: &ToolResultItem,
) -> bool {
    result.display.as_ref().is_some_and(|display| {
        display.get("file_read_excluded").and_then(|v| v.as_bool()) == Some(true)
            || (bundle.items.is_unsubmitted_tool_result(row)
                && display["file_read_evidence"]["kind"] == "read")
    })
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
    let mut inherited = FileReadSnapshot::new();
    for (item, keep) in bundle.items.iter().zip(retained) {
        if let ConversationItem::SystemReminder(r) = item {
            if *keep && !r.fork_file_invalidations.is_empty() {
                inherited.restore_invalidations(&r.fork_file_invalidations);
            }
        }
    }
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
        let call = &a.tool_calls[slot];
        if excluded_file_observation(bundle, result_row, result) {
            continue;
        }
        let mut limited_key = None;
        let limits = result.display.as_ref().and_then(|d| d.get(FORK_DIGESTS));
        if limits.is_some() || !fork_limits.is_empty() {
            if let Some(key) = observed_call_key(scope, call, result) {
                let next: Vec<[u8; 32]> = match limits {
                    // Process an unrepresentable boundary at its own slot.
                    // Dropping the row silently would leave an older proof in
                    // force or make a known file look like a first edit.
                    Some(value) => match fork_digests(value).filter(|caps| match mode {
                        FileReadReplayMode::Fork(parent) => parent
                            .get(&key)
                            .is_none_or(|entry| can_add_fork_digest(caps, &entry.digest)),
                        _ => true,
                    }) {
                        Some(limits) => limits,
                        None => {
                            for lane in &mut lanes {
                                lane.invalidate(&key);
                            }
                            fork_limits.remove(&key);
                            last_used.remove(&key);
                            continue;
                        }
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
                    lane.invalidate(&oldest);
                }
            }
        } else if let Some(metadata) = result
            .display
            .as_ref()
            .and_then(|d| d.get("file_read_evidence"))
        {
            // A successful observation may have been clipped by compaction.
            // Once its body or key fails validation it can neither authorize
            // an overwrite nor make a known file look like a first edit.
            let key = observed_call_key(scope, call, result).or_else(|| {
                // A clipped argument can still have a key in builtin metadata.
                if result.display.as_ref().is_some_and(|d| d["type"] == "mcp")
                    || tools::parse_executed_tool_metadata(result.display.as_ref())
                        .is_some_and(|meta| meta.origin != tools::ExecutedToolOrigin::Builtin)
                {
                    return None;
                }
                let evidence = FileReadEvidence::deserialize(metadata).ok()?;
                if !evidence.fits_display_metadata() {
                    return None;
                }
                let path = evidence.key().path().to_str()?;
                let key = scope.key_for_home(path, None)?;
                (key == *evidence.key()).then_some(key)
            });
            if let Some(key) = key {
                for lane in &mut lanes {
                    lane.invalidate(&key);
                }
                last_used.remove(&key);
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
        snapshot.inherit_invalidations(&inherited);
        for (key, limits) in &fork_limits {
            if snapshot
                .get(key)
                .is_some_and(|entry| limits.iter().any(|d| *d != entry.digest))
            {
                snapshot.invalidate(key);
            }
        }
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
            lane.invalidate(key);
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
    if args.byte_offset.is_some() {
        return (has_proof
            && !truncated_for_context
            && !display.truncated
            && display.start_line == 0
            && display.content.len() <= tools::MAX_DISPLAY_BYTES
            && result.content.len() <= tools::MAX_DISPLAY_BYTES)
            .then_some((display, None));
    }
    if args.byte_limit.is_some() {
        return None;
    }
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
            if proof_key.is_some_and(|prior| prior != &key) {
                return None;
            }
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
            if let Some(p) = &proof {
                if !p.matches_read_content(&result.content) {
                    return None;
                }
            }
            if args.byte_offset.is_some() {
                let p = proof.as_ref()?;
                let FileReadEvidence::Read {
                    total_lines,
                    raw_len: Some(len),
                    ..
                } = p
                else {
                    return None;
                };
                if p.key() != &key
                    || *total_lines != display.total_lines
                    || !args.matches_byte_page(p, &display.content, &result.content)
                {
                    return None;
                }
                for lane in lanes {
                    if display.content.len() == *len {
                        lane.remember_full(&key, &display.content);
                    } else {
                        lane.bodies.remove(&key);
                        lane.state.apply(p);
                    }
                }
                return Some(key);
            }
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
                        ..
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
                        lane.state.apply(p);
                        if let Some(body) = full_body {
                            lane.remember_full(&key, body);
                        } else {
                            lane.bodies.remove(&key);
                        }
                    }
                }
                None if full => {
                    for (lane, text) in lanes.iter_mut().zip([display.content, terminated]) {
                        if text.lines().count() == display.total_lines {
                            lane.remember_full(&key, &text);
                        } else {
                            lane.invalidate(&key);
                        }
                    }
                }
                None => {
                    for lane in lanes {
                        lane.invalidate(&key);
                    }
                }
                _ => return None,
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
            if proof_key.is_some_and(|prior| prior != &key) {
                return None;
            }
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
                            lane.invalidate(&key);
                            continue;
                        }
                        // A first edit establishes a version without any coverage.
                        // Forks intersect this version with the committed parent.
                        if let FileReadReplayMode::AfterExclusion(prior) = mode {
                            let retained_version = prior.get(&key).is_some_and(|entry| {
                                entry.digest == after_digest && entry.total_lines == total_lines
                            });
                            if !retained_version
                                && predecessor
                                    .as_ref()
                                    .is_none_or(|e| e.digest != before_digest)
                            {
                                lane.invalidate(&key);
                                continue;
                            }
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
                            lane.invalidate(&key);
                        }
                    }
                    _ => return None,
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
        let (bundle, excluded) = tokio::select! {
            biased;
            _ = cancel.cancelled()=> return Err(TurnOutcome::Cancelled),
            result = ctx.chat.working_replay_bundle(true) => result.map_err(|err| super::turn::persistence_outcome(&ctx.events,err))?,
        };
        let restored = rebuild_file_reads_from_history(
            ctx,
            &bundle,
            &excluded,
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
    // The rewind archive includes rows removed by compaction. It
    // can supply a version for a missing key, never model-visible coverage.
    let history = tokio::select! {
        biased;
        _ = cancel.cancelled()=>return Err(TurnOutcome::Cancelled),
        result=ctx.chat.archived_replay_bundle()=>result.map_err(|err|super::turn::persistence_outcome(&ctx.events,err))?,
    };
    let archived = history.as_ref().map(|history| {
        replay_file_reads(
            history,
            &scope(ctx),
            mode,
            &retained_rows(&history.items, excluded),
        )
    });
    drop(history);
    let mut restored = FileReadSnapshot::new();
    let mut keys = HashSet::new();
    for map in candidates
        .0
        .iter()
        .chain(archived.iter().flat_map(|a| a.0.iter()))
    {
        restored.inherit_invalidations(map);
        keys.extend(map.keys());
    }
    let reads = BatchFileReads::new(ctx, FileReadState::default());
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
                let digest = file_read_digest(&text);
                let lines = text.lines().count();
                let visible = candidates.matching(key, digest, lines);
                let known = candidates
                    .0
                    .iter()
                    .any(|map| map.contains_key(key) || map.is_invalidated(key));
                if let Some(entry) = visible {
                    restored.insert(key.clone(), entry);
                } else if let Some(mut version) = archived
                    .as_ref()
                    .filter(|_| !known)
                    .and_then(|c| c.matching(key, digest, lines))
                {
                    version.clear_coverage();
                    restored.insert(key.clone(), version);
                } else if let Some(mut prior) = (if known {
                    Some(&candidates)
                } else {
                    archived.as_ref()
                })
                .and_then(|source| source.unambiguous_version(key))
                {
                    prior.mark_stale();
                    restored.insert(key.clone(), prior);
                } else {
                    restored.invalidate(key);
                }
            }
            Ok(tools::TextSnapshot::Missing) => restored.invalidate(key),
            Err(err) if err.kind() == tools::BackendErrorKind::Cancelled => {
                return Err(TurnOutcome::Cancelled)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    tools::BackendErrorKind::Denied
                        | tools::BackendErrorKind::NotFound
                        | tools::BackendErrorKind::Unsupported
                ) =>
            {
                restored.invalidate(key)
            }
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
    let mut surviving = candidates.intersect(&current);
    surviving.inherit_invalidations(prior);
    for (key, entry) in prior.iter() {
        if !surviving.contains_key(key) {
            let mut version = entry.clone();
            version.clear_coverage();
            surviving.insert(key.clone(), version);
        }
    }
    ctx.bridge.file_reads().replace(surviving);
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
        .compact(ctx.bridge.file_reads().snapshot())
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
        let replay = replay_file_reads(
            &self.bundle,
            &scope,
            FileReadReplayMode::Fork(&self.committed),
            &retained,
        );
        let mut inherited = replay.intersect(&self.committed);
        inherited.inherit_invalidations(&self.committed);
        // A copied observation that disagrees with the parent cannot provide
        // a baseline, but it still rules out a first edit.
        for lane in &replay.0 {
            for key in lane.keys() {
                if !inherited.contains_key(key) {
                    inherited.invalidate(key);
                }
            }
        }
        let mut restart = FileReadSnapshot::new();
        // A compacted parent can still know a version even when its
        // supporting result no longer occurs in the working tail.
        for (key, entry) in self.committed.iter() {
            if !inherited.contains_key(key)
                && !entry.full_read
                && entry.covered_lines.is_empty()
                && !inherited.is_invalidated(key)
            {
                inherited.insert(key.clone(), entry.version_only());
                // This version has no supporting row in the child JSONL.
                // On reload require a read instead of assuming NeverRead.
                restart.invalidate(key);
            }
        }
        if mid_turn {
            for key in open_edit_keys(&self.bundle, &scope) {
                inherited.invalidate(&key);
            }
        }
        if let Some(ConversationItem::SystemReminder(boundary)) = child.last_mut() {
            if boundary.content.starts_with("<fork_context") {
                restart.inherit_invalidations(&inherited);
                boundary.fork_file_invalidations = restart.invalidation_words();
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
        for (row, slot, result_row) in observed_calls(&self.bundle) {
            let (Some(&assistant_idx), Some(&result_idx)) = (rows.get(&row), rows.get(&result_row))
            else {
                continue;
            };
            if !self.bundle.is_v4 {
                identities
                    .legacy_observed
                    .push((assistant_idx, slot, result_idx));
            }
            let ConversationItem::Assistant(a) = &self.bundle.items[row] else {
                continue;
            };
            let ConversationItem::ToolResult(result) = &self.bundle.items[result_row] else {
                continue;
            };
            let Some(key) = observed_call_key(&scope, &a.tool_calls[slot], result) else {
                continue;
            };
            if retained[row]
                && retained[result_row]
                && !excluded_file_observation(&self.bundle, result_row, result)
            {
                if let Some(entry) = inherited.get(&key) {
                    allowed.insert(result_idx, entry.digest);
                }
            } else if let ConversationItem::ToolResult(copied) = &mut child[result_idx] {
                // Do not let an excluded observation invalidate a valid
                // predecessor when the child is reopened.
                let display = copied.display.get_or_insert_with(|| serde_json::json!({}));
                if let Some(fields) = display.as_object_mut() {
                    fields.insert("file_read_excluded".into(), true.into());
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
    rebuild_file_reads_from_history(ctx, &bundle, &excluded, FileReadReplayMode::Rewind, cancel)
        .await
}
