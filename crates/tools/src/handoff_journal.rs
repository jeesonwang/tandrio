//! Recovery for the interval in which two independent sidecars can disagree.
//! A batch has one private inode, linked once into each session. Both names
//! read the same decision byte. Only local file names derived from a UUID are
//! used on recovery. Neither an agent path nor a PID grants authority.
use super::*;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Decision {
    pub commit_id: String,
    pub owner: String,
    pub entries: Vec<TaskRecordSnapshot>,
}

#[derive(Clone)]
pub(super) struct Pending {
    pub path: PathBuf,
    pub receiver: bool,
    pub decision: Decision,
    // One descriptor shared by both sides until the decision is durable.
    file: Arc<Mutex<Option<File>>>,
}

impl Decision {
    pub fn prepare(self, src: &Path, dst: &Path) -> io::Result<(Pending, Pending)> {
        let out = src.join(format!("handoff-{}.out", self.commit_id));
        let incoming = dst.join(format!("handoff-{}.in", self.commit_id));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(FILE_MODE);
        }
        let mut file = options.open(&out)?;
        let mut prepare = || -> io::Result<()> {
            file.write_all(b"0")?;
            serde_json::to_writer(&mut file, &self)?;
            file.sync_all()?;
            std::fs::hard_link(&out, &incoming)
        };
        if let Err(e) = prepare() {
            let _ = std::fs::remove_file(out);
            return Err(e);
        }
        let source = Pending {
            path: out,
            receiver: false,
            decision: self,
            file: Arc::new(Mutex::new(Some(file))),
        };
        let target = Pending {
            path: incoming,
            receiver: true,
            ..source.clone()
        };
        Ok((source, target))
    }
}

impl Pending {
    pub fn publish(&self) -> io::Result<()> {
        let mut pending = self.file.lock().unwrap();
        if let Some(file) = pending.as_mut() {
            file.rewind()?;
            file.write_all(b"1")?;
            file.sync_all()?;
            *pending = None;
        }
        Ok(())
    }

    // Keep an exit that raced publication even if the main metadata rename
    // fails repeatedly. The source link already carries the same commit.
    pub fn save_result(&self) -> io::Result<()> {
        if self.receiver {
            let mut bytes = vec![b'1'];
            serde_json::to_writer(&mut bytes, &self.decision)?;
            write_atomic_private(&self.path, &bytes)?;
        }
        Ok(())
    }
}

pub(super) fn recover(
    dir: &Path,
    tasks: &mut Vec<TaskRecordSnapshot>,
    stamps: &mut HashMap<String, TransferStamp>,
) -> io::Result<Vec<Pending>> {
    let mut pending = vec![];
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((id, side)) = name
            .to_str()
            .and_then(|n| n.strip_prefix("handoff-"))
            .and_then(|n| n.split_once('.'))
        else {
            continue;
        };
        if !matches!(side, "out" | "in")
            || uuid::Uuid::parse_str(id).is_err()
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let mut file = match open_log_file_read(&entry.path()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        let mut flag = [0];
        if file.read(&mut flag)? != 1 || flag != [b'1'] {
            continue;
        }
        let decision: Decision = serde_json::from_reader(file)?;
        if decision.commit_id != id {
            return Err(io::Error::other("mismatched handoff commit"));
        }
        pending.push(Pending {
            path: entry.path(),
            receiver: side == "in",
            decision,
            file: Arc::default(),
        });
    }
    // A retained service may have been passed on to the next parent.
    pending.sort_by_key(|p| !p.receiver);
    for p in &pending {
        for entry in &p.decision.entries {
            let id = &entry.id;
            if !p.receiver {
                tasks.retain(|s| s.id != *id);
                stamps.remove(id);
                continue;
            }
            let Some(origin) = entry.provenance.clone() else {
                return Err(io::Error::other("missing handoff origin"));
            };
            if stamps
                .get(id)
                .is_some_and(|s| s.commit_id == p.decision.commit_id)
                && tasks
                    .iter()
                    .any(|s| s.id == *id && s.phase == TaskPhase::Terminal)
            {
                continue;
            }
            let mut snap = entry.clone();
            snap.owner_session_id = Some(p.decision.owner.clone());
            snap.owner_agent_path = None;
            stamps.insert(
                id.clone(),
                TransferStamp {
                    commit_id: p.decision.commit_id.clone(),
                    receiver: p.decision.owner.clone(),
                    origin,
                },
            );
            tasks.retain(|s| s.id != *id);
            tasks.push(snap);
        }
    }
    Ok(pending)
}
