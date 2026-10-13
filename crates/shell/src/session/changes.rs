use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{mpsc, Notify};
use tools::{
    text_line_delta, ChangesAvailability, FileChangeObserver, FileChangeStatus, FileChangeToken,
    SessionChangesSnapshot, ToolContext,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChangesError {
    #[error("unsupported changes ledger schema")]
    Schema,
    #[error("changes ledger session does not match")]
    Identity,
    #[error("changes ledger workspace does not match")]
    Workspace,
    #[error("changes ledger path is invalid")]
    Path,
    #[error("changes ledger exceeds the content budget")]
    Budget,
    #[error("changes ledger is unreadable")]
    Invalid,
}

const SCHEMA: u32 = 1;
const VERSION_BUDGET: usize = 1024 * 1024;
const LEDGER_BUDGET: usize = 16 * 1024 * 1024;

/// In-memory session change record. Disk load and save are a later task.
pub struct ChangesLedger {
    parent_session_id: String,
    cwd_lex: PathBuf,
    cwd_canon: PathBuf,
    inner: Mutex<Inner>,
    work: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    revision: u64,
    text_bytes: usize,
    files: BTreeMap<String, FileRec>,
    pending: HashMap<u64, Pending>,
    inflight_ops: HashSet<OpKey>,
    completed: HashSet<OpKey>,
    jobs: VecDeque<DiffJob>,
    inflight: usize,
    display: Vec<mpsc::UnboundedSender<SessionChangesSnapshot>>,
}

struct FileRec {
    baseline: Body,
    latest: Body,
    broken: bool,
    additions: Option<usize>,
    deletions: Option<usize>,
    version: u64,
    visible: bool,
    precise: bool,
    diff_ready: bool,
}

struct Pending {
    origin: Option<OpKey>,
    path: String,
    absolute: PathBuf,
    before: RawSnap,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct OpKey {
    executor: String,
    turn: String,
    call: String,
    path: String,
}

struct DiffJob {
    path: String,
    version: u64,
    before: String,
    after: String,
}

enum RawSnap {
    Absent,
    Bytes(Vec<u8>),
    Digest { len: u64, sha256: [u8; 32] },
    Unreadable,
}

#[derive(Clone)]
enum Body {
    Absent,
    Text(String),
    Digest { len: u64, sha256: String },
    Unreadable,
}

#[derive(Serialize, Deserialize)]
struct EncodedLedger {
    schema: u32,
    parent_session_id: String,
    cwd: String,
    revision: u64,
    files: Vec<EncodedFile>,
    pending: Vec<EncodedPending>,
    completed: Vec<EncodedOp>,
}

#[derive(Serialize, Deserialize)]
struct EncodedFile {
    path: String,
    baseline: EncodedBody,
    latest: EncodedBody,
    continuity: String,
    additions: Option<usize>,
    deletions: Option<usize>,
    version: u64,
    visible: bool,
    precise: bool,
    diff_ready: bool,
}

#[derive(Serialize, Deserialize)]
struct EncodedPending {
    token: u64,
    path: String,
    executor_session_id: Option<String>,
    turn_id: Option<String>,
    call_id: Option<String>,
    before: EncodedBody,
}

#[derive(Serialize, Deserialize)]
struct EncodedOp {
    executor_session_id: String,
    turn_id: String,
    call_id: String,
    path: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
enum EncodedBody {
    Absent,
    Text {
        text: String,
    },
    Digest {
        exists: bool,
        len: u64,
        sha256: String,
    },
    Unreadable,
}

impl ChangesLedger {
    pub fn new(parent_session_id: String, cwd: PathBuf) -> Arc<Self> {
        Self::boot(parent_session_id, cwd, Inner::default())
    }

    pub fn snapshot(&self) -> SessionChangesSnapshot {
        self.lock().view(&self.parent_session_id)
    }

    pub fn encode(&self) -> Result<Vec<u8>, ChangesError> {
        let encoded = self.lock().encode(&self.parent_session_id, &self.cwd_canon);
        serde_json::to_vec(&encoded).map_err(|_| ChangesError::Invalid)
    }

    pub fn restore(
        parent_session_id: &str,
        cwd: &Path,
        bytes: &[u8],
    ) -> Result<Arc<Self>, ChangesError> {
        let encoded: EncodedLedger =
            serde_json::from_slice(bytes).map_err(|_| ChangesError::Invalid)?;
        if encoded.schema != SCHEMA {
            return Err(ChangesError::Schema);
        }
        if encoded.parent_session_id != parent_session_id {
            return Err(ChangesError::Identity);
        }
        let cwd_canon = canonical_cwd(cwd);
        if encoded.cwd != path_key(&cwd_canon) {
            return Err(ChangesError::Workspace);
        }
        let mut inner = Inner::default();
        inner.revision = encoded.revision;
        for file in encoded.files {
            if !valid_rel(&file.path) || inner.files.contains_key(&file.path) {
                return Err(ChangesError::Path);
            }
            let broken = match file.continuity.as_str() {
                "intact" => false,
                "broken" => true,
                _ => return Err(ChangesError::Invalid),
            };
            let baseline = decode_body(file.baseline, &mut inner.text_bytes)?;
            let latest = decode_body(file.latest, &mut inner.text_bytes)?;
            let precise = file.precise
                && !broken
                && diff_text(&baseline).is_some()
                && diff_text(&latest).is_some();
            let diff_ready =
                precise && file.diff_ready && file.additions.is_some() && file.deletions.is_some();
            if file.visible && precise && !diff_ready {
                if let (Some(before), Some(after)) = (diff_text(&baseline), diff_text(&latest)) {
                    inner.jobs.push_back(DiffJob {
                        path: file.path.clone(),
                        version: file.version,
                        before,
                        after,
                    });
                }
            }
            inner.files.insert(
                file.path,
                FileRec {
                    baseline,
                    latest,
                    broken,
                    additions: if diff_ready { file.additions } else { None },
                    deletions: if diff_ready { file.deletions } else { None },
                    version: file.version,
                    visible: file.visible,
                    precise,
                    diff_ready,
                },
            );
        }
        for pending in encoded.pending {
            if !valid_rel(&pending.path) {
                return Err(ChangesError::Path);
            }
            let before = decode_body(pending.before, &mut inner.text_bytes)?;
            let origin = match (
                pending.executor_session_id,
                pending.turn_id,
                pending.call_id,
            ) {
                (Some(executor), Some(turn), Some(call)) => Some(OpKey {
                    executor,
                    turn,
                    call,
                    path: pending.path.clone(),
                }),
                (None, None, None) => None,
                _ => return Err(ChangesError::Invalid),
            };
            if inner.files.contains_key(&pending.path) {
                let path = pending.path.clone();
                inner.pending.insert(
                    pending.token,
                    Pending {
                        origin,
                        path: path.clone(),
                        absolute: cwd_canon.join(&path),
                        before: body_to_raw(&before),
                    },
                );
            } else {
                inner.files.insert(
                    pending.path.clone(),
                    FileRec {
                        baseline: before,
                        latest: Body::Unreadable,
                        broken: true,
                        additions: None,
                        deletions: None,
                        version: 1,
                        visible: true,
                        precise: false,
                        diff_ready: false,
                    },
                );
            }
        }
        for op in encoded.completed {
            if !valid_rel(&op.path) {
                return Err(ChangesError::Path);
            }
            inner.completed.insert(OpKey {
                executor: op.executor_session_id,
                turn: op.turn_id,
                call: op.call_id,
                path: op.path,
            });
        }
        let ledger = Self::boot(parent_session_id.to_string(), cwd.to_path_buf(), inner);
        ledger.work.notify_one();
        Ok(ledger)
    }

    pub fn subscribe_display(&self) -> mpsc::UnboundedReceiver<SessionChangesSnapshot> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.lock().display.push(tx);
        rx
    }

    fn boot(parent_session_id: String, cwd: PathBuf, inner: Inner) -> Arc<Self> {
        let ledger = Arc::new(Self {
            parent_session_id,
            cwd_lex: lexical(&cwd),
            cwd_canon: canonical_cwd(&cwd),
            inner: Mutex::new(inner),
            work: Arc::new(Notify::new()),
        });
        spawn_worker(&ledger);
        ledger
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn has_pending_diff(&self) -> bool {
        let inner = self.lock();
        inner.inflight > 0 || !inner.jobs.is_empty()
    }

    #[cfg(test)]
    fn version_of(&self, path: &str) -> Option<u64> {
        self.lock().files.get(path).map(|file| file.version)
    }

    #[cfg(test)]
    fn finish_diff(&self, path: &str, version: u64, added: usize, removed: usize) {
        let mut inner = self.lock();
        if !apply_diff(&mut inner, path, version, added, removed) {
            return;
        }
        inner.revision = inner.revision.saturating_add(1);
        publish(&mut inner, &self.parent_session_id);
    }

    fn enqueue(&self, job: DiffJob) {
        self.lock().jobs.push_back(job);
        self.work.notify_one();
    }

    fn complete_job(&self, job: DiffJob, added: usize, removed: usize) {
        let mut inner = self.lock();
        if apply_diff(&mut inner, &job.path, job.version, added, removed) {
            inner.revision = inner.revision.saturating_add(1);
            publish(&mut inner, &self.parent_session_id);
        }
        inner.inflight = inner.inflight.saturating_sub(1);
    }
}

#[async_trait]
impl FileChangeObserver for ChangesLedger {
    async fn before_write(&self, ctx: &ToolContext, path: &Path) -> Option<FileChangeToken> {
        let rel = relative_path(&self.cwd_lex, &self.cwd_canon, path)?;
        let origin = ctx.change_call.as_ref().map(|call| OpKey {
            executor: call.executor_session_id.clone(),
            turn: call.turn_id.clone(),
            call: call.call_id.clone(),
            path: rel.clone(),
        });
        {
            let inner = self.lock();
            if let Some(origin) = &origin {
                if inner.completed.contains(origin) || inner.inflight_ops.contains(origin) {
                    return None;
                }
            }
        }
        let before = read_snap(ctx, path);
        let mut inner = self.lock();
        if let Some(origin) = &origin {
            if inner.completed.contains(origin) || inner.inflight_ops.contains(origin) {
                return None;
            }
            inner.inflight_ops.insert(origin.clone());
        }
        let token = FileChangeToken::fresh();
        inner.pending.insert(
            token.raw(),
            Pending {
                origin,
                path: rel,
                absolute: path.to_path_buf(),
                before,
            },
        );
        Some(token)
    }

    async fn after_write(&self, ctx: &ToolContext, token: FileChangeToken, write_ok: bool) {
        let pending = self.lock().pending.remove(&token.raw());
        let Some(pending) = pending else {
            return;
        };
        let after = read_snap(ctx, &pending.absolute);
        let job = {
            let mut inner = self.lock();
            if let Some(origin) = pending.origin.clone() {
                inner.inflight_ops.remove(&origin);
                inner.completed.insert(origin);
            }
            if !should_record(&pending.before, &after, write_ok) {
                None
            } else {
                let job = record(&mut inner, pending, after);
                inner.revision = inner.revision.saturating_add(1);
                publish(&mut inner, &self.parent_session_id);
                job
            }
        };
        if let Some(job) = job {
            self.enqueue(job);
        }
    }
}

fn spawn_worker(ledger: &Arc<ChangesLedger>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let weak: Weak<ChangesLedger> = Arc::downgrade(ledger);
    tokio::spawn(async move { diff_worker(weak).await });
}

async fn diff_worker(weak: Weak<ChangesLedger>) {
    loop {
        let Some(ledger) = weak.upgrade() else {
            return;
        };
        let job = {
            let mut inner = ledger.lock();
            if let Some(job) = inner.jobs.pop_front() {
                inner.inflight += 1;
                Some(job)
            } else {
                None
            }
        };
        if let Some(job) = job {
            let (added, removed) = text_line_delta(&job.before, &job.after);
            ledger.complete_job(job, added, removed);
            continue;
        }
        let work = Arc::clone(&ledger.work);
        drop(ledger);
        work.notified().await;
    }
}

fn should_record(before: &RawSnap, after: &RawSnap, write_ok: bool) -> bool {
    if matches!(before, RawSnap::Unreadable) || matches!(after, RawSnap::Unreadable) {
        return write_ok;
    }
    !snaps_equal(before, after)
}

fn record(inner: &mut Inner, pending: Pending, after: RawSnap) -> Option<DiffJob> {
    let path = pending.path.clone();
    let (mut file, zero) = if let Some(mut file) = inner.files.remove(&path) {
        let zero = raw_matches(&after, &file.baseline);
        if !raw_matches(&pending.before, &file.latest) {
            file.broken = true;
        }
        release_body(&mut inner.text_bytes, &file.latest);
        file.latest = store_raw(&mut inner.text_bytes, &after);
        file.version = file.version.saturating_add(1);
        (file, zero)
    } else {
        let baseline = store_raw(&mut inner.text_bytes, &pending.before);
        let latest = store_raw(&mut inner.text_bytes, &after);
        let zero = raw_matches(&after, &baseline);
        (
            FileRec {
                baseline,
                latest,
                broken: false,
                additions: None,
                deletions: None,
                version: 1,
                visible: false,
                precise: false,
                diff_ready: false,
            },
            zero,
        )
    };
    let texts = apply_visibility(&mut file, zero);
    let version = file.version;
    inner.jobs.retain(|job| job.path != path);
    inner.files.insert(path.clone(), file);
    texts.map(|(before, after_text)| DiffJob {
        path,
        version,
        before,
        after: after_text,
    })
}

fn apply_visibility(file: &mut FileRec, zero: bool) -> Option<(String, String)> {
    file.additions = None;
    file.deletions = None;
    file.diff_ready = false;
    if zero {
        file.visible = false;
        file.precise = !file.broken;
        return None;
    }
    file.visible = true;
    if file.broken {
        file.precise = false;
        return None;
    }
    match (diff_text(&file.baseline), diff_text(&file.latest)) {
        (Some(before), Some(after)) => {
            file.precise = true;
            Some((before, after))
        }
        _ => {
            file.precise = false;
            None
        }
    }
}

fn apply_diff(inner: &mut Inner, path: &str, version: u64, added: usize, removed: usize) -> bool {
    let Some(file) = inner.files.get_mut(path) else {
        return false;
    };
    if file.version != version || !file.precise || !file.visible {
        return false;
    }
    file.additions = Some(added);
    file.deletions = Some(removed);
    file.diff_ready = true;
    true
}

fn publish(inner: &mut Inner, parent_session_id: &str) {
    let snap = inner.view(parent_session_id);
    inner.display.retain(|tx| tx.send(snap.clone()).is_ok());
}

impl Inner {
    fn view(&self, parent_session_id: &str) -> SessionChangesSnapshot {
        let mut files = Vec::new();
        for (path, file) in &self.files {
            if !file.visible {
                continue;
            }
            let (status, additions, deletions) = if !file.precise || !file.diff_ready {
                (FileChangeStatus::Unknown, None, None)
            } else {
                let status = match (&file.baseline, &file.latest) {
                    (Body::Absent, Body::Absent) => FileChangeStatus::Unknown,
                    (Body::Absent, _) => FileChangeStatus::Added,
                    (_, Body::Absent) => FileChangeStatus::Deleted,
                    (Body::Text(_), Body::Text(_)) => FileChangeStatus::Modified,
                    _ => FileChangeStatus::Unknown,
                };
                if status == FileChangeStatus::Unknown {
                    (status, None, None)
                } else {
                    (status, file.additions, file.deletions)
                }
            };
            files.push(tools::FileChangeSnapshot {
                path: path.clone(),
                status,
                additions,
                deletions,
            });
        }
        SessionChangesSnapshot {
            parent_session_id: parent_session_id.to_string(),
            revision: self.revision,
            availability: ChangesAvailability::Ready,
            durable: false,
            files,
        }
    }

    fn encode(&self, parent_session_id: &str, cwd_canon: &Path) -> EncodedLedger {
        let files = self
            .files
            .iter()
            .map(|(path, file)| EncodedFile {
                path: path.clone(),
                baseline: encode_body(&file.baseline),
                latest: encode_body(&file.latest),
                continuity: if file.broken {
                    "broken".to_string()
                } else {
                    "intact".to_string()
                },
                additions: file.additions,
                deletions: file.deletions,
                version: file.version,
                visible: file.visible,
                precise: file.precise,
                diff_ready: file.diff_ready,
            })
            .collect();
        let pending = self
            .pending
            .iter()
            .map(|(token, pending)| EncodedPending {
                token: *token,
                path: pending.path.clone(),
                executor_session_id: pending.origin.as_ref().map(|key| key.executor.clone()),
                turn_id: pending.origin.as_ref().map(|key| key.turn.clone()),
                call_id: pending.origin.as_ref().map(|key| key.call.clone()),
                before: encode_raw(&pending.before),
            })
            .collect();
        let completed = self
            .completed
            .iter()
            .map(|key| EncodedOp {
                executor_session_id: key.executor.clone(),
                turn_id: key.turn.clone(),
                call_id: key.call.clone(),
                path: key.path.clone(),
            })
            .collect();
        EncodedLedger {
            schema: SCHEMA,
            parent_session_id: parent_session_id.to_string(),
            cwd: path_key(cwd_canon),
            revision: self.revision,
            files,
            pending,
            completed,
        }
    }
}

fn body_to_raw(body: &Body) -> RawSnap {
    match body {
        Body::Absent => RawSnap::Absent,
        Body::Unreadable => RawSnap::Unreadable,
        Body::Text(text) => RawSnap::Bytes(text.as_bytes().to_vec()),
        Body::Digest { len, sha256 } => RawSnap::Digest {
            len: *len,
            sha256: parse_sha(sha256).unwrap_or([0; 32]),
        },
    }
}

fn decode_body(body: EncodedBody, text_bytes: &mut usize) -> Result<Body, ChangesError> {
    match body {
        EncodedBody::Absent => Ok(Body::Absent),
        EncodedBody::Unreadable => Ok(Body::Unreadable),
        EncodedBody::Text { text } => {
            if text.len() > VERSION_BUDGET || text_bytes.saturating_add(text.len()) > LEDGER_BUDGET
            {
                return Err(ChangesError::Budget);
            }
            *text_bytes += text.len();
            Ok(Body::Text(text))
        }
        EncodedBody::Digest { sha256, len, .. } => {
            if parse_sha(&sha256).is_none() {
                return Err(ChangesError::Invalid);
            }
            Ok(Body::Digest { len, sha256 })
        }
    }
}

fn encode_body(body: &Body) -> EncodedBody {
    match body {
        Body::Absent => EncodedBody::Absent,
        Body::Unreadable => EncodedBody::Unreadable,
        Body::Text(text) => EncodedBody::Text { text: text.clone() },
        Body::Digest { len, sha256 } => EncodedBody::Digest {
            exists: true,
            len: *len,
            sha256: sha256.clone(),
        },
    }
}

fn encode_raw(raw: &RawSnap) -> EncodedBody {
    encode_body(&store_raw(&mut 0, raw))
}

fn store_raw(text_bytes: &mut usize, raw: &RawSnap) -> Body {
    match raw {
        RawSnap::Absent => Body::Absent,
        RawSnap::Unreadable => Body::Unreadable,
        RawSnap::Digest { len, sha256 } => Body::Digest {
            len: *len,
            sha256: hex_encode(sha256),
        },
        RawSnap::Bytes(bytes) => {
            if bytes.len() > VERSION_BUDGET
                || !is_text(bytes)
                || text_bytes.saturating_add(bytes.len()) > LEDGER_BUDGET
            {
                return Body::Digest {
                    len: bytes.len() as u64,
                    sha256: hex_encode(&sha256_bytes(bytes)),
                };
            }
            let Ok(text) = String::from_utf8(bytes.clone()) else {
                return Body::Digest {
                    len: bytes.len() as u64,
                    sha256: hex_encode(&sha256_bytes(bytes)),
                };
            };
            *text_bytes += text.len();
            Body::Text(text)
        }
    }
}

fn release_body(text_bytes: &mut usize, body: &Body) {
    if let Body::Text(text) = body {
        *text_bytes = text_bytes.saturating_sub(text.len());
    }
}

fn diff_text(body: &Body) -> Option<String> {
    match body {
        Body::Absent => Some(String::new()),
        Body::Text(text) => Some(text.clone()),
        Body::Digest { .. } | Body::Unreadable => None,
    }
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

fn read_snap(ctx: &ToolContext, path: &Path) -> RawSnap {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => RawSnap::Absent,
        Err(_) => RawSnap::Unreadable,
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => RawSnap::Unreadable,
        Ok(_) => match ctx.open_guarded(path) {
            Ok(file) => read_limited(file),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => RawSnap::Absent,
            Err(_) => RawSnap::Unreadable,
        },
    }
}

fn read_limited(mut file: std::fs::File) -> RawSnap {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return RawSnap::Unreadable,
        };
        if buf.len() + read > VERSION_BUDGET {
            let mut hasher = Sha256::new();
            hasher.update(&buf);
            hasher.update(&chunk[..read]);
            let mut len = (buf.len() + read) as u64;
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        hasher.update(&chunk[..n]);
                        len += n as u64;
                    }
                    Err(_) => return RawSnap::Unreadable,
                }
            }
            return RawSnap::Digest {
                len,
                sha256: hasher.finalize().into(),
            };
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    RawSnap::Bytes(buf)
}

