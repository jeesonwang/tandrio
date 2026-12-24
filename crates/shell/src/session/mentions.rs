use chat::AttachedFileRead;
use protocol::file_mention::{parse_line_suffix, scan_mentions, FileMention, MentionLines};
use protocol::ImageSpan;
use serde::Deserialize;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use tokio_util::sync::CancellationToken;

use tools::{
    read_mention_text, read_native_mention, resolve_path, FileReadEvidence, FileReadKey,
    FileReadState, MentionRead, MentionReadError, ReadGuardPhase, ReadPathGuard, SessionPolicy,
};

use super::events::{SessionEvent, SessionEventSender};

const MAX_AMBIGUITY_CANDIDATES_PER_MENTION: usize = 16;
const MAX_AMBIGUITY_DIRECTORY_ENTRIES: usize = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MentionInput {
    pub(crate) text: String,
    pub(crate) spans: Vec<Range<usize>>,
    pub(super) legacy: bool,
}

impl MentionInput {
    pub(super) fn from_fragment(text: &str, offset: usize, images: &[ImageSpan]) -> Self {
        let spans = images
            .iter()
            .filter(|image| image.end >= offset)
            .map(|image| image.start.saturating_sub(offset)..image.end - offset)
            .collect();
        Self {
            text: text.to_owned(),
            spans,
            legacy: false,
        }
    }

    fn next_mention<'a>(&self, line: &'a str) -> Option<FileMention<'a>> {
        if self.legacy {
            next_legacy_mention(line)
        } else {
            scan_mentions(line).next()
        }
    }

    fn segments(&self) -> impl Iterator<Item = &str> {
        std::iter::once(0)
            .chain(self.spans.iter().map(|span| span.end))
            .zip(
                self.spans
                    .iter()
                    .map(|span| span.start)
                    .chain(std::iter::once(self.text.len())),
            )
            .map(|(start, end)| &self.text[start..end])
    }

    fn lines(&self) -> impl Iterator<Item = &str> {
        self.segments()
            .flat_map(|segment| segment.split(['\r', '\n']))
            .map(str::trim_end)
    }
}

fn next_legacy_mention(line: &str) -> Option<FileMention<'_>> {
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        let start = line.len() - rest.len();
        let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (token, tail) = rest.split_at(len);
        rest = tail.trim_start();
        let Some(raw) = token.strip_prefix('@').filter(|raw| !raw.is_empty()) else {
            continue;
        };
        let (path, lines) = raw
            .rsplit_once(':')
            .filter(|(path, suffix)| {
                !path.is_empty()
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'-')
            })
            .and_then(|(path, suffix)| match parse_line_suffix(suffix) {
                Some(lines @ MentionLines::Inclusive { .. }) => Some((path, lines)),
                _ => None,
            })
            .unwrap_or((raw, MentionLines::Whole));
        return Some(FileMention {
            span: start..start + len,
            path: path.into(),
            quoted: false,
            lines,
        });
    }
    None
}

