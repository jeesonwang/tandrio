//! Versioned display journal. Reservations are durable before an id is returned.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use protocol::{DisplayId, DisplayKind, DisplayRecord, DisplaySource};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ChatError, ChatResult};

const SCHEMA_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Header {
    schema_version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum JournalLine {
    Reserve {
        id: String,
        kind: DisplayKind,
        source: DisplaySource,
    },
    Record {
        id: String,
        kind: DisplayKind,
        source: DisplaySource,
        payload: Value,
    },
}

pub struct ProjectionJournal {
    path: PathBuf,
}

impl ProjectionJournal {
    pub fn open(session: &Path) -> ChatResult<Self> {
        Ok(Self {
            path: projection_path(session),
        })
    }

    pub fn reserve_exact(
        &self,
        id: impl Into<String>,
        kind: DisplayKind,
        source: DisplaySource,
    ) -> ChatResult<()> {
        let id = id.into();
        let mut lines = read_lines(&self.path)?;
        if lines.iter().any(
            |line| matches!(line, JournalLine::Reserve { id: existing, .. } if existing == &id),
        ) {
            return Ok(());
        }
        lines.push(JournalLine::Reserve { id, kind, source });
        write_lines(&self.path, &lines)
    }

    pub async fn reserve(&self, kind: DisplayKind, source: DisplaySource) -> ChatResult<DisplayId> {
        let mut lines = read_lines(&self.path)?;
        let next = lines
            .iter()
            .filter(|line| matches!(line, JournalLine::Reserve { .. }))
            .count()
            + 1;
        let id = format!("d-{next}");
        lines.push(JournalLine::Reserve {
            id: id.clone(),
            kind,
            source,
        });
        write_lines(&self.path, &lines)?;
        Ok(id)
    }

    pub async fn append(&self, record: DisplayRecord) -> ChatResult<()> {
        let mut lines = read_lines(&self.path)?;
        let reserved = lines.iter().any(|line| {
            matches!(line, JournalLine::Reserve { id, kind, .. } if id == &record.id && *kind == record.kind)
        });
        if !reserved {
            return Err(ChatError::PersistenceFailed(
                "display id was not reserved".into(),
            ));
        }
        lines.push(JournalLine::Record {
            id: record.id,
            kind: record.kind,
            source: record.source,
            payload: record.payload,
        });
        write_lines(&self.path, &lines)?;
        Ok(())
    }

    pub async fn snapshot(&self) -> ChatResult<Vec<DisplayRecord>> {
        let lines = read_lines(&self.path)?;
        Ok(lines
            .into_iter()
            .filter_map(|line| match line {
                JournalLine::Record {
                    id,
                    kind,
                    source,
                    payload,
                } => Some(DisplayRecord {
                    id,
                    kind,
                    source,
                    payload,
                }),
                JournalLine::Reserve { .. } => None,
            })
            .collect())
    }
}

pub fn projection_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".projection");
    session.with_file_name(name)
}

fn read_lines(path: &Path) -> ChatResult<Vec<JournalLine>> {
    match std::fs::File::open(path) {
        Ok(file) => parse_lines(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn parse_lines(file: std::fs::File) -> ChatResult<Vec<JournalLine>> {
    let reader = std::io::BufReader::new(file);
    let mut lines = reader.lines();
    let Some(header) = lines.next() else {
        return Ok(Vec::new());
    };
    let header = header?;
    if header.trim().is_empty() {
        return Err(ChatError::PersistenceFailed(
            "projection journal damaged".into(),
        ));
    }
    let header: Header = serde_json::from_str(header.trim())
        .map_err(|_| ChatError::PersistenceFailed("projection journal damaged".into()))?;
    if header.schema_version > SCHEMA_VERSION {
        return Err(ChatError::UnsupportedSchema {
            found: header.schema_version,
            supported: SCHEMA_VERSION,
        });
    }
    let mut records = Vec::new();
    for line in lines {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: JournalLine = serde_json::from_str(trimmed)
            .map_err(|_| ChatError::PersistenceFailed("projection journal damaged".into()))?;
        records.push(parsed);
    }
    Ok(records)
}

fn write_lines(path: &Path, lines: &[JournalLine]) -> ChatResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::persist::ensure_private_session_dir(parent)?;
        }
    }
    let mut bytes = serde_json::to_vec(&Header {
        schema_version: SCHEMA_VERSION,
    })?;
    bytes.push(b'\n');
    for line in lines {
        bytes.extend(serde_json::to_vec(line)?);
        bytes.push(b'\n');
    }
    crate::persist::write_private_bytes_atomic(path, &bytes)?;
    Ok(())
}
