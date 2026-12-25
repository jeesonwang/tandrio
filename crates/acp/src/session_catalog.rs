//! Connection-owned cursors refer to immutable catalog snapshots, never paths.
use crate::{AcpResult, ConnectionId, ProtocolError};
use chat::{SessionCatalog, SessionDescriptor, SessionStorageLayout};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

pub struct SessionPage {
    pub items: Vec<SessionDescriptor>,
    pub diagnostics: Vec<String>,
    pub next_cursor: Option<String>,
}

pub struct SessionCatalogService {
    catalog: SessionCatalog,
    layout: SessionStorageLayout,
    cursors: Mutex<HashMap<String, (ConnectionId, String, usize)>>,
    next: AtomicU64,
}

impl SessionCatalogService {
    pub fn new(layout: SessionStorageLayout) -> Self {
        Self {
            catalog: SessionCatalog::new(layout.clone()),
            layout,
            cursors: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }

    pub fn with_clock(
        layout: SessionStorageLayout,
        now: impl Fn() -> std::time::Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            catalog: SessionCatalog::with_clock(layout.clone(), now),
            layout,
            cursors: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }

    pub fn list(
        &self,
        cwd: Option<&Path>,
        cursor: Option<&str>,
        owner: ConnectionId,
    ) -> AcpResult<SessionPage> {
        self.list_workspace(cwd, None, cursor, owner)
    }

    pub fn list_workspace(
        &self,
        cwd: Option<&Path>,
        workspace: Option<&protocol::WorkspaceIdentity>,
        cursor: Option<&str>,
        owner: ConnectionId,
    ) -> AcpResult<SessionPage> {
        self.list_in_namespace(
            cwd,
            workspace,
            workspace
                .map(|workspace| workspace.namespace())
                .unwrap_or("native"),
            cursor,
            owner,
        )
    }

    pub fn list_in_namespace(
        &self,
        cwd: Option<&Path>,
        workspace: Option<&protocol::WorkspaceIdentity>,
        namespace: &str,
        cursor: Option<&str>,
        owner: ConnectionId,
    ) -> AcpResult<SessionPage> {
        if cwd.is_some_and(|path| !path.is_absolute()) {
            return Err(ProtocolError::invalid_params("cwd must be absolute"));
        }
        let (snapshot, offset, diagnostics) = if let Some(cursor) = cursor {
            let cursors = self.cursors.lock().expect("catalog cursors");
            let (bound, snapshot, offset) = cursors
                .get(cursor)
                .ok_or_else(|| ProtocolError::invalid_params("unknown catalog cursor"))?;
            if *bound != owner {
                return Err(ProtocolError::invalid_params(
                    "catalog cursor belongs to another connection",
                ));
            }
            (snapshot.clone(), *offset, Vec::new())
        } else {
            let snapshot = workspace
                .map_or_else(
                    || self.catalog.snapshot_namespace(namespace),
                    |workspace| self.catalog.snapshot_workspace(workspace),
                )
                .map_err(|_| ProtocolError::invalid_params("catalog workspace unavailable"))?;
            // Unscoped scans can encounter files outside this connection's
            // namespace. Never disclose their session IDs or directory hashes.
            let diagnostics = if workspace.is_none() && !snapshot.diagnostics.is_empty() {
                vec!["Some session manifests could not be verified. List a specific workspace for details.".into()]
            } else {
                snapshot.diagnostics
            };
            (snapshot.snapshot_id, 0, diagnostics)
        };
        let page = self
            .catalog
            .page(&snapshot, offset)
            .map_err(|_| ProtocolError::invalid_params("catalog cursor expired"))?;
        let end = page.offset + page.items.len();
        let next_cursor = if end < page.total {
            let token = format!("{}-{}", snapshot, self.next.fetch_add(1, Ordering::Relaxed));
            let mut cursors = self.cursors.lock().expect("catalog cursors");
            if cursors.len() >= 1024 {
                cursors.clear();
            }
            cursors.insert(token.clone(), (owner, snapshot, end));
            Some(token)
        } else {
            None
        };
        Ok(SessionPage {
            items: page.items,
            diagnostics,
            next_cursor,
        })
    }

    pub(crate) fn transactions(&self) -> chat::SessionTransactions {
        chat::SessionTransactions::new(self.layout.clone())
    }

    pub fn resolve(&self, id: &str, cwd: &Path) -> AcpResult<(SessionDescriptor, PathBuf)> {
        let workspace =
            protocol::WorkspaceIdentity::new("native".into(), cwd.to_path_buf(), Vec::new())
                .map_err(|_| ProtocolError::invalid_params("invalid session cwd"))?;
        self.resolve_workspace(id, &workspace)
    }

    pub fn resolve_workspace(
        &self,
        id: &str,
        workspace: &protocol::WorkspaceIdentity,
    ) -> AcpResult<(SessionDescriptor, PathBuf)> {
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(ProtocolError::invalid_params("invalid session id"));
        }
        let snapshot = self
            .catalog
            .snapshot_workspace(workspace)
            .map_err(|_| ProtocolError::invalid_params("invalid session cwd"))?;
        let mut offset = 0;
        loop {
            let page = self
                .catalog
                .page(&snapshot.snapshot_id, offset)
                .map_err(|_| ProtocolError::internal("catalog unavailable"))?;
            for item in &page.items {
                if item.session_id == id {
                    if chat::workspace_hash(&item.workspace).ok()
                        != chat::workspace_hash(workspace).ok()
                    {
                        return Err(ProtocolError::invalid_params(
                            "session workspace identity mismatch",
                        ));
                    }
                    let path = self
                        .layout
                        .session_dir(&item.workspace)
                        .map_err(|_| ProtocolError::internal("catalog path unavailable"))?
                        .join(format!("{id}.jsonl"));
                    let meta = std::fs::symlink_metadata(&path).map_err(|_| {
                        ProtocolError::invalid_params("session history unavailable")
                    })?;
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(ProtocolError::invalid_params("invalid session history"));
                    }
                    return Ok((item.clone(), path));
                }
            }
            offset += page.items.len();
            if offset >= page.total {
                break;
            }
        }
        Err(ProtocolError::new(
            ProtocolError::RESOURCE_NOT_FOUND,
            "session not found for cwd",
        ))
    }
}