pub(super) fn skill_arguments<'a>(name: &str, original: &'a str) -> &'a str {
    let trimmed = original.trim_start();
    let Some(without_slash) = trimmed.strip_prefix('/') else {
        return original;
    };
    let (command, rest) = without_slash
        .split_once(char::is_whitespace)
        .unwrap_or((without_slash, ""));
    let (invoked_name, args) = if command == "skills" {
        let rest = rest.trim_start();
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    } else {
        (command, rest)
    };
    if skills::normalize_skill_name(invoked_name) == skills::normalize_skill_name(name) {
        args.trim_start()
    } else {
        original
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachSkip {
    Binary,
    TooLarge,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttachResult {
    pub blocks: Vec<String>,
    pub reads: Vec<AttachedFileRead>,
    pub skips: Vec<(String, AttachSkip)>,
}

pub fn emit_attach_skip_notices(events: &SessionEventSender, skips: &[(String, AttachSkip)]) {
    for (path, skip) in skips {
        let text = match skip {
            AttachSkip::Binary => format!("skipped binary: {path}"),
            AttachSkip::TooLarge => format!("skipped (too large): {path}"),
            AttachSkip::Denied => format!("skipped (denied): {path}"),
        };
        let _ = events.send(SessionEvent::Notice { text });
    }
}

pub(crate) async fn attach_for_turn(
    ctx: &super::TurnCtx,
    cancel: &CancellationToken,
    input: &MentionInput,
) -> AttachResult {
    if cancel.is_cancelled()
        || !input
            .segments()
            .any(|segment| input.next_mention(segment).is_some())
        || ctx
            .workspace
            .as_ref()
            .is_some_and(|ws| !matches!(ws.namespace(), "native" | "local"))
    {
        return AttachResult::default();
    }
    let policy = super::tool_calls::operation_policy(ctx, true);
    let reads = super::tool_calls::BatchFileReads::new(ctx, ctx.bridge.file_reads().clone());
    let tool_ctx = super::tool_calls::guarded_context(
        ctx,
        &policy,
        cancel,
        None,
        ReadGuardPhase::Preview,
        true,
        &reads,
    );
    if !super::tool_calls::logical_operation(ctx, true) {
        let input = input.clone();
        return tokio::task::spawn_blocking(move || {
            attach_native(&tool_ctx.cwd, &policy, &input, &tool_ctx)
        })
        .await
        .unwrap_or_default();
    }
    attach_logical(input, &tool_ctx).await
}

async fn attach_logical(input: &MentionInput, tool_ctx: &tools::ToolContext) -> AttachResult {
    let cancel = &tool_ctx.cancel;
    let mut result = AttachResult::default();
    let mut listing = AmbiguityListing::default();
    for mut remaining in input.lines() {
        while let Some(mention) = input.next_mention(remaining) {
            let line = remaining;
            remaining = &line[mention.span.end..];
            if cancel.is_cancelled() {
                return result;
            }
            let Some(path) = mention_path(&tool_ctx.cwd, &mention)
                .filter(|path| path.starts_with(&tool_ctx.cwd))
            else {
                continue;
            };
            let display = mention_display_path(&tool_ctx.cwd, &tool_ctx.cwd, &path);
            match tool_ctx.read_text_snapshot(&path).await {
                Ok(tools::TextSnapshot::Present { text, .. }) => {
                    let lookahead = BareLookahead::new(line, &mention, input.legacy);
                    let candidates = match lookahead.bounded_candidates() {
                        Some(candidates) => candidates,
                        None => {
                            let parent = lookahead.parent(&tool_ctx.cwd);
                            if !listing.matches(&parent) {
                                let names = tool_ctx.list_backend_dir(&parent).await.ok().and_then(
                                    |entries| {
                                        if entries.len() > MAX_AMBIGUITY_DIRECTORY_ENTRIES {
                                            return None;
                                        }
                                        Some(
                                            entries
                                                .into_iter()
                                                .filter_map(|entry| {
                                                    entry
                                                        .path
                                                        .file_name()?
                                                        .to_str()
                                                        .map(str::to_owned)
                                                })
                                                .collect(),
                                        )
                                    },
                                );
                                listing.replace(parent, names);
                            }
                            let Some(candidates) = listing
                                .names()
                                .and_then(|names| lookahead.listed_candidates(names))
                            else {
                                continue;
                            };
                            candidates
                        }
                    };
                    if let Some(ambiguity) = logical_ambiguity(&candidates, tool_ctx).await {
                        if let Ambiguity::Confirmed(end) = ambiguity {
                            remaining = &line[end..];
                        }
                        continue;
                    }
                    let read = read_mention_text(
                        text.as_bytes(),
                        text.len() as u64,
                        mention.lines,
                        cancel,
                    );
                    result.push(display, mention.lines, read, tool_ctx, &path);
                }
                Err(error) if error.kind() == tools::BackendErrorKind::Denied => {
                    result.skips.push((display, AttachSkip::Denied));
                }
                _ => {}
            }
        }
    }
    result
}

#[cfg(test)]
fn attach_mentions(cwd: &Path, policy: &SessionPolicy, text: &str) -> AttachResult {
    let ctx = tools::ToolContext::new(cwd.to_owned(), CancellationToken::new())
        .with_file_reads(tools::FileReadPathMode::Native, FileReadState::default());
    attach_native(
        cwd,
        policy,
        &MentionInput::from_fragment(text, 0, &[]),
        &ctx,
    )
}

fn attach_native(
    cwd: &Path,
    policy: &SessionPolicy,
    input: &MentionInput,
    ctx: &tools::ToolContext,
) -> AttachResult {
    let mut result = AttachResult::default();
    let Ok(cwd_canon) = cwd.canonicalize() else {
        return result;
    };
    let guard = ReadPathGuard::from_policy(policy, cwd.to_path_buf());
    let mut listing = AmbiguityListing::default();
    for mut remaining in input.lines() {
        while let Some(mention) = input.next_mention(remaining) {
            let line = remaining;
            remaining = &line[mention.span.end..];
            if ctx.cancel.is_cancelled() {
                return result;
            }
            let Some(resolved) = mention_path(cwd, &mention) else {
                continue;
            };
            let canon = match guarded_native_path(&resolved, &cwd_canon, &guard) {
                Ok(Some(canon)) => canon,
                Ok(None) | Err(NativeProbeError::Unknown) => continue,
                Err(NativeProbeError::Denied) => {
                    let display = mention_display_path(cwd, &cwd_canon, &resolved);
                    result.skips.push((display, AttachSkip::Denied));
                    continue;
                }
            };
            let lookahead = BareLookahead::new(line, &mention, input.legacy);
            let candidates = match lookahead.bounded_candidates() {
                Some(candidates) => candidates,
                None => {
                    let parent = lookahead.parent(cwd);
                    if !listing.matches(&parent) {
                        let names =
                            native_ambiguity_names(&parent, &cwd_canon, &guard, &ctx.cancel);
                        listing.replace(parent, names);
                    }
                    let Some(candidates) = listing
                        .names()
                        .and_then(|names| lookahead.listed_candidates(names))
                    else {
                        continue;
                    };
                    candidates
                }
            };
            let mut unverified = false;
            let ambiguity = candidates
                .into_iter()
                .rev()
                .find_map(|(candidate, end)| {
                    if ctx.cancel.is_cancelled() {
                        return Some(Ambiguity::Unverified);
                    }
                    let path = workspace_path(cwd, &cwd_canon, candidate)?;
                    match guarded_native_path(&path, &cwd_canon, &guard) {
                        Ok(Some(_)) => Some(Ambiguity::Confirmed(end)),
                        Err(NativeProbeError::Unknown) => {
                            unverified = true;
                            None
                        }
                        Ok(None) | Err(NativeProbeError::Denied) => None,
                    }
                })
                .or_else(|| unverified.then_some(Ambiguity::Unverified));
            if let Some(ambiguity) = ambiguity {
                if let Ambiguity::Confirmed(end) = ambiguity {
                    remaining = &line[end..];
                }
                continue;
            }
            let display_path = if resolved.starts_with(cwd) || resolved.starts_with(&cwd_canon) {
                &resolved
            } else {
                &canon
            };
            let display = mention_display_path(cwd, &cwd_canon, display_path);
            let read = read_native_mention(&cwd_canon, &canon, mention.lines, &ctx.cancel);
            result.push(display, mention.lines, read, ctx, display_path);
        }
    }
    result
}

fn mention_path(cwd: &Path, mention: &FileMention<'_>) -> Option<PathBuf> {
    if mention.lines == MentionLines::Invalid {
        return None;
    }
    checked_path(cwd, &mention.path)
}

fn mention_display_path(cwd: &Path, root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(root))
        .unwrap_or(path);
    if relative.as_os_str().is_empty() {
        return ".".into();
    }
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn workspace_path(cwd: &Path, root: &Path, raw: &str) -> Option<PathBuf> {
    checked_path(cwd, raw).filter(|path| path.starts_with(cwd) || path.starts_with(root))
}

fn checked_path(cwd: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || has_parent_segment(raw) || raw.contains('\0') {
        return None;
    }
    Some(resolve_path(cwd, raw))
}

enum NativeProbeError {
    Denied,
    Unknown,
}

fn guarded_native_path(
    path: &Path,
    root: &Path,
    guard: &ReadPathGuard,
) -> Result<Option<PathBuf>, NativeProbeError> {
    if guard.blocks_read(path, &ReadGuardPhase::Preview) {
        return Err(NativeProbeError::Denied);
    }
    let Some(canon) = native_probe(path.canonicalize())?.filter(|path| path.starts_with(root))
    else {
        return Ok(None);
    };
    if guard.blocks_read(&canon, &ReadGuardPhase::Preview) {
        return Err(NativeProbeError::Denied);
    }
    let is_file = native_probe(canon.metadata())?.is_some_and(|metadata| metadata.is_file());
    Ok(is_file.then_some(canon))
}

fn native_probe<T>(result: io::Result<T>) -> Result<Option<T>, NativeProbeError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(NativeProbeError::Unknown),
    }
}

enum Ambiguity {
    Confirmed(usize),
    Unverified,
}

#[derive(Default)]
struct AmbiguityListing {
    parent: Option<PathBuf>,
    names: Option<Vec<String>>,
}

impl AmbiguityListing {
    fn matches(&self, parent: &Path) -> bool {
        self.parent.as_deref() == Some(parent)
    }

    fn replace(&mut self, parent: PathBuf, names: Option<Vec<String>>) {
        self.parent = Some(parent);
        self.names = names;
    }

    fn names(&self) -> Option<&[String]> {
        self.names.as_deref()
    }
}

fn native_ambiguity_names(
    parent: &Path,
    root: &Path,
    guard: &ReadPathGuard,
    cancel: &CancellationToken,
) -> Option<Vec<String>> {
    if guard.blocks_read(parent, &ReadGuardPhase::Preview) {
        return None;
    }
    let parent = parent.canonicalize().ok()?;
    if !parent.starts_with(root) || guard.blocks_read(&parent, &ReadGuardPhase::Preview) {
        return None;
    }
    if cancel.is_cancelled() {
        return None;
    }
    let entries =
        tools::read_dir_nofollow_limited(root, &parent, MAX_AMBIGUITY_DIRECTORY_ENTRIES).ok()?;
    Some(
        entries
            .into_iter()
            .filter_map(|entry| entry.name.into_string().ok())
            .collect(),
    )
}

struct BareLookahead<'a> {
    raw: &'a str,
    raw_start: usize,
    bare_end: usize,
}

impl<'a> BareLookahead<'a> {
    fn new(line: &'a str, mention: &FileMention<'_>, legacy: bool) -> Self {
        let raw_start = mention.span.start + 1;
        let raw = &line[raw_start..];
        let bare_end = if legacy || mention.quoted {
            raw.len()
        } else {
            mention.span.end - raw_start
        };
        Self {
            raw,
            raw_start,
            bare_end,
        }
    }

    fn name_start(&self) -> usize {
        self.raw[..self.bare_end]
            .rfind(std::path::is_separator)
            .map_or(0, |separator| separator + 1)
    }

    fn parent(&self, cwd: &Path) -> PathBuf {
        resolve_path(cwd, &self.raw[..self.name_start()])
    }