fn snaps_equal(left: &RawSnap, right: &RawSnap) -> bool {
    match (left, right) {
        (RawSnap::Absent, RawSnap::Absent) => true,
        (RawSnap::Bytes(left), RawSnap::Bytes(right)) => left == right,
        (
            RawSnap::Digest {
                len: left_len,
                sha256: left_hash,
            },
            RawSnap::Digest {
                len: right_len,
                sha256: right_hash,
            },
        ) => left_len == right_len && left_hash == right_hash,
        (RawSnap::Bytes(bytes), RawSnap::Digest { len, sha256 })
        | (RawSnap::Digest { len, sha256 }, RawSnap::Bytes(bytes)) => {
            bytes.len() as u64 == *len && sha256_bytes(bytes) == *sha256
        }
        _ => false,
    }
}

fn raw_matches(raw: &RawSnap, body: &Body) -> bool {
    match (raw, body) {
        (RawSnap::Absent, Body::Absent) => true,
        (RawSnap::Bytes(bytes), Body::Text(text)) => bytes.as_slice() == text.as_bytes(),
        (RawSnap::Bytes(bytes), Body::Digest { len, sha256 }) => {
            bytes.len() as u64 == *len && hex_encode(&sha256_bytes(bytes)) == *sha256
        }
        (
            RawSnap::Digest { len, sha256 },
            Body::Digest {
                len: stored,
                sha256: hex,
            },
        ) => len == stored && hex_encode(sha256) == *hex,
        (RawSnap::Digest { len, sha256 }, Body::Text(text)) => {
            text.len() as u64 == *len
                && hex_encode(sha256) == hex_encode(&sha256_bytes(text.as_bytes()))
        }
        _ => false,
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn parse_sha(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        let hi = hex_value(text.as_bytes().get(index * 2).copied()?)?;
        let lo = hex_value(text.as_bytes().get(index * 2 + 1).copied()?)?;
        *byte = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn relative_path(cwd_lex: &Path, cwd_canon: &Path, path: &Path) -> Option<String> {
    let lex = lexical(path);
    if let Some(parts) = parts_under(&lex, cwd_lex) {
        if walk_regular(cwd_lex, &parts) {
            return Some(parts.join("/"));
        }
        return None;
    }
    if let Some(parts) = parts_under(&lex, cwd_canon) {
        if walk_regular(cwd_canon, &parts) {
            return Some(parts.join("/"));
        }
        return None;
    }
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    if !canon_parent.starts_with(cwd_canon) {
        return None;
    }
    let mut parts = parts_under(&canon_parent, cwd_canon)?;
    let name = path.file_name()?.to_str()?.to_string();
    if !valid_part(&name) {
        return None;
    }
    parts.push(name);
    if !walk_regular(cwd_canon, &parts) {
        return None;
    }
    Some(parts.join("/"))
}

fn parts_under(path: &Path, root: &Path) -> Option<Vec<String>> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let name = name.to_str()?.to_string();
        if !valid_part(&name) {
            return None;
        }
        parts.push(name);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn walk_regular(root: &Path, parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let mut cursor = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        cursor.push(part);
        let last = index + 1 == parts.len();
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            Ok(meta) if !last && !meta.is_dir() => return false,
            Ok(meta) if last && !meta.is_file() => return false,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return parts[index..].iter().all(|part| valid_part(part));
            }
            Err(_) => return false,
        }
    }
    true
}

