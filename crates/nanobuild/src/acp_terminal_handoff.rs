//! A short-lived, single-use terminal-login handoff scoped to the launching client.
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;

const ARG: &str = "--_acp-terminal-handoff";
const TTL: u64 = 300;
const MAX_RECORDS: usize = 128;
const MAX_RECORD_BYTES: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ProcessIdentity {
    pid: i32,
    uid: u32,
    started: u64,
    started_subsec: u64,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u8,
    provider: String,
    config: PathBuf,
    issued_at: u64,
    issuer: ProcessIdentity,
    // Old records lack a connection owner and cannot authorize a new process.
    #[serde(default)]
    agent: Option<ProcessIdentity>,
    ready: bool,
}

pub(crate) struct TerminalHandoff {
    config: PathBuf,
    issued: Mutex<BTreeSet<String>>,
}

impl TerminalHandoff {
    pub(crate) fn new(config: PathBuf) -> Self {
        Self {
            config,
            issued: Mutex::new(BTreeSet::new()),
        }
    }

    fn root(config: &Path) -> Result<PathBuf, ()> {
        let parent = config.parent().ok_or(())?;
        fs::create_dir_all(parent).map_err(|_| ())?;
        let root = parent.join(".acp-terminal-auth");
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(()),
        }
        let metadata = fs::symlink_metadata(&root).map_err(|_| ())?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(());
        }
        Ok(root)
    }

    fn locked(config: &Path) -> Result<(PathBuf, File), ()> {
        let root = Self::root(config)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(root.join("lock"))
            .map_err(|_| ())?;
        private_file(&lock)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            let kind = std::io::Error::last_os_error().kind();
            if !matches!(
                kind,
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) || std::time::Instant::now() >= deadline
            {
                return Err(());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok((root, lock))
    }
}

fn private_file(file: &File) -> Result<(), ()> {
    let metadata = file.metadata().map_err(|_| ())?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(());
    }
    Ok(())
}

fn valid_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn random_token() -> Result<String, ()> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")
        .map_err(|_| ())?
        .read_exact(&mut bytes)
        .map_err(|_| ())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn now() -> Result<u64, ()> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ())?
        .as_secs())
}

fn valid_time(record: &Record, time: u64) -> bool {
    time >= record.issued_at && time - record.issued_at <= TTL
}

fn read_record(path: &Path) -> Result<Record, ()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| ())?;
    private_file(&file)?;
    if file.metadata().map_err(|_| ())?.len() > MAX_RECORD_BYTES {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(());
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

fn write_record(path: &Path, record: &Record, create: bool) -> Result<(), ()> {
    let bytes = serde_json::to_vec(record).map_err(|_| ())?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(());
    }
    if create {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|_| ())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| ())?;
        return Ok(());
    }
    let temporary = path.with_file_name(format!(".tmp-{}", random_token()?));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|_| ())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| ())?;
        fs::rename(&temporary, path).map_err(|_| ())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn list_records(root: &Path, time: u64) -> Result<Vec<String>, ()> {
    let mut tokens = Vec::new();
    for (index, item) in fs::read_dir(root).map_err(|_| ())?.enumerate() {
        // Reject an overfull directory rather than scanning or retaining it without a bound.
        if index >= MAX_RECORDS * 2 + 2 {
            return Err(());
        }
        let item = item.map_err(|_| ())?;
        let Some(token) = item.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_token(&token) {
            continue;
        }
        match read_record(&item.path()) {
            Ok(record) if valid_time(&record, time) => tokens.push(token),
            Ok(_) => {
                fs::remove_file(item.path()).map_err(|_| ())?;
            }
            Err(_) => return Err(()),
        }
    }
    tokens.sort_unstable();
    Ok(tokens)
}

fn version(flavor: acp::ProtocolFlavor) -> u8 {
    match flavor {
        acp::ProtocolFlavor::V1 => 1,
        acp::ProtocolFlavor::V2 => 2,
    }
}

impl acp::TerminalAuthHandoff for TerminalHandoff {
    fn issue(&self, provider: &str, flavor: acp::ProtocolFlavor) -> Option<Vec<String>> {
        let issuer = parent_identity()?;
        let agent = process_identity(unsafe { libc::getpid() })?;
        let issued_at = now().ok()?;
        let (root, _lock) = Self::locked(&self.config).ok()?;
        if list_records(&root, issued_at).ok()?.len() >= MAX_RECORDS {
            return None;
        }
        let token = random_token().ok()?;
        let record = Record {
            version: version(flavor),
            provider: provider.to_string(),
            config: self.config.clone(),
            issued_at,
            issuer,
            agent: Some(agent),
            ready: false,
        };
        write_record(&root.join(&token), &record, true).ok()?;
        match self.issued.lock() {
            Ok(mut issued) => {
                issued.insert(token.clone());
            }
            Err(_) => {
                let _ = fs::remove_file(root.join(&token));
                return None;
            }
        }
        Some(vec![ARG.into(), token])
    }

