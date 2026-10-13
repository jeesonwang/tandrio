#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeStatus {
    Added,
    Modified,
    Deleted,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangesAvailability {
    Ready,
    Loading,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChangeSnapshot {
    pub path: String,
    pub status: FileChangeStatus,
    pub additions: Option<usize>,
    pub deletions: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChangesSnapshot {
    pub parent_session_id: String,
    pub revision: u64,
    pub availability: ChangesAvailability,
    pub durable: bool,
    pub files: Vec<FileChangeSnapshot>,
}

impl SessionChangesSnapshot {
    pub fn totals(&self) -> Option<(usize, usize)> {
        if self.availability != ChangesAvailability::Ready {
            return None;
        }
        let mut added = 0usize;
        let mut removed = 0usize;
        for file in &self.files {
            if file.status == FileChangeStatus::Unknown {
                return None;
            }
            let file_added = file.additions?;
            let file_removed = file.deletions?;
            added = added.checked_add(file_added)?;
            removed = removed.checked_add(file_removed)?;
        }
        Some((added, removed))
    }
}