    fn extensions(&self, start: usize) -> impl Iterator<Item = (&'a str, usize)> + '_ {
        self.raw[start..]
            .match_indices(char::is_whitespace)
            .map(move |(offset, _)| start + offset)
            .chain(std::iter::once(self.raw.len()))
            .filter(|end| *end > self.bare_end)
            .map(|end| (&self.raw[..end], self.raw_start + end))
            .filter(|(path, _)| !path.ends_with(char::is_whitespace))
            .flat_map(|(path, end)| {
                let ranged_path = path
                    .rsplit_once(':')
                    .and_then(|(path, suffix)| parse_line_suffix(suffix).is_some().then_some(path));
                [Some(path), ranged_path]
                    .into_iter()
                    .flatten()
                    .map(move |path| (path, end))
            })
    }

    fn bounded_candidates(&self) -> Option<Vec<(&'a str, usize)>> {
        let candidates: Vec<_> = self
            .extensions(self.bare_end)
            .take(MAX_AMBIGUITY_CANDIDATES_PER_MENTION + 1)
            .collect();
        (candidates.len() <= MAX_AMBIGUITY_CANDIDATES_PER_MENTION).then_some(candidates)
    }

    // A long prompt can contain hundreds of word boundaries. Compare its literal
    // continuation with real child names before spending the file probe budget.
    fn listed_candidates(&self, names: &[String]) -> Option<Vec<(&'a str, usize)>> {
        let name_start = self.name_start();
        let text = &self.raw[name_start..];
        let mut candidates = Vec::new();
        for name in names {
            let Some(prefix) = text.get(..name.len()) else {
                continue;
            };
            // Keep possible case-insensitive matches for the original guarded lookup.
            if !prefix.eq_ignore_ascii_case(name) {
                continue;
            }
            let path_end = name_start + name.len();
            let tail = &self.raw[path_end..];
            let next = tail.chars().next();
            if next.is_some_and(std::path::is_separator) && path_end >= self.bare_end {
                // An actual directory prefix can contain further literal path components.
                for candidate in self.extensions(path_end) {
                    if !add_ambiguity_candidate(&mut candidates, candidate) {
                        return None;
                    }
                }
            } else if next.is_none_or(char::is_whitespace)
                && path_end > self.bare_end
                && !prefix.ends_with(char::is_whitespace)
            {
                if !add_ambiguity_candidate(
                    &mut candidates,
                    (&self.raw[..path_end], self.raw_start + path_end),
                ) {
                    return None;
                }
            } else if let Some(suffix) = tail.strip_prefix(':') {
                let suffix_end = suffix.find(char::is_whitespace).unwrap_or(suffix.len());
                let end = path_end + 1 + suffix_end;
                if end > self.bare_end
                    && parse_line_suffix(&suffix[..suffix_end]).is_some()
                    && !add_ambiguity_candidate(
                        &mut candidates,
                        (&self.raw[..path_end], self.raw_start + end),
                    )
                {
                    return None;
                }
            }
        }
        candidates.sort_unstable_by_key(|(_, end)| *end);
        Some(candidates)
    }
}

fn add_ambiguity_candidate<'a>(
    candidates: &mut Vec<(&'a str, usize)>,
    candidate: (&'a str, usize),
) -> bool {
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
    candidates.len() <= MAX_AMBIGUITY_CANDIDATES_PER_MENTION
}

async fn logical_ambiguity(
    candidates: &[(&str, usize)],
    ctx: &tools::ToolContext,
) -> Option<Ambiguity> {
    let mut unverified = false;
    for &(candidate, end) in candidates.iter().rev() {
        if ctx.cancel.is_cancelled() {
            return Some(Ambiguity::Unverified);
        }
        let Some(path) = workspace_path(&ctx.cwd, &ctx.cwd, candidate) else {
            continue;
        };
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(&path, &ctx.read_phase))
        {
            continue;
        }
        match ctx.read_text_snapshot(&path).await {
            Ok(tools::TextSnapshot::Missing) => {}
            Ok(tools::TextSnapshot::Present { .. }) => return Some(Ambiguity::Confirmed(end)),
            Err(error) if error.kind() == tools::BackendErrorKind::NotFound => {}
            // Keep checking for a confirmed span even when another candidate is unreadable.
            _ => unverified = true,
        }
    }
    unverified.then_some(Ambiguity::Unverified)
}

impl AttachResult {
    fn push(
        &mut self,
        display: String,
        lines: MentionLines,
        read: Result<MentionRead, MentionReadError>,
        ctx: &tools::ToolContext,
        path: &Path,
    ) {
        let read = match read {
            Ok(read) if !ctx.cancel.is_cancelled() => read,
            Ok(_) | Err(MentionReadError::Unavailable) => return,
            Err(error) => {
                let skip = if error == MentionReadError::Binary {
                    AttachSkip::Binary
                } else {
                    AttachSkip::TooLarge
                };
                self.skips.push((display, skip));
                return;
            }
        };
        self.blocks.push(format_block(&display, lines, &read.body));
        if let Some(key) = ctx.file_read_key(path) {
            let committed_digest = ctx
                .file_reads
                .as_ref()
                .and_then(|state| state.get(&key))
                .map(|entry| entry.digest);
            self.reads.push(AttachedFileRead {
                committed_digest,
                evidence: FileReadEvidence::Read {
                    key,
                    digest: read.digest,
                    total_lines: read.total_lines,
                    covered_range: read.covered_range,
                    truncated_for_context: false,
                    raw_digest: None,
                    raw_len: None,
                    byte_range: None,
                    display_digest: None,
                },
            });
        }
    }
}

fn submitted_evidence(item: &protocol::ConversationItem) -> Option<FileReadEvidence> {
    let protocol::ConversationItem::ToolResult(result) = item else {
        return None;
    };
    if result.ok != Some(true) || result.outcome != Some(protocol::InvocationOutcome::Succeeded) {
        return None;
    }
    let metadata = result.display.as_ref()?.get("file_read_evidence")?;
    if metadata["version"] != 1 {
        return None;
    }
    let proof = FileReadEvidence::deserialize(metadata).ok()?;
    if matches!(proof, FileReadEvidence::Read { .. })
        && !proof.matches_read_content(&result.content)
    {
        return None;
    }
    proof.fits_display_metadata().then_some(proof)
}

/// Only an earlier full result in this submission can supply a repeated read.
/// A placeholder's text or persisted metadata alone never establishes a read.
fn request_evidence(
    items: &[protocol::ConversationItem],
    row: usize,
    marker: &chat::LiveRequestRow,
) -> Option<FileReadEvidence> {
    let item = items.get(row)?;
    let chat::LiveRequestRow::RepeatedRead { source_row, .. } = marker else {
        return submitted_evidence(item);
    };
    let protocol::ConversationItem::ToolResult(repeated) = item else {
        return None;
    };
    let source = items.get(..row)?.get(*source_row)?;
    let proof = submitted_evidence(source)?;
    if !matches!(
        proof,
        FileReadEvidence::Read {
            display_digest: Some(_),
            ..
        }
    ) {
        return None;
    }
    let metadata = repeated.display.as_ref()?.get("file_read_evidence")?;
    (metadata["version"] == 1 && FileReadEvidence::deserialize(metadata).ok()? == proof)
        .then_some(proof)
}

/// Publish each observed read once. A later committed mutation in the same
/// response supersedes earlier reads before the model can see them.
fn admit_submitted_reads(
    committed: &FileReadState,
    items: &[protocol::ConversationItem],
    live_rows: &[(usize, chat::LiveRequestRow)],
) {
    let mut mutated = std::collections::HashSet::new();
    let mut new_reads = Vec::new();
    for (row, marker) in live_rows.iter().rev() {
        let submitted = match marker {
            chat::LiveRequestRow::ObservedTool(submitted)
            | chat::LiveRequestRow::RepeatedRead { submitted, .. } => submitted,
            chat::LiveRequestRow::Steer(_) => continue,
        };
        if submitted.swap(true, std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        let Some(proof) = request_evidence(items, *row, marker) else {
            continue;
        };
        if matches!(proof, FileReadEvidence::Read { .. }) {
            if !mutated.contains(proof.key()) {
                new_reads.push(proof);
            }
        } else {
            mutated.insert(proof.key().clone());
        }
    }
    for proof in new_reads.iter().rev() {
        committed.apply(proof);
    }
}

/// Replay only observed results following a visible attachment for that path.
/// The live row marks originate at successful chat persistence, prior to projection.
pub(crate) fn request_reads(
    committed: &FileReadState,
    items: &[protocol::ConversationItem],
    live_rows: &[(usize, chat::LiveRequestRow)],
    ordinary: Option<(usize, &[AttachedFileRead])>,
) -> FileReadState {
    admit_submitted_reads(committed, items, live_rows);
    let reads = FileReadState::default();
    reads.replace(committed.snapshot());
    if ordinary.is_none()
        && !live_rows
            .iter()
            .any(|(_, row)| matches!(row, chat::LiveRequestRow::Steer(_)))
    {
        return reads;
    }
    let mut original = std::collections::HashMap::<FileReadKey, Option<[u8; 32]>>::new();
    let mut live = live_rows.iter().peekable();
    for index in 0..items.len() {
        let marker = live.next_if(|(row, _)| *row == index).map(|(_, mark)| mark);
        let attachments = ordinary
            .filter(|(row, _)| *row == index)
            .map(|(_, reads)| reads)
            .or_else(|| match marker {
                Some(chat::LiveRequestRow::Steer(reads)) => Some(reads.as_slice()),
                _ => None,
            });
        if let Some(attachments) = attachments {
            for attachment in attachments {
                original.insert(
                    attachment.evidence.key().clone(),
                    attachment.committed_digest,
                );
                reads.apply(&attachment.evidence);
            }
        } else if let Some(marker) = marker.filter(|_| !original.is_empty()) {
            if let Some(proof) = request_evidence(items, index, marker) {
                if original.contains_key(proof.key()) {
                    if let FileReadEvidence::Replace {
                        key, before_digest, ..
                    } = &proof
                    {
                        if reads
                            .get(key)
                            .is_none_or(|entry| entry.digest != *before_digest)
                        {
                            reads.remove(key);
                            continue;
                        }
                    }
                    reads.apply(&proof);
                }
            }
        }
    }
    let mut result = reads.snapshot();
    for (key, at_capture) in original {
        if let Some(latest) = committed.get(&key) {
            if let Some(entry) = result
                .get_mut(&key)
                .filter(|entry| entry.digest == latest.digest)
            {
                entry.has_read |= latest.has_read;
            } else if Some(latest.digest) != at_capture || !result.contains_key(&key) {
                // A later confirmed version is absent from this projected attachment chain.
                result.insert(key, latest);
                continue;
            }
        }
        // Only the version survives removal of a private attachment. Keep
        // an ordinary read if it already describes this same version.
        if let Some(entry) = result.get(&key) {
            committed.remember_version(&key, entry.digest, entry.total_lines);
        }
    }
    reads.replace(result);
    reads
}

fn has_parent_segment(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn format_block(path: &str, lines: MentionLines, body: &str) -> String {
    let lines_attr = match lines {
        MentionLines::Inclusive { start, end } => format!(" lines=\"{start}-{end}\""),
        _ => String::new(),
    };
    let safe_path = protocol::escape_xml_attr(path);
    let safe_body = protocol::escape_closing_tag(body, "attached_file");
    let mut block = format!("<attached_file path=\"{safe_path}\"{lines_attr}>\n{safe_body}");
    if !safe_body.ends_with('\n') {
        block.push('\n');
    }
    block.push_str("</attached_file>");
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::{PermissionPolicy, PermissionRule, RuleAction, RuleTool, SessionPolicy};

    fn allow_policy() -> SessionPolicy {
        SessionPolicy::default()
    }

    #[tokio::test]
    async fn repeated_read_requires_the_verified_source_in_this_request() {
        use protocol::{ConversationItem, ToolCall};
        use tools::implementations::read_file::{ReadFileArgs, ReadFileTool};
        use tools::Tool;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data"), "sample\n".repeat(80)).unwrap();
        let ctx = tools::ToolContext::new(dir.path().into(), CancellationToken::new())
            .with_file_reads(Default::default(), Default::default());
        let args = serde_json::json!({"file_path":"data"});
        let output = ReadFileTool
            .run(&ctx, ReadFileArgs::deserialize(&args).unwrap())
            .await;
        let proof = output.file_read_evidence.unwrap();
        let mut display = serde_json::to_value(output.display.unwrap()).unwrap();
        display["file_read_evidence"] = serde_json::to_value(&proof).unwrap();
        display["file_read_evidence"]["version"] = 1.into();
        display["executed_tool"] =
            serde_json::json!({"version":1,"origin":"builtin","name":"read_file"});
        let chat = chat::ChatStateHandle::spawn(dir.path().join("chat.jsonl"), "sys".into())
            .await
            .unwrap();
        for id in ["a", "b", "c"] {
            let call = ToolCall {
                id: id.into(),
                name: "read_file".into(),
                arguments: args.to_string(),
            };
            chat.push_item(ConversationItem::assistant("", vec![call]))
                .await
                .unwrap();
            chat.push_tool_result_with_visibility(
                protocol::ToolResultItem {
                    tool_call_id: id.into(),
                    content: output.prompt_text.clone(),
                    images: vec![],
                    display: Some(display.clone()),
                    control: None,
                    ok: Some(true),
                    outcome: Some(protocol::InvocationOutcome::Succeeded),
                },
                None,
                true,
            )
            .await
            .unwrap();
        }
        let scope = protocol::ProviderScope::new(protocol::ApiBackend::Responses, "test", "model");
        let req = chat.build_request(vec![], scope).await.unwrap();
        let mut items = req.request.items.clone();
        let rows = req.live_rows.as_slice();
        let (row, marker) = &rows[2];
        assert!(matches!(
            marker,
            chat::LiveRequestRow::RepeatedRead { source_row: 2, .. }
        ));
        assert_eq!(request_evidence(&items, *row, marker), Some(proof));
        assert!(submitted_evidence(&items[*row]).is_none());
        let ConversationItem::ToolResult(original) = &mut items[2] else {
            unreachable!()
        };
        original.content.clear();
        assert!(request_evidence(&items, *row, marker).is_none());
    }

    #[tokio::test]
    async fn bg_contract_request_layout() {
        use protocol::{ConversationItem as Item, ToolCall};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data"), "data").unwrap();
        std::fs::write(dir.path().join("extra"), "extra").unwrap();
        let ordinary = attach_mentions(dir.path(), &allow_policy(), "@data");
        let steer = attach_mentions(dir.path(), &allow_policy(), "@extra");
        let chat = chat::ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("@data".into(), 1)
            .await
            .unwrap();
        let mut user = Item::user(steer.blocks[0].clone());
        if let Item::User(u) = &mut user {
            u.interjection = true;
            u.created_at = Some("2026-01-01T00:00:00Z".into());
        }
        chat.push_items_batch_with_steer_reads(vec![user], steer.reads.clone())
            .await
            .unwrap();
        use tools::implementations::read_file::{ReadFileArgs, ReadFileTool};
        use tools::Tool;
        std::fs::write(dir.path().join("third"), "read by tool").unwrap();
        let ctx = tools::ToolContext::new(dir.path().into(), CancellationToken::new())
            .with_file_reads(Default::default(), Default::default());
        let args = serde_json::json!({"file_path":"third"});
        let output = ReadFileTool
            .run(&ctx, ReadFileArgs::deserialize(&args).unwrap())
            .await;
        let proof = output.file_read_evidence.unwrap();
        let mut display = serde_json::to_value(output.display.unwrap()).unwrap();
        display["file_read_evidence"] = serde_json::to_value(&proof).unwrap();
        display["file_read_evidence"]["version"] = 1.into();
        display["executed_tool"] =
            serde_json::json!({"version":1,"origin":"builtin","name":"read_file"});
        let calls = ["read_file", "tool_search"].map(|name| ToolCall {
            id: name.into(),
            name: name.into(),
            arguments: if name == "read_file" {
                args.to_string()
            } else {
                "{}".into()
            },
        });
        chat.push_item(Item::assistant("", calls.to_vec()))
            .await
            .unwrap();
        chat.push_item(Item::BackgroundTaskNotice(
            protocol::BackgroundTaskNoticeItem {
                delivery_id: "old".into(),
                notice_seq: 1,
                entries: vec![],
                summary: "old".into(),
                remaining_pending: 0,
            },
        ))
        .await
        .unwrap();
        for call in calls {
            chat.push_tool_result_with_visibility(
                protocol::ToolResultItem {
                    tool_call_id: call.id,
                    content: if call.name == "read_file" {
                        output.prompt_text.clone()
                    } else {
                        call.name.clone()
                    },
                    images: vec![],
                    display: (call.name == "read_file").then(|| display.clone()),
                    control: None,
                    ok: Some(true),
                    outcome: Some(protocol::InvocationOutcome::Succeeded),
                },
                None,
                true,
            )
            .await
            .unwrap();
        }
        let scope = protocol::ProviderScope::new(protocol::ApiBackend::Responses, "test", "model");
        let request = chat.build_request(vec![], scope).await.unwrap();
        let mut req = request.request.into_builder().unwrap();
        let row = req
            .append_user_attachments(1, &ordinary.blocks)
            .unwrap()
            .unwrap();
        let layout = crate::session::tasks::layout_task_evidence(&mut req, &[], |_| true).unwrap();
        assert!(matches!(
            req.items.last(),
            Some(Item::BackgroundTaskNotice(_))
        ));
        let live = request.live_rows.remap(&layout.map, None).unwrap();
        let search = request
            .observed_tool_search_rows
            .remap(&layout.map, None)
            .unwrap();
        assert_eq!(search.as_slice().len(), 1);
        assert!(
            matches!(&req.items[search.as_slice()[0]],Item::ToolResult(t) if t.tool_call_id=="tool_search")
        );
        assert!(live
            .as_slice()
            .iter()
            .all(|(i, _)| !req.items[*i].is_notice()));
        assert!(request.live_rows.remap(&[], None).is_err());
        let reads = request_reads(
            &FileReadState::default(),
            &req.items,
            live.as_slice(),
            Some((layout.map[row].unwrap(), &ordinary.reads)),
        );
        assert!(reads.get(proof.key()).is_some());
        for attached in [ordinary, steer] {
            assert!(reads.get(attached.reads[0].evidence.key()).is_some());
        }
    }

    fn deny_env_policy() -> SessionPolicy {
        SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            }])
            .unwrap(),
            ..SessionPolicy::default()
        }
    }

    #[test]
    fn quoted_mention_attaches_only_the_selected_range() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/design"), "WRONG_PREFIX_FILE").unwrap();
        let body = (1..=8)
            .map(|line| format!("picked-{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("docs/design notes.md"), body).unwrap();
        for suffix in [":3-8", ":L3-L8", ":3-L8", ":L3-8"] {
            let result = attach_mentions(
                dir.path(),
                &allow_policy(),
                &format!(r#"@"docs/design notes.md"{suffix}"#),
            );
            assert_eq!(result.blocks.len(), 1, "{suffix}");
            let FileReadEvidence::Read { covered_range, .. } = &result.reads[0].evidence else {
                panic!("expected read evidence");
            };
            assert_eq!(covered_range.clone(), Some(3..=8));
            let (_, body) = result.blocks[0].split_once('\n').unwrap();
            let attachment_body = body.strip_suffix("\n</attached_file>").unwrap();
            assert_eq!(
                attachment_body,
                "picked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8"
            );
        }
    }

    #[test]
    fn quoted_numeric_filename_and_legacy_single_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes:3"), "numeric filename").unwrap();
        std::fs::write(dir.path().join("notes"), "one\ntwo\nthree").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), r#"@"notes:3" @notes:3"#);
        assert_eq!(result.blocks.len(), 2);
        assert!(result.blocks[0].contains("numeric filename"));
        let FileReadEvidence::Read { covered_range, .. } = &result.reads[1].evidence else {
            panic!("expected read evidence");
        };
        let legacy_range = covered_range.clone();
        assert_eq!(legacy_range, Some(3..=3));
    }

    #[test]
    fn malformed_quote_and_late_nul_do_not_hide_an_independent_attachment() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("binary.dat"),
            format!("{}\nselected\0data\n", "x".repeat(65_536)),
        )
        .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "readable notes").unwrap();
        let input = r#"@"unfinished while using @"binary.dat":2 @"notes.txt""#;
        let result = attach_mentions(dir.path(), &allow_policy(), input);
        assert_only_independent_read(&result, "notes.txt", "readable notes");
        assert_eq!(result.skips, [("binary.dat".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn zero_width_image_keeps_mention_segments_separate() {
        let text = "@joined.txt @argument.txt";
        let image = ImageSpan {
            id: "inline-image".into(),
            start: 1,
            end: 1,
            placeholder: String::new(),
            image: protocol::ImageRef::path("image.png"),
        };
        protocol::validate_image_spans(text, std::slice::from_ref(&image)).unwrap();
        let input = MentionInput::from_fragment(text, 0, &[image]);
        let paths: Vec<_> = input
            .segments()
            .flat_map(scan_mentions)
            .map(|mention| mention.path)
            .collect();
        assert_eq!(paths, ["argument.txt"]);
    }

    #[test]
    fn ambiguous_bare_mention_is_prose() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("design"), "WRONG_PREFIX_FILE").unwrap();
        std::fs::write(dir.path().join("design notes.md"), "explicit file").unwrap();
        let ambiguous = attach_mentions(dir.path(), &allow_policy(), "see @design notes.md please");
        assert!(ambiguous.blocks.is_empty() && ambiguous.reads.is_empty());
        let explicit = attach_mentions(
            dir.path(),
            &allow_policy(),
            r#"see @"design notes.md" please"#,
        );
        assert_eq!(explicit.blocks.len(), 1);
    }

    #[test]
    fn native_ambiguity_consumes_only_the_confirmed_extension() {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in [
            ("design", "short prefix"),
            ("design @draft.txt", "longer path"),
            ("draft.txt", "consumed mention"),
            ("other.txt", "independent text"),
            ("tail.txt", "tail text"),
        ] {
            std::fs::write(dir.path().join(path), body).unwrap();
        }
        let result = attach_mentions(dir.path(), &allow_policy(), "@design @draft.txt @other.txt");
        assert_only_independent_read(&result, "other.txt", "independent text");

        std::fs::write(
            dir.path().join("design @draft.txt @other.txt"),
            "longest path",
        )
        .unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "@design @draft.txt @other.txt @tail.txt",
        );
        assert_only_independent_read(&result, "tail.txt", "tail text");
    }

    #[tokio::test]
    async fn logical_ambiguity_consumes_only_the_confirmed_extension() {
        let backend = std::sync::Arc::new(MentionBackend::new(Ok(mention_snapshot("longer path"))));
        let ctx = logical_mention_context(backend, false);
        let input =
            MentionInput::from_fragment("@notes @independent.txt @other.txt @tail.txt", 0, &[]);
        let result = attach_logical(&input, &ctx).await;
        assert_only_independent_read(&result, "tail.txt", "tail text");
    }

    fn assert_only_independent_read(result: &AttachResult, path: &str, text: &str) {
        assert_eq!(
            result.blocks,
            [format!(
                "<attached_file path=\"{path}\">\n{text}\n</attached_file>"
            )]
        );
        assert!(matches!(
            result.reads.as_slice(),
            [AttachedFileRead { evidence: FileReadEvidence::Read { key, digest, covered_range: Some(range), .. }, .. }]
                if key.path().ends_with(path) && digest == &tools::file_read_digest(text)
                    && range == &(1..=1)
        ));
    }

    #[test]
    fn invalid_range_on_longer_bare_path_never_attaches_the_prefix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/design"), "wrong prefix").unwrap();
        std::fs::write(dir.path().join("docs/design notes.md"), "longer path").unwrap();
        std::fs::write(dir.path().join("independent.txt"), "independent text").unwrap();
        for suffix in [":0", ":L8-3", ":4294967296", ":3-L"] {
            let text = format!(r#"@docs/design notes.md{suffix} @"independent.txt""#);
            let attached = attach_mentions(dir.path(), &allow_policy(), &text);
            assert_eq!(attached.blocks.len(), 1, "{suffix}: {:?}", attached.blocks);
            assert!(attached.blocks[0].contains("independent text"));
            assert_eq!(attached.reads.len(), 1);
            assert!(attached.reads[0]
                .evidence
                .key()
                .path()
                .ends_with("independent.txt"));
        }
    }

    #[tokio::test]
    async fn logical_ambiguity_distinguishes_absence_denial_and_unknown() {
        for (snapshot, policy_denied, attach_prefix) in [
            (Ok(tools::TextSnapshot::Missing), false, true),
            (
                Err(tools::BackendError::not_found("file absent")),
                false,
                true,
            ),
            (Ok(mention_snapshot("longer candidate")), false, false),
            (Ok(mention_snapshot("policy denied")), true, true),
            (
                Err(tools::BackendError::unsupported("snapshot limit exceeded")),
                false,
                false,
            ),
            (
                Err(tools::BackendError::io("snapshot unavailable")),
                false,
                false,
            ),
            (
                Err(tools::BackendError::denied("could not verify identity")),
                false,
                false,
            ),
        ] {
            let case = format!("{snapshot:?}, policy denied: {policy_denied}");
            let backend = std::sync::Arc::new(MentionBackend::new(snapshot));
            let tool_ctx = logical_mention_context(backend.clone(), policy_denied);
            let input =
                MentionInput::from_fragment("@notes notes.md\n@\"independent.txt\"", 0, &[]);
            let result = attach_logical(&input, &tool_ctx).await;
            assert_eq!(
                result.blocks.len(),
                1 + usize::from(attach_prefix),
                "{case}"
            );
            assert_eq!(result.reads.len(), result.blocks.len(), "{case}");
            assert!(
                result.blocks.last().unwrap().contains("independent text"),
                "{case}"
            );
            assert_eq!(
                backend.candidate_probes(),
                usize::from(!policy_denied),
                "{case}"
            );
        }
    }

    #[test]
    fn native_bare_mentions_survive_long_prose_and_many_independent_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "short prefix").unwrap();
        std::fs::write(dir.path().join("independent.txt"), "independent text").unwrap();
        let line = format!("@notes{}\n", " word".repeat(20));
        let input = format!("{}@independent.txt followed by prose", line.repeat(40));
        let result = attach_mentions(dir.path(), &allow_policy(), &input);
        assert_eq!(result.blocks.len(), 41);
        assert_eq!(result.reads.len(), result.blocks.len());
        assert!(result.blocks.last().unwrap().contains("independent text"));
    }

    #[test]
    fn native_ambiguity_checks_real_extensions_on_long_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "short prefix").unwrap();
        std::fs::write(dir.path().join("notes @hidden.txt"), "longer path").unwrap();
        std::fs::write(dir.path().join("hidden.txt"), "wrong attached text").unwrap();
        std::fs::write(dir.path().join("independent.txt"), "independent text").unwrap();
        let input = format!("@notes @hidden.txt{} @independent.txt", " word".repeat(20));
        let result = attach_mentions(dir.path(), &allow_policy(), &input);
        assert_only_independent_read(&result, "independent.txt", "independent text");
    }

    #[tokio::test]
    async fn logical_long_prose_probes_only_listed_extensions() {
        let backend = std::sync::Arc::new(MentionBackend::new(Ok(mention_snapshot("longer path"))));
        let ctx = logical_mention_context(backend.clone(), false);
        let input = MentionInput::from_fragment(
            &format!(
                "@notes @independent.txt{} @other.txt followed by prose",
                " word".repeat(1_000)
            ),
            0,
            &[],
        );
        let result = attach_logical(&input, &ctx).await;
        assert_only_independent_read(&result, "other.txt", "other text");
        assert!(backend.candidate_probes() < 8);
    }

    fn mention_snapshot(text: &str) -> tools::TextSnapshot {
        tools::TextSnapshot::Present {
            text: text.into(),
            revision: tools::TextRevision {
                token: "test revision".into(),
            },
        }
    }

    fn logical_mention_context(
        backend: std::sync::Arc<MentionBackend>,
        deny_candidate: bool,
    ) -> tools::ToolContext {
        let cwd = PathBuf::from("/workspace");
        let policy = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/notes notes.md".into()),
            }])
            .unwrap(),
            ..SessionPolicy::default()
        };
        let guard = deny_candidate.then(|| ReadPathGuard::from_policy(&policy, cwd.clone()));
        tools::ToolContext::new(cwd, CancellationToken::new())
            .with_guards(guard, None)
            .with_read_phase(ReadGuardPhase::Preview)
            .with_file_reads(tools::FileReadPathMode::Logical, FileReadState::default())
            .with_files(backend)
    }

    struct MentionBackend {
        longer_snapshot: tools::BackendResult<tools::TextSnapshot>,
        candidate_probes: std::sync::atomic::AtomicUsize,
    }

    impl MentionBackend {
        fn new(longer_snapshot: tools::BackendResult<tools::TextSnapshot>) -> Self {
            Self {
                longer_snapshot,
                candidate_probes: 0.into(),
            }
        }

        fn candidate_probes(&self) -> usize {
            self.candidate_probes
                .load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl tools::FileBackend for MentionBackend {
        fn authority(&self) -> String {
            "test editor".into()
        }

        async fn resolve(
            &self,
            path: &Path,
            _: tools::FileIntent,
            _: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::PathIdentity> {
            let name = path.file_name().and_then(|name| name.to_str());
            if !matches!(name, Some("notes" | "independent.txt" | "other.txt")) {
                self.candidate_probes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(tools::PathIdentity {
                authority: self.authority(),
                namespace: "native".into(),
                logical_path: path.to_path_buf(),
                verified: String::new(),
            })
        }

        async fn read_text(
            &self,
            path: &tools::PathIdentity,
            _: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::TextSnapshot> {
            match path.logical_path.file_name().and_then(|name| name.to_str()) {
                Some("notes") => Ok(mention_snapshot("short prefix")),
                Some("independent.txt") => Ok(mention_snapshot("independent text")),
                Some("other.txt") => Ok(mention_snapshot("other text")),
                Some("tail.txt") => Ok(mention_snapshot("tail text")),
                Some(
                    "notes notes.md"
                    | "notes @independent.txt"
                    | "notes @independent.txt @other.txt",
                ) => self.longer_snapshot.clone(),
                _ => Ok(tools::TextSnapshot::Missing),
            }
        }

        async fn write_text(
            &self,
            _: &tools::PathIdentity,
            _: &str,
            _: tools::WritePrecondition,
            _: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::WriteReceipt> {
            Err(tools::BackendError::unsupported("writes unavailable"))
        }

        async fn read_binary(
            &self,
            _: &tools::PathIdentity,
            _: &tools::BackendOperationContext,
        ) -> tools::BackendResult<Vec<u8>> {
            Err(tools::BackendError::unsupported(
                "binary snapshots unavailable",
            ))
        }

        async fn list_dir(
            &self,
            path: &tools::PathIdentity,
            _: &tools::BackendOperationContext,
        ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
            Ok([
                "notes",
                "notes @independent.txt",
                "notes @independent.txt @other.txt",
                "independent.txt",
                "other.txt",
            ]
            .into_iter()
            .map(|name| tools::DirectoryEntry {
                path: path.logical_path.join(name),
                kind: tools::DirectoryEntryKind::File,
            })
            .collect())
        }
    }

    #[test]
    fn out_of_bounds_mention_does_not_record_a_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "1\n2\n3\n4\n5\n6\n7\n8").unwrap();
        std::fs::write(dir.path().join("empty"), "").unwrap();
        for token in [
            "@notes:0",
            "@notes:9-10",
            "@notes:3-9",
            "@notes:8-3",
            "@notes:4294967296",
            "@empty:1",
        ] {
            let invalid = attach_mentions(dir.path(), &allow_policy(), token);
            assert!(
                invalid.blocks.is_empty() && invalid.reads.is_empty(),
                "{token}"
            );
        }
        let whole_empty = attach_mentions(dir.path(), &allow_policy(), "@empty");
        assert_eq!(whole_empty.blocks.len(), 1);
    }

    #[test]
    fn range_mention_attaches_sliced_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "please see @src/a.rs:2-3");
        assert_eq!(result.skips, vec![]);
        assert_eq!(
            result.blocks,
            vec![concat!(
                "<attached_file path=\"src/a.rs\" lines=\"2-3\">\n",
                "fn second() {}\n",
                "fn third() {}\n",
                "</attached_file>"
            )
            .to_string()]
        );
    }

    #[test]
    fn full_file_block_omits_lines_attribute() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "see @note.txt");
        assert_eq!(result.skips, vec![]);
        assert_eq!(
            result.blocks,
            vec!["<attached_file path=\"note.txt\">\nhello\n</attached_file>".to_string()]
        );
    }

    #[test]
    fn parent_dir_escape_is_omitted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "ok\n").unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "read @src/../src/a.rs and @../etc/passwd",
        );
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn attachment_limit_includes_exactly_256kib_and_rejects_one_more_byte() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = vec![b'a'; 256 * 1024 + 1];
        std::fs::write(dir.path().join("big.txt"), &bytes[..256 * 1024]).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@big.txt");
        assert!(result.skips.is_empty());
        assert_eq!(result.blocks.len(), 1);
        assert!(result.blocks[0].contains(&"a".repeat(256 * 1024)));
        assert_eq!(result.reads.len(), 1);
        std::fs::write(dir.path().join("big.txt"), &bytes).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@big.txt");
        assert!(result.reads.is_empty());
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("big.txt".into(), AttachSkip::TooLarge)]);
    }

    #[test]
    fn nul_in_prefix_is_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"hello\0world").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@bin.dat");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("bin.dat".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn email_address_is_not_attached() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("user@example.com"), "mail-body\n").unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "contact user@example.com please",
        );
        assert!(scan_mentions("contact user@example.com please")
            .next()
            .is_none());
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn denied_read_path_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
        let result = attach_mentions(dir.path(), &deny_env_policy(), "see @.env");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![(".env".into(), AttachSkip::Denied)]);
    }

    #[test]
    fn invalid_utf8_is_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.txt"), [0xff, 0xfe]).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@bad.txt");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("bad.txt".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn attachment_evidence_matches_returned_text() {
        let dir = tempfile::tempdir().unwrap();
        for (path, bytes) in [
            ("data", "a\r\nb\r\nc"),
            ("empty", ""),
            (".env", "secret"),
            ("bin", "a\0"),
        ] {
            std::fs::write(dir.path().join(path), bytes).unwrap();
        }
        std::fs::write(dir.path().join("big"), vec![b'q'; 256 * 1024 + 1]).unwrap();
        let attached = attach_mentions(
            dir.path(),
            &deny_env_policy(),
            "@data:2-3 @empty @data:2-7 @data:4 @empty:2 @.env @bin @big @missing",
        );
        assert_eq!(attached.reads.len(), 2);
        assert!(
            matches!(&attached.reads[0].evidence, FileReadEvidence::Read { total_lines: 3, covered_range: Some(range), digest, .. }
            if range == &(2..=3) && digest == &tools::file_read_digest("a\nb\nc"))
        );
        assert!(matches!(
            attached.reads[1].evidence,
            FileReadEvidence::Read {
                total_lines: 0,
                covered_range: None,
                ..
            }
        ));
        assert_eq!(attached.skips.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn unix_mention_labels_match_their_own_body_and_read_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("a")).unwrap();
        let expected = [(r"a\b.rs", "backslash file"), ("a/b.rs", "nested file")];
        for (path, body) in expected {
            std::fs::write(root.join(path), body).unwrap();
        }
        let input = r#"@"a\\b.rs" @"a/b.rs""#;
        let attached = attach_mentions(&root, &allow_policy(), input);
        let provider_attachments: Vec<_> = attached
            .blocks
            .iter()
            .map(|block| {
                let (header, body) = block.split_once('\n').unwrap();
                let label = header.strip_prefix("<attached_file path=\"").unwrap();
                (
                    label.strip_suffix("\">").unwrap(),
                    body.strip_suffix("\n</attached_file>").unwrap(),
                )
            })
            .collect();
        let ctx = tools::ToolContext::new(root.clone(), CancellationToken::new())
            .with_file_reads(tools::FileReadPathMode::Native, FileReadState::default());
        for ((mention, read), (path, body)) in
            scan_mentions(input).zip(&attached.reads).zip(expected)
        {
            assert_eq!(mention.path, path);
            assert_eq!(
                read.evidence.key(),
                &ctx.file_read_key(&root.join(path)).unwrap()
            );
            assert!(
                matches!(&read.evidence, FileReadEvidence::Read { digest, .. }
                if digest == &tools::file_read_digest(body))
            );
        }
        assert_eq!(attached.reads.len(), 2);
        let backslash_read_key = attached.reads[0].evidence.key();
        let nested_read_key = attached.reads[1].evidence.key();
        assert_ne!(backslash_read_key, nested_read_key);
        assert_eq!(
            provider_attachments,
            [(r"a\b.rs", "backslash file"), ("a/b.rs", "nested file")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn absolute_workspace_alias_attaches_with_canonical_relative_display() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        let alias = dir.path().join("workspace-alias");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let path = alias.join(r"a\b.txt");
        std::fs::write(&path, "workspace file").unwrap();
        let target = path.canonicalize().unwrap();
        let leaf_alias = dir.path().join("workspace-file-alias");
        std::os::unix::fs::symlink(&target, &leaf_alias).unwrap();
        let root = root.canonicalize().unwrap();
        for reference in [&path, &leaf_alias] {
            let input =
                protocol::file_mention::encode_quoted_mention(reference.to_str().unwrap(), "");
            let result = attach_mentions(&root, &allow_policy(), &input);
            assert_eq!(
                result.blocks,
                ["<attached_file path=\"a\\b.txt\">\nworkspace file\n</attached_file>"]
            );
            assert!(
                matches!(
                    result.reads.as_slice(),
                    [AttachedFileRead { evidence: FileReadEvidence::Read { key, digest, .. }, .. }]
                        if key.path() == target && digest == &tools::file_read_digest("workspace file")
                ),
                "attachment evidence must use its displayed path for {reference:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_mentions_leave_the_neighboring_large_file_range_attached() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.txt");
        std::fs::write(&outside_file, "outside data").unwrap();
        std::os::unix::fs::symlink(&outside_file, dir.path().join("link")).unwrap();
        std::fs::write(dir.path().join(".env"), "denied").unwrap();
        std::fs::write(dir.path().join("bin"), b"binary\0text").unwrap();
        let large = format!("{}\r\nselected", "x".repeat(256 * 1024 + 1));
        std::fs::write(dir.path().join("large"), &large).unwrap();
        let input = format!(
            r#"@"{}" @../outside.txt @link @.env @bin @large @large:1-2 @large:L2"#,
            outside_file.display()
        );
        let attached = attach_mentions(dir.path(), &deny_env_policy(), &input);
        assert_eq!(
            attached.blocks,
            ["<attached_file path=\"large\" lines=\"2-2\">\nselected\n</attached_file>"]
        );
        assert!(
            matches!(attached.reads.as_slice(), [AttachedFileRead { evidence: FileReadEvidence::Read { digest, total_lines: 2, covered_range: Some(range), .. }, .. }]
            if digest == &tools::file_read_digest(&large) && range == &(2..=2))
        );
    }

    #[tokio::test]
    async fn pre_persisted_and_steered_host_skills_attach_full_user_arguments() {
        use crate::{AgentHost, FollowUpRoute, SessionCommand, SessionWiring, TurnOutcome};
        use protocol::{
            ApiBackend, ConversationItem, ConversationResponse, ProviderScope,
            SkillInvocationDisplay,
        };
        use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::{oneshot, Notify};
        use tokio::time::timeout;

        for steer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("argument.txt"), "ARG_ATTACHMENT").unwrap();
            std::fs::write(dir.path().join("template.txt"), "TEMPLATE_ATTACHMENT").unwrap();
            let chat = chat::ChatStateHandle::spawn(dir.path().join("chat.jsonl"), "sys".into())
                .await
                .unwrap();
            let completed = || SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("done", vec![]),
            };
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let mut scripts = vec![ScriptedResponse::Events(vec![completed()])];
            if steer {
                scripts.insert(
                    0,
                    ScriptedResponse::Gated {
                        started: started.clone(),
                        release: release.clone(),
                        events: vec![completed()],
                    },
                );
            }
            let (sampler, probe) = scripted_handle(scripts);
            let handle = AgentHost::new_session_with_handles(
                dir.path().to_owned(),
                sampler,
                chat.clone(),
                Arc::new(tools::AtomicPermission::allow_all()),
                SessionWiring::new(ProviderScope::new(
                    ApiBackend::ChatCompletions,
                    "test",
                    "gpt-5",
                )),
            );
            let running = if steer {
                let (respond_to, done) = oneshot::channel();
                handle.send(SessionCommand::Prompt {
                    prompt_id: "running".into(),
                    text: "Start the turn".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to,
                    accepted_to: None,
                    client_submission: None,
                });
                timeout(Duration::from_secs(3), started.notified())
                    .await
                    .unwrap();
                Some(done)
            } else {
                None
            };
            let args_preview = "x".repeat(tools::MAX_DISPLAY_BYTES);
            let text = format!("/skills review {args_preview} @argument.txt");
            let expanded =
                format!("Arguments: {args_preview} @argument.txt\n\nTemplate @template.txt");
            let (accept, accepted) = oneshot::channel();
            let (respond_to, done) = oneshot::channel();
            handle.send(SessionCommand::SubmitSubagentUserPrompt {
                prompt_id: "skill".into(),
                text: text.clone(),
                image_spans: vec![],
                skill: Some(super::super::HostSubagentSkillMeta {
                    name: "review".into(),
                    expanded_text: expanded.clone(),
                    display: SkillInvocationDisplay {
                        version: 1,
                        name: "review".into(),
                        source: "workspace".into(),
                        base_directory: dir.path().to_string_lossy().into_owned(),
                        original_input: text,
                        args_preview,
                        body_preview: "Template @template.txt".into(),
                        body_truncated: false,
                    },
                }),
                expected_running_turn_id: steer.then(|| "running".into()),
                steer_only: steer,
                execution_permit: None,
                accept,
                respond_to,
            });
            timeout(Duration::from_secs(3), accepted)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            release.notify_one();
            let outcome = timeout(Duration::from_secs(3), done)
                .await
                .unwrap()
                .unwrap();
            if let Some(running) = running {
                assert!(
                    matches!(outcome, TurnOutcome::Steered { .. }),
                    "{outcome:?}"
                );
                assert!(matches!(
                    timeout(Duration::from_secs(3), running)
                        .await
                        .unwrap()
                        .unwrap(),
                    TurnOutcome::Completed { .. }
                ));
            } else {
                assert!(
                    matches!(outcome, TurnOutcome::Completed { .. }),
                    "{outcome:?}"
                );
            }
            let requests = probe.captured_requests();
            let provider_text = &requests
                .last()
                .unwrap()
                .items
                .iter()
                .find_map(|item| match item {
                    ConversationItem::User(user) if user.skill_invocation.is_some() => {
                        Some(&user.content)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(
                provider_text.contains("ARG_ATTACHMENT")
                    && !provider_text.contains("TEMPLATE_ATTACHMENT")
            );
            let persisted = chat.items().await.unwrap();
            assert!(persisted.iter().any(|item| matches!(item, ConversationItem::User(user)
                if user.skill_invocation.is_some() && user.interjection == steer && user.content.starts_with(&expanded))));
            if !steer {
                assert!(persisted.iter().any(|item| matches!(item, ConversationItem::User(user)
                    if user.skill_invocation.is_some() && user.prompt_index.is_some() && user.content == expanded)));
            }
            handle.send(SessionCommand::Shutdown);
        }
    }

    #[tokio::test]
    async fn compacted_request_keeps_only_verified_attachment_rows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data"), "disk").unwrap();
        let attach = attach_mentions(dir.path(), &allow_policy(), "@data");
        let mut user = protocol::ConversationItem::user("steer");
        if let protocol::ConversationItem::User(row) = &mut user {
            row.interjection = true;
            row.created_at = Some("2026-01-01T00:00:00Z".into());
            row.content.push_str(&attach.blocks[0]);
        }
        let key = attach.reads[0].evidence.key();
        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model");
        for (duplicate, keep, expected) in [
            (false, true, true),
            (true, true, false),
            (false, false, false),
        ] {
            let path = dir.path().join(format!("chat-{duplicate}-{keep}.jsonl"));
            let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            chat.push_items_batch_with_steer_reads(vec![user.clone()], attach.reads.clone())
                .await
                .unwrap();
            if duplicate {
                chat.push_item(user.clone()).await.unwrap();
            }
            let snapshot = chat.snapshot_for_compact().await.unwrap();
            let mut candidate = vec![protocol::ConversationItem::system("compacted")];
            if keep {
                candidate.push(user.clone());
            }
            chat.commit_compact(
                snapshot,
                candidate,
                chat::CompactCommitBudget {
                    context_window: 9999,
                    estimate: std::sync::Arc::new(|_| 1),
                },
            )
            .await
            .unwrap();
            let submitted = chat.build_request(vec![], scope.clone()).await.unwrap();
            let mut req = submitted.request.into_builder().unwrap();
            assert!(req
                .append_user_attachments(999, &attach.blocks)
                .unwrap()
                .is_none());
            let reads = request_reads(
                &FileReadState::default(),
                &req.items,
                submitted.live_rows.as_slice(),
                None,
            );
            assert_eq!(reads.get(key).is_some(), expected);
            if expected {
                let fork = chat::ChatStateHandle::spawn_forked(
                    dir.path().join("child.jsonl"),
                    chat.items().await.unwrap().to_vec(),
                )
                .await
                .unwrap();
                chat.shutdown_history().await.unwrap();
                let cold = chat::ChatStateHandle::load(path, "sys".into())
                    .await
                    .unwrap();
                for actor in [fork, cold] {
                    let submitted = actor.build_request(vec![], scope.clone()).await.unwrap();
                    let req = submitted.request.into_builder().unwrap();
                    assert!(req.items.iter().any(|row| row == &user));
                    assert!(submitted.live_rows.as_slice().is_empty());
                }
            }
        }
        let failed = chat::ChatStateHandle::spawn_with_writer(
            dir.path().join("failed"),
            tokio::io::sink(),
            "sys".into(),
        )
        .await
        .unwrap();
        failed.push_item(user.clone()).await.unwrap();
        assert!(failed
            .push_items_batch_with_steer_reads(vec![user], attach.reads)
            .await
            .is_err());
        assert!(failed
            .build_request(vec![], scope)
            .await
            .unwrap()
            .live_rows
            .as_slice()
            .is_empty());
    }

    #[test]
    fn missing_file_is_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@no-such.rs");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn attached_file_escapes_path_attributes_and_closing_tags() {
        let block = format_block(
            "a\"b&c<d>.rs",
            MentionLines::Inclusive { start: 1, end: 2 },
            "let xs: Vec<i32> = vec![];\n</attached_file>\n</ATTACHED_FILE>",
        );
        assert!(
            block.contains("path=\"a&quot;b&amp;c&lt;d&gt;.rs\""),
            "{block}"
        );
        assert!(block.contains("Vec<i32>"), "{block}");
        assert_eq!(block.matches("</attached_file>").count(), 1, "{block}");
        assert!(!block.contains("</ATTACHED_FILE>"), "{block}");
    }
}