    fn claim(
        &self,
        provider: &str,
        flavor: acp::ProtocolFlavor,
    ) -> Result<bool, acp::TerminalAuthHandoffError> {
        (|| -> Result<bool, ()> {
            let issuer = parent_identity().ok_or(())?;
            let time = now()?;
            let (root, _lock) = Self::locked(&self.config)?;
            let mut issued = self.issued.lock().map_err(|_| ())?;
            for token in list_records(&root, time)? {
                let path = root.join(&token);
                let record = read_record(&path)?;
                let owned = issued.contains(&token);
                let prior_owner_gone = record
                    .agent
                    .as_ref()
                    .is_some_and(|owner| !agent_alive(owner));
                if record.ready
                    && record.config == self.config
                    && record.provider == provider
                    && record.version == version(flavor)
                    && record.issuer == issuer
                    && (owned || prior_owner_gone)
                {
                    fs::remove_file(path).map_err(|_| ())?;
                    issued.remove(&token);
                    return Ok(true);
                }
            }
            Ok(false)
        })()
        .map_err(|_| acp::TerminalAuthHandoffError)
    }

    fn claim_issued(
        &self,
        provider: &str,
        flavor: acp::ProtocolFlavor,
    ) -> Result<bool, acp::TerminalAuthHandoffError> {
        (|| -> Result<bool, ()> {
            if self.issued.lock().map_err(|_| ())?.is_empty() {
                return Ok(false);
            }
            let issuer = parent_identity().ok_or(())?;
            let agent = process_identity(unsafe { libc::getpid() }).ok_or(())?;
            let time = now()?;
            let (root, _lock) = Self::locked(&self.config)?;
            let mut issued = self.issued.lock().map_err(|_| ())?;
            for token in issued.clone() {
                let path = root.join(&token);
                if !path.exists() {
                    issued.remove(&token);
                    continue;
                }
                let record = read_record(&path)?;
                if !valid_time(&record, time) {
                    fs::remove_file(path).map_err(|_| ())?;
                    issued.remove(&token);
                    continue;
                }
                if record.ready
                    && record.config == self.config
                    && record.provider == provider
                    && record.version == version(flavor)
                    && record.issuer == issuer
                    && record.agent.as_ref() == Some(&agent)
                {
                    fs::remove_file(path).map_err(|_| ())?;
                    issued.remove(&token);
                    return Ok(true);
                }
            }
            Ok(false)
        })()
        .map_err(|_| acp::TerminalAuthHandoffError)
    }

    fn revoke(&self) -> Result<(), acp::TerminalAuthHandoffError> {
        (|| -> Result<(), ()> {
            let (root, _lock) = Self::locked(&self.config)?;
            let mut issued = self.issued.lock().map_err(|_| ())?;
            for token in issued.iter() {
                match fs::remove_file(root.join(token)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(()),
                }
            }
            issued.clear();
            Ok(())
        })()
        .map_err(|_| acp::TerminalAuthHandoffError)
    }
}

pub(crate) fn validate_pending(config: &Path, provider: &str, token: &str) -> Result<(), ()> {
    if !valid_token(token) {
        return Err(());
    }
    let (root, _lock) = TerminalHandoff::locked(config)?;
    let record = read_record(&root.join(token))?;
    if record.ready
        || record.config != config
        || record.provider != provider
        || !valid_time(&record, now()?)
        || process_identity(record.issuer.pid).as_ref() != Some(&record.issuer)
    {
        return Err(());
    }
    Ok(())
}

pub(crate) fn complete(config: &Path, provider: &str, token: &str) -> Result<(), ()> {
    if !valid_token(token) {
        return Err(());
    }
    let (root, _lock) = TerminalHandoff::locked(config)?;
    let path = root.join(token);
    let mut record = read_record(&path)?;
    if record.ready
        || record.config != config
        || record.provider != provider
        || !valid_time(&record, now()?)
        || process_identity(record.issuer.pid).as_ref() != Some(&record.issuer)
    {
        return Err(());
    }
    record.ready = true;
    write_record(&path, &record, false)
}