fn valid_rel(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return false;
    }
    let mut any = false;
    for part in path.split('/') {
        if !valid_part(part) {
            return false;
        }
        any = true;
    }
    any
}

fn valid_part(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".." && part != ".git"
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| lexical(cwd))
}

fn lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                _ => stack.push(component),
            },
            other => stack.push(other),
        }
    }
    stack
        .iter()
        .map(|component| component.as_os_str())
        .collect()
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;
    use tools::{
        FileChangeCall, FileChangeObserver, FileChangeStatus, SessionChangesSnapshot, ToolContext,
    };

    use super::ChangesLedger;

    fn call(executor: &str, turn: &str, id: &str) -> FileChangeCall {
        FileChangeCall {
            executor_session_id: executor.to_string(),
            turn_id: turn.to_string(),
            call_id: id.to_string(),
        }
    }

    fn context(dir: &Path, ledger: &Arc<ChangesLedger>, origin: &FileChangeCall) -> ToolContext {
        ToolContext::new(dir.to_path_buf(), CancellationToken::new())
            .with_change_call(origin.clone())
            .with_changes(Arc::clone(ledger) as Arc<dyn FileChangeObserver>)
    }

    async fn commit(
        ledger: &Arc<ChangesLedger>,
        dir: &Path,
        rel: &str,
        next: &str,
        origin: FileChangeCall,
    ) -> bool {
        let path = dir.join(rel);
        let ctx = context(dir, ledger, &origin);
        let token = ledger.before_write(&ctx, &path).await;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, next).unwrap();
        let Some(token) = token else {
            return false;
        };
        ledger.after_write(&ctx, token, true).await;
        true
    }

    async fn settled(ledger: &ChangesLedger) -> SessionChangesSnapshot {
        let start = tokio::time::Instant::now();
        loop {
            if !ledger.has_pending_diff() {
                return ledger.snapshot();
            }
            if start.elapsed() > Duration::from_secs(5) {
                panic!("diff did not settle: {:?}", ledger.snapshot());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn file<'a>(snap: &'a SessionChangesSnapshot, path: &str) -> &'a tools::FileChangeSnapshot {
        snap.files
            .iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("missing {path} in {snap:?}"))
    }

    #[tokio::test]
    async fn session_changes_net_diff_uses_the_first_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-1".into(), dir.path().to_path_buf());
        let mut events = ledger.subscribe_display();
        let base: String = (1..=10).map(|n| format!("base {n}\n")).collect();
        std::fs::write(dir.path().join("ten.txt"), &base).unwrap();
        let mut added = base.clone();
        added.push_str("session a\nsession b\n");
        assert!(
            commit(
                &ledger,
                dir.path(),
                "ten.txt",
                &added,
                call("parent-1", "t1", "c1")
            )
            .await,
            "confirmed write must be observed"
        );
        let snap = settled(&ledger).await;
        let ten = file(&snap, "ten.txt");
        assert_eq!(ten.status, FileChangeStatus::Modified);
        assert_eq!(ten.additions, Some(2));
        assert_eq!(ten.deletions, Some(0));
        assert_eq!(snap.totals(), Some((2, 0)));

        std::fs::write(dir.path().join("seq.txt"), "A\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "seq.txt",
                "B\n",
                call("parent-1", "t1", "c2")
            )
            .await
        );
        assert!(
            commit(
                &ledger,
                dir.path(),
                "seq.txt",
                "C\n",
                call("parent-1", "t2", "c3")
            )
            .await
        );
        let snap = settled(&ledger).await;
        let seq = file(&snap, "seq.txt");
        assert_eq!(seq.status, FileChangeStatus::Modified);
        assert_eq!(seq.additions, Some(1));
        assert_eq!(seq.deletions, Some(1));
        assert_eq!(file(&snap, "ten.txt").additions, Some(2));
        assert_eq!(snap.totals(), Some((3, 1)));
        assert_eq!(snap.files[0].path, "seq.txt");
        assert_eq!(snap.files[1].path, "ten.txt");

        let mut last = None;
        while let Ok(event) = events.try_recv() {
            assert!(event
                .files
                .iter()
                .all(|item| item.path.chars().count() < 4096));
            last = Some(event);
        }
        assert_eq!(last.as_ref(), Some(&snap));
    }

    #[tokio::test]
    async fn session_changes_zero_net_keeps_the_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-z".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("keep.txt"), "A\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "keep.txt",
                "B\n",
                call("parent-z", "t1", "c1")
            )
            .await
        );
        assert!(
            commit(
                &ledger,
                dir.path(),
                "keep.txt",
                "A\n",
                call("parent-z", "t2", "c2")
            )
            .await
        );
        let hidden = settled(&ledger).await;
        assert!(
            hidden.files.is_empty(),
            "net zero removes the visible row: {hidden:?}"
        );
        assert_eq!(hidden.totals(), Some((0, 0)));

        std::fs::write(dir.path().join("nl.txt"), "hello").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "nl.txt",
                "hello\n",
                call("parent-z", "t3", "c3")
            )
            .await
        );
        let nl = settled(&ledger).await;
        let row = file(&nl, "nl.txt");
        assert_eq!(row.status, FileChangeStatus::Modified);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(1));

        assert!(
            commit(
                &ledger,
                dir.path(),
                "empty.txt",
                "",
                call("parent-z", "t4", "c4")
            )
            .await
        );
        let empty = settled(&ledger).await;
        let row = file(&empty, "empty.txt");
        assert_eq!(row.status, FileChangeStatus::Added);
        assert_eq!(row.additions, Some(0));
        assert_eq!(row.deletions, Some(0));

        let bytes = ledger.encode().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["schema"], 1);
        assert_eq!(value["parent_session_id"], "parent-z");
        assert!(value["files"].as_array().unwrap().iter().any(|file| {
            file["path"] == "keep.txt" && file["baseline"].to_string().contains("A\\n")
        }));
        std::fs::write(dir.path().join("keep.txt"), "Z\n").unwrap();
        let restored = ChangesLedger::restore("parent-z", dir.path(), &bytes).unwrap();
        assert!(
            commit(
                &restored,
                dir.path(),
                "keep.txt",
                "C\n",
                call("parent-z", "t5", "c5")
            )
            .await
        );
        let again = settled(&restored).await;
        let row = file(&again, "keep.txt");
        assert_eq!(row.status, FileChangeStatus::Unknown);
        assert_eq!(row.additions, None);
        assert_eq!(row.deletions, None);

        let mut wrong_id = value.clone();
        wrong_id["parent_session_id"] = serde_json::json!("other");
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&wrong_id).unwrap()
            ),
            Err(super::ChangesError::Identity)
        ));
        let mut bad_schema = value.clone();
        bad_schema["schema"] = serde_json::json!(99);
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&bad_schema).unwrap()
            ),
            Err(super::ChangesError::Schema)
        ));
        let mut bad_cwd = value.clone();
        bad_cwd["cwd"] = serde_json::json!("/not/the/workspace");
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&bad_cwd).unwrap()
            ),
            Err(super::ChangesError::Workspace)
        ));
        let mut bad_path = value.clone();
        bad_path["files"][0]["path"] = serde_json::json!("../escape.txt");
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&bad_path).unwrap()
            ),
            Err(super::ChangesError::Path)
        ));
    }

    #[tokio::test]
    async fn session_changes_marks_a_broken_chain_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-b".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("chain.txt"), "A\n").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "one\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "chain.txt",
                "B\n",
                call("parent-b", "t1", "c1")
            )
            .await
        );
        assert!(
            commit(
                &ledger,
                dir.path(),
                "ok.txt",
                "one\ntwo\n",
                call("parent-b", "t1", "c2")
            )
            .await
        );
        std::fs::write(dir.path().join("chain.txt"), "Z\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "chain.txt",
                "C\n",
                call("parent-b", "t2", "c3")
            )
            .await
        );
        let snap = settled(&ledger).await;
        let broken = file(&snap, "chain.txt");
        assert_eq!(broken.status, FileChangeStatus::Unknown);
        assert_eq!(broken.additions, None);
        assert_eq!(broken.deletions, None);
        assert_ne!(broken.additions, Some(0));
        let known = file(&snap, "ok.txt");
        assert_eq!(known.status, FileChangeStatus::Modified);
        assert_eq!(known.additions, Some(1));
        assert_eq!(known.deletions, Some(0));
        assert_eq!(snap.totals(), None);

        let bytes = ledger.encode().unwrap();
        std::fs::write(dir.path().join("chain.txt"), "C\n").unwrap();
        let restored = ChangesLedger::restore("parent-b", dir.path(), &bytes).unwrap();
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "chain.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "chain.txt").additions, None);
        assert_eq!(file(&snap, "ok.txt").additions, Some(1));
        assert_eq!(snap.totals(), None);
        assert!(
            commit(
                &restored,
                dir.path(),
                "chain.txt",
                "D\n",
                call("parent-b", "t3", "c4")
            )
            .await
        );
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "chain.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "chain.txt").additions, None);
        assert_eq!(snap.totals(), None);
    }

    #[tokio::test]
    async fn session_changes_marks_over_budget_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-m".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("small.txt"), "a\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "small.txt",
                "a\nb\n",
                call("parent-m", "t1", "c1")
            )
            .await
        );
        let big = "x".repeat(1024 * 1024 + 1);
        std::fs::write(dir.path().join("big.txt"), "y\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "big.txt",
                &big,
                call("parent-m", "t1", "c2")
            )
            .await
        );
        let snap = settled(&ledger).await;
        let small = file(&snap, "small.txt");
        assert_eq!(small.additions, Some(1));
        assert_eq!(small.deletions, Some(0));
        let big_row = file(&snap, "big.txt");
        assert_eq!(big_row.status, FileChangeStatus::Unknown);
        assert_eq!(big_row.additions, None);
        assert_eq!(big_row.deletions, None);
        assert_eq!(snap.totals(), None);
        let bytes = ledger.encode().unwrap();
        let restored = ChangesLedger::restore("parent-m", dir.path(), &bytes).unwrap();
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "big.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "big.txt").additions, None);
        assert_eq!(file(&snap, "small.txt").additions, Some(1));
        assert_eq!(snap.totals(), None);

        let mut hostile: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        hostile["files"][0]["baseline"] = serde_json::json!({
            "kind": "Text",
            "text": "z".repeat(1024 * 1024 + 1)
        });
        assert!(matches!(
            ChangesLedger::restore(
                "parent-m",
                dir.path(),
                &serde_json::to_vec(&hostile).unwrap()
            ),
            Err(super::ChangesError::Budget)
        ));

        let wide = tempfile::tempdir().unwrap();
        let wide_ledger = ChangesLedger::new("parent-w".into(), wide.path().to_path_buf());
        let chunk = "q".repeat(1024 * 1024);
        for index in 0..16 {
            let name = format!("f{index:02}.txt");
            assert!(
                commit(
                    &wide_ledger,
                    wide.path(),
                    &name,
                    &chunk,
                    call("parent-w", "t1", &name)
                )
                .await,
                "{name}"
            );
        }
        let under = settled(&wide_ledger).await;
        assert_eq!(under.files.len(), 16);
        assert!(
            under.totals().is_some(),
            "16 MiB of text is still exact: {under:?}"
        );
        std::fs::write(wide.path().join("overflow.txt"), "s\n").unwrap();
        assert!(
            commit(
                &wide_ledger,
                wide.path(),
                "overflow.txt",
                "t",
                call("parent-w", "t2", "over")
            )
            .await
        );
        let over = settled(&wide_ledger).await;
        assert_eq!(
            file(&over, "overflow.txt").status,
            FileChangeStatus::Unknown
        );
        assert_eq!(file(&over, "overflow.txt").additions, None);
        assert_eq!(file(&over, "f00.txt").additions, Some(1));
        assert_eq!(over.totals(), None);
    }

    #[tokio::test]
    async fn session_changes_ignores_stale_diff_results() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-s".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("n.txt"), "a\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "n.txt",
                "a\nb\n",
                call("parent-s", "t1", "c1")
            )
            .await
        );
        let first = settled(&ledger).await;
        assert_eq!(file(&first, "n.txt").additions, Some(1));
        assert_eq!(file(&first, "n.txt").deletions, Some(0));
        let version = ledger.version_of("n.txt").expect("confirmed version");
        assert!(
            commit(
                &ledger,
                dir.path(),
                "n.txt",
                "a\nb\nc\nd\n",
                call("parent-s", "t2", "c2")
            )
            .await
        );
        let second = settled(&ledger).await;
        assert_eq!(file(&second, "n.txt").additions, Some(3));
        assert_eq!(file(&second, "n.txt").deletions, Some(0));
        ledger.finish_diff("n.txt", version, 1, 0);
        let snap = ledger.snapshot();
        assert_eq!(file(&snap, "n.txt").additions, Some(3));
        assert_eq!(file(&snap, "n.txt").deletions, Some(0));
        assert_eq!(file(&snap, "n.txt").status, FileChangeStatus::Modified);
    }

    #[tokio::test]
    async fn session_changes_same_call_id_in_another_turn_is_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-c".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("f.txt"), "A\n").unwrap();
        let first = call("child-1", "turn-1", "shared");
        assert!(commit(&ledger, dir.path(), "f.txt", "B\n", first.clone()).await);
        let once = settled(&ledger).await;
        assert_eq!(file(&once, "f.txt").additions, Some(1));
        assert_eq!(file(&once, "f.txt").deletions, Some(1));
        let revision = once.revision;
        let ctx = context(dir.path(), &ledger, &first);
        assert!(ledger
            .before_write(&ctx, &dir.path().join("f.txt"))
            .await
            .is_none());
        let replayed = settled(&ledger).await;
        assert_eq!(replayed.revision, revision);
        assert_eq!(file(&replayed, "f.txt").additions, Some(1));

        assert!(
            commit(
                &ledger,
                dir.path(),
                "f.txt",
                "C\nD\n",
                call("child-1", "turn-2", "shared")
            )
            .await
        );
        let other_turn = settled(&ledger).await;
        assert_eq!(file(&other_turn, "f.txt").additions, Some(2));
        assert_eq!(file(&other_turn, "f.txt").deletions, Some(1));
        assert!(other_turn.revision > revision);

        assert!(
            commit(
                &ledger,
                dir.path(),
                "f.txt",
                "C\nD\nE\n",
                call("parent-c", "turn-2", "shared")
            )
            .await
        );
        let other_executor = settled(&ledger).await;
        assert_eq!(file(&other_executor, "f.txt").additions, Some(3));
        assert_eq!(file(&other_executor, "f.txt").deletions, Some(1));
    }
}
