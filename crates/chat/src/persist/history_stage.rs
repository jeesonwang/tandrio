//! Private staging for the supervised writer. The stable session-lock inode
//! names the admission. A hard link keeps the output inode live across a crash.
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(super) struct Stage {
    root: PathBuf,
    held: fs::File,
    admission: PathBuf,
    preserve_root: bool,
    output: Option<fs::File>,
}

const PRIMARY: &str = ".history-stage-v1";
const FALLBACK: &str = ".history-stage-v2";

impl Stage {
    fn root(session: &Path, suffix: &str) -> PathBuf {
        let mut name = session.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        session.with_file_name(name)
    }
    pub(super) fn path(&self) -> PathBuf {
        self.root.join("candidate.tmp")
    }
    pub(super) fn owner(&self) -> PathBuf {
        self.root.join("owner")
    }

    pub(super) fn birth(&self) -> PathBuf {
        self.admission.join("birth")
    }

    #[cfg(unix)]
    fn at(session: &Path, root: PathBuf) -> io::Result<Self> {
        use std::os::unix::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawFd,
        };
        let anchor = fs::symlink_metadata(crate::session_write_lock_path(session))?;
        if !anchor.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let owned = root.join(format!("admitted-{}-{}", anchor.dev(), anchor.ino()));
        let adopted = root.join(format!("adopted-{}-{}", anchor.dev(), anchor.ino()));
        let held = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)?;
        if unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let preserve_root = Self::metadata(&adopted)?.is_some();
        if preserve_root && Self::metadata(&owned)?.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let admission = if preserve_root { adopted } else { owned };
        let stage = Self {
            preserve_root,
            root,
            held,
            admission,
            output: None,
        };
        stage.check_directory()?;
        Ok(stage)
    }
    #[cfg(unix)]
    fn directory(p: &Path) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(p)
    }
    #[cfg(unix)]
    pub(super) fn prepare(session: &Path) -> io::Result<Self> {
        let (mut stage, mut existing) = Self::open_slot(session, PRIMARY)?;
        let _original_slot;
        if existing && stage.is_legacy_singleton()? {
            _original_slot = stage;
            (stage, existing) = Self::open_slot(session, FALLBACK)?;
        }
        if existing {
            // Ownership of the directory itself remains with its creator.
            // Admit only an actually empty, locked and identity-checked slot.
            if fs::read_dir(&stage.root)?.next().transpose()?.is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let name = stage
                .admission
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("admitted-"))
                .ok_or(io::ErrorKind::InvalidData)?;
            stage.admission = stage.root.join(format!("adopted-{name}"));
            stage.preserve_root = true;
        }
        Self::directory(&stage.admission)?;
        Self::directory(&stage.birth_marker()?)?;
        fs::File::open(&stage.admission)?.sync_all()?;
        stage.held.sync_all()?;
        super::sync_parent_dir(&stage.root)?;
        Ok(stage)
    }
    #[cfg(unix)]
    fn open_slot(session: &Path, suffix: &str) -> io::Result<(Self, bool)> {
        let root = Self::root(session, suffix);
        let existing = match Self::directory(&root) {
            Ok(()) => false,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => true,
            Err(e) => return Err(e),
        };
        Ok((Self::at(session, root)?, existing))
    }

    #[cfg(unix)]
    fn birth_marker(&self) -> io::Result<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        let root = self.held.metadata()?;
        let dir = fs::symlink_metadata(&self.admission)?;
        if !dir.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(self.admission.join(format!(
            "birth-v1-{}-{}-{}-{}",
            root.dev(),
            root.ino(),
            dir.dev(),
            dir.ino()
        )))
    }

    #[cfg(unix)]
    fn recover_birth(&self, session: &Path) -> io::Result<()> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        self.check_directory()?;
        let marker = self.birth_marker()?;
        if !Self::metadata(&marker)?.is_some_and(|m| m.is_dir()) {
            return Ok(());
        }
        let birth = self.birth();
        if let Some(named) = Self::metadata(&birth)? {
            if !named.is_file() || named.len() != 0 {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let held = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&birth)?;
            let meta = held.metadata()?;
            if !Self::same(&meta, &named)
                || Self::metadata(session)?.is_some_and(|m| Self::same(&m, &meta))
            {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let names = [self.owner(), self.path()];
            let mut links = 1;
            for name in &names {
                if let Some(m) = Self::metadata(name)? {
                    if !Self::same(&m, &meta) {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                    links += 1;
                }
            }
            if meta.nlink() != links {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            for name in &names {
                if Self::metadata(name)?.is_some_and(|m| Self::same(&m, &meta)) {
                    fs::remove_file(name)?;
                }
            }
            self.held.sync_all()?;
            if !Self::same(&fs::symlink_metadata(&birth)?, &held.metadata()?) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            fs::remove_file(birth)?;
            fs::File::open(&self.admission)?.sync_all()?;
        }
        fs::remove_dir(marker)?;
        fs::File::open(&self.admission)?.sync_all()
    }

    #[cfg(not(unix))]
    pub(super) fn prepare(_: &Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(unix)]
    fn is_legacy_singleton(&self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        if !Self::metadata(&self.admission)?.is_some_and(|m| m.is_dir())
            || !Self::metadata(&self.owner())?
                .is_some_and(|m| m.is_file() && m.len() == 0 && m.nlink() == 1)
            || Self::metadata(&self.path())?.is_some()
            || fs::read_dir(&self.admission)?.next().transpose()?.is_some()
        {
            return Ok(false);
        }
        // The two known leaves were independently checked above. Bound the
        // enumeration even for a conflicting namespace with many entries.
        let mut count = 0;
        for entry in fs::read_dir(&self.root)?.take(3) {
            entry?;
            count += 1;
        }
        Ok(count == 2)
    }

    #[cfg(unix)]
    fn disposal_id(&self) -> io::Result<Option<uuid::Uuid>> {
        let mut entries = fs::read_dir(&self.admission)?;
        let Some(entry) = entries.next().transpose()? else {
            return Ok(None);
        };
        let name = entry.file_name();
        let id = name
            .to_str()
            .and_then(|name| name.strip_prefix("dispose-v1-"))
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            .filter(|id| name == std::ffi::OsStr::new(&format!("dispose-v1-{id}")));
        if !entry.file_type()?.is_dir() || entries.next().transpose()?.is_some() || id.is_none() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(id)
    }

    #[cfg(unix)]
    fn disposal_token(id: uuid::Uuid, meta: &fs::Metadata) -> [u8; 40] {
        use std::os::unix::fs::MetadataExt;
        let mut token = [0u8; 40];
        token[..8].copy_from_slice(b"TANDRET1");
        token[8..24].copy_from_slice(id.as_bytes());
        token[24..32].copy_from_slice(&meta.dev().to_le_bytes());
        token[32..].copy_from_slice(&meta.ino().to_le_bytes());
        token
    }

    #[cfg(unix)]
    fn retired_witness(&self, id: uuid::Uuid, proof: &fs::Metadata) -> io::Result<bool> {
        use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
        let expected = Self::disposal_token(id, proof);
        if !proof.is_file() || proof.len() != expected.len() as u64 || proof.nlink() != 1 {
            return Ok(false);
        }
        let source = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.owner())?;
        if !Self::same(proof, &source.metadata()?) {
            return Ok(false);
        }
        let mut bytes = [0u8; 40];
        source.read_exact_at(&mut bytes, 0)?;
        Ok(bytes == expected && Self::same(proof, &fs::symlink_metadata(self.owner())?))
    }

    #[cfg(unix)]
    fn same(a: &fs::Metadata, b: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(unix)]
    fn check_directory(&self) -> io::Result<()> {
        let named = fs::symlink_metadata(&self.root)?;
        if named.is_dir() && Self::same(&named, &self.held.metadata()?) {
            return Ok(());
        }
        Err(io::Error::other("history stage directory changed"))
    }
    #[cfg(unix)]
    fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    #[cfg(unix)]
    pub(super) fn own(&mut self, file: &fs::File) -> io::Result<()> {
        self.output = Some(file.try_clone()?);
        self.check_directory()?;
        let marker = self.birth_marker()?;
        if !Self::metadata(&marker)?.is_some_and(|m| m.is_dir())
            || !Self::same(&file.metadata()?, &fs::symlink_metadata(self.birth())?)
        {
            return Err(io::Error::other("history birth reservation changed"));
        }
        fs::hard_link(self.birth(), self.owner())?;
        fs::hard_link(self.birth(), self.path())?;
        self.held.sync_all()?;
        fs::remove_file(self.birth())?;
        fs::File::open(&self.admission)?.sync_all()?;
        fs::remove_dir(marker)?;
        fs::File::open(&self.admission)?.sync_all()?;
        self.verify()?;
        // No history data is written until both names are durable.
        self.held.sync_all()
    }
    #[cfg(not(unix))]
    pub(super) fn own(&mut self, _: &fs::File) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(unix)]
    pub(super) fn verify(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        self.check_directory()?;
        let file = self
            .output
            .as_ref()
            .ok_or_else(|| io::Error::other("missing stage owner"))?
            .metadata()?;
        if file.is_file()
            && file.nlink() == 2
            && Self::same(&file, &fs::symlink_metadata(self.owner())?)
            && Self::same(&file, &fs::symlink_metadata(self.path())?)
        {
            return Ok(());
        }
        Err(io::Error::other("history staging links changed"))
    }
    #[cfg(not(unix))]
    pub(super) fn verify(&self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn publication_guard(&self) -> io::Result<Self> {
        Ok(Self {
            root: self.root.clone(),
            held: self.held.try_clone()?,
            admission: self.admission.clone(),
            preserve_root: self.preserve_root,
            output: self.output.as_ref().map(fs::File::try_clone).transpose()?,
        })
    }
    #[cfg(unix)]
    fn retire(&mut self, session: &Path) -> io::Result<()> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        self.check_directory()?;
        if !Self::metadata(&self.admission)?.is_some_and(|m| m.is_dir()) {
            return Ok(());
        }
        self.recover_birth(session)?;
        let candidate = self.path();
        let witness = self.owner();
        let public = Self::metadata(session)?;
        let held_output = self.output.as_ref().map(fs::File::metadata).transpose()?;
        let data = Self::metadata(&candidate)?;
        let proof = Self::metadata(&witness)?;
        let mut disposal = match self.disposal_id() {
            Ok(id) => id,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(()),
            Err(e) => return Err(e),
        };
        match (data, proof) {
            (Some(data), Some(proof))
                if held_output
                    .as_ref()
                    .is_none_or(|meta| Self::same(meta, &data))
                    && data.is_file()
                    && data.nlink() == 2
                    && Self::same(&data, &proof)
                    && !public.as_ref().is_some_and(|m| Self::same(&data, m)) =>
            {
                let output = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&witness)?;
                if !Self::same(&data, &output.metadata()?) {
                    return Ok(());
                }
                self.output = Some(output);
                self.verify()?;
                // Publish the nonce before replacing any bytes. Until the
                // receipt is synced, both hard links prove the failed stage.
                let id = match disposal {
                    Some(id) => id,
                    None => {
                        let id = uuid::Uuid::now_v7();
                        Self::directory(&self.admission.join(format!("dispose-v1-{id}")))?;
                        disposal = Some(id);
                        id
                    }
                };
                fs::File::open(&self.admission)?.sync_all()?;
                use std::os::unix::fs::FileExt;
                let output = self.output.as_ref().expect("verified stage file");
                let token = Self::disposal_token(id, &output.metadata()?);
                output.write_all_at(&token, 0)?;
                output.set_len(token.len() as u64)?;
                output.sync_all()?;
                if super::fault::take_fail_remove(&candidate) {
                    return Err(io::Error::other("injected stage removal failure"));
                }
                fs::remove_file(&candidate)?;
                self.held.sync_all()?;
                if super::fault::take_fail_remove(&witness) {
                    return Err(io::Error::other("injected stage witness removal failure"));
                }
                if !Self::same(&output.metadata()?, &fs::symlink_metadata(&witness)?) {
                    return Ok(());
                }
                fs::remove_file(&witness)?;
            }
            (None, Some(proof))
                if proof.is_file()
                    && (public.as_ref().is_some_and(|m| Self::same(&proof, m))
                        || self
                            .output
                            .as_ref()
                            .map(fs::File::metadata)
                            .transpose()?
                            .is_some_and(|m| Self::same(&proof, &m) && m.len() == 0)) =>
            {
                if super::fault::take_fail_remove(&witness) {
                    return Err(io::Error::other(
                        "injected committed witness removal failure",
                    ));
                }
                // A committed transcript authenticates the witness. The live
                // creating handle can also retire its own as-yet empty file.
                fs::remove_file(&witness)?;
            }
            (None, Some(proof))
                if !public.as_ref().is_some_and(|meta| Self::same(meta, &proof)) =>
            {
                let Some(id) = disposal else { return Ok(()) };
                if !self.retired_witness(id, &proof)? {
                    return Ok(());
                }
                fs::remove_file(&witness)?;
            }
            (None, None) => (),
            _ => return Ok(()),
        }
        self.held.sync_all()?;
        if let Some(id) = disposal {
            fs::remove_dir(self.admission.join(format!("dispose-v1-{id}")))?;
            fs::File::open(&self.admission)?.sync_all()?;
        }
        fs::remove_dir(&self.admission)?;
        self.held.sync_all()?;
        if self.preserve_root {
            return Ok(());
        }
        if super::fault::take_fail_remove(&self.root) {
            return Err(io::Error::other("injected stage directory removal failure"));
        }
        match fs::remove_dir(&self.root) {
            Ok(()) => super::sync_parent_dir(&self.root),
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
            Err(e) => Err(e),
        }
    }
    pub(super) fn finish(mut self, session: &Path) {
        #[cfg(unix)]
        let _ = self.retire(session);
        #[cfg(not(unix))]
        let _ = (self, session);
    }
    #[cfg(unix)]
    pub(super) fn recover(session: &Path) -> io::Result<()> {
        for suffix in [PRIMARY, FALLBACK] {
            let root = Self::root(session, suffix);
            if !Self::metadata(&root)?.is_some_and(|m| m.is_dir()) {
                continue;
            }
            match Self::at(session, root) {
                Ok(mut stage) => stage.retire(session)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    pub(super) fn recover(_: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn stop_before_first_stage_link_allows_a_new_rewrite() {
        for fallback in [false, true] {
            for links in 0..=2 {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("test.jsonl");
                let mut original = b"{\"schema_version\":2}\n".to_vec();
                serde_json::to_writer(&mut original, &protocol::ConversationItem::system("system"))
                    .unwrap();
                original.extend_from_slice(b"\n{unfinished");
                fs::write(&path, &original).unwrap();
                let lease = crate::SessionWriteLease::acquire(&path).unwrap();
                let anchor = fs::metadata(crate::session_write_lock_path(&path)).unwrap();
                let primary = Stage::root(&path, PRIMARY);
                if fallback {
                    fs::create_dir_all(primary.join(format!(
                        "admitted-{}-{}",
                        anchor.dev(),
                        anchor.ino()
                    )))
                    .unwrap();
                    fs::write(primary.join("owner"), []).unwrap();
                }
                let stage = Stage::prepare(&path).unwrap();
                let birth = stage.birth();
                // These are the three on-disk states before both links are
                // published and fsynced. No history bytes have been written.
                let file = crate::persist::open_private_create_new_sync(&birth).unwrap();
                for name in [stage.owner(), stage.path()].iter().take(links) {
                    fs::hard_link(&birth, name).unwrap();
                }
                drop((file, stage, lease));

                let chat = crate::ChatStateHandle::load(path.clone(), "system".into())
                    .await
                    .unwrap();
                assert_eq!(fs::read(&path).unwrap(), original);
                assert!(!birth.exists());
                chat.replace_items(vec![
                    protocol::ConversationItem::system("system"),
                    protocol::ConversationItem::user("recovered"),
                ])
                .await
                .unwrap();
                chat.shutdown_history().await.unwrap();
                let reopened = crate::ChatStateHandle::load(path.clone(), "system".into())
                    .await
                    .unwrap();
                assert!(reopened.items().await.unwrap().iter().any(|item|matches!(item,protocol::ConversationItem::User(user) if user.content=="recovered")));
                reopened.shutdown_history().await.unwrap();
                if fallback {
                    assert!(fs::read(primary.join("owner")).unwrap().is_empty());
                }
            }
        }
    }
}