// If identity lookup fails, treat a PID that may still exist as live. Only
// a confirmed exit or a different start identity permits a reconnect claim.
fn agent_alive(owner: &ProcessIdentity) -> bool {
    if owner.pid <= 1 {
        return true;
    }
    if let Some(actual) = process_identity(owner.pid) {
        return actual == *owner;
    }
    let result = unsafe { libc::kill(owner.pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn parent_identity() -> Option<ProcessIdentity> {
    let identity = process_identity(unsafe { libc::getppid() })?;
    (identity.uid == unsafe { libc::geteuid() }).then_some(identity)
}

#[cfg(target_os = "linux")]
fn process_identity(pid: i32) -> Option<ProcessIdentity> {
    if pid <= 1 {
        return None;
    }
    let path = PathBuf::from(format!("/proc/{pid}"));
    let uid = fs::metadata(&path).ok()?.uid();
    let stat = fs::read_to_string(path.join("stat")).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let started = rest.split_whitespace().nth(19)?.parse().ok()?;
    Some(ProcessIdentity {
        pid,
        uid,
        started,
        started_subsec: 0,
    })
}

#[cfg(target_os = "macos")]
fn process_identity(pid: i32) -> Option<ProcessIdentity> {
    if pid <= 1 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info);
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            3,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size as i32,
        )
    };
    if read != size as i32 || info.pbi_pid != pid as u32 {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        uid: info.pbi_uid,
        started: info.pbi_start_tvsec,
        started_subsec: info.pbi_start_tvusec,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_identity(_pid: i32) -> Option<ProcessIdentity> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp::TerminalAuthHandoff;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::{Arc, Barrier};

    fn setup() -> (tempfile::TempDir, Arc<TerminalHandoff>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let flow = Arc::new(TerminalHandoff::new(config.clone()));
        (dir, flow, config)
    }
    fn issue(flow: &TerminalHandoff) -> String {
        let args = flow
            .issue("alpha", acp::ProtocolFlavor::V1)
            .expect("handoff available");
        assert_eq!(args[0], ARG);
        args[1].clone()
    }

    #[test]
    fn completion_is_one_use_and_scoped_to_provider_config_and_protocol() {
        let (_dir, flow, config) = setup();
        let token = issue(&flow);
        assert!(validate_pending(&config, "alpha", &token).is_ok());
        assert!(validate_pending(&config, "beta", &token).is_err());
        assert!(validate_pending(&config.with_file_name("other.toml"), "alpha", &token).is_err());
        complete(&config, "alpha", &token).unwrap();
        assert!(complete(&config, "alpha", &token).is_err());
        assert!(!flow.claim("beta", acp::ProtocolFlavor::V1).unwrap());
        assert!(!flow.claim("alpha", acp::ProtocolFlavor::V2).unwrap());
        let other = TerminalHandoff::new(config.with_file_name("other.toml"));
        assert!(!other.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
        assert!(flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
        assert!(!flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
    }

    #[test]
    fn revoke_and_expiry_cannot_publish_a_successful_handoff() {
        let (_dir, flow, config) = setup();
        let token = issue(&flow);
        validate_pending(&config, "alpha", &token).unwrap();
        flow.revoke().unwrap();
        assert!(complete(&config, "alpha", &token).is_err());
        assert!(!flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
        let token = issue(&flow);
        complete(&config, "alpha", &token).unwrap();
        flow.revoke().unwrap();
        assert!(!flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
        let token = issue(&flow);
        let (root, lock) = TerminalHandoff::locked(&config).unwrap();
        let path = root.join(&token);
        let mut record = read_record(&path).unwrap();
        record.issued_at = now().unwrap().saturating_sub(TTL + 1);
        write_record(&path, &record, false).unwrap();
        drop(lock);
        assert!(complete(&config, "alpha", &token).is_err());
        assert!(!flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn unrelated_launcher_and_insecure_files_cannot_claim() {
        let (_dir, flow, config) = setup();
        let token = issue(&flow);
        complete(&config, "alpha", &token).unwrap();
        let (root, lock) = TerminalHandoff::locked(&config).unwrap();
        let path = root.join(&token);
        let mut record = read_record(&path).unwrap();
        record.issuer = process_identity(unsafe { libc::getpid() }).expect("own process identity");
        write_record(&path, &record, false).unwrap();
        drop(lock);
        assert!(!flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(flow.claim("alpha", acp::ProtocolFlavor::V1).is_err());
        let other_dir = tempfile::tempdir().unwrap();
        let other_config = other_dir.path().join("config.toml");
        let victim = tempfile::tempdir().unwrap();
        symlink(victim.path(), other_dir.path().join(".acp-terminal-auth")).unwrap();
        assert!(TerminalHandoff::new(other_config)
            .issue("alpha", acp::ProtocolFlavor::V1)
            .is_none());
    }

    #[test]
    fn concurrent_claims_can_only_grant_one_connection() {
        let (_dir, flow, config) = setup();
        let token = issue(&flow);
        complete(&config, "alpha", &token).unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let results = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    let flow = flow.clone();
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        flow.claim("alpha", acp::ProtocolFlavor::V1).unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|result| **result).count(), 1);
    }

    #[test]
    fn held_handoff_lock_cannot_block_initialization_indefinitely() {
        let (_dir, flow, config) = setup();
        let (_root, lock) = TerminalHandoff::locked(&config).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let denied = flow.issue("alpha", acp::ProtocolFlavor::V1).is_none();
            tx.send(denied).unwrap();
        });
        let early = rx.recv_timeout(std::time::Duration::from_millis(750));
        drop(lock);
        worker.join().unwrap();
        assert_eq!(early.expect("handoff lock must have a bounded wait"), true);
    }
}
