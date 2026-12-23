//! Configuration requests are committed by the actor between workers.
use super::RouteSnapshot;
use protocol::ThinkingLevel;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Exact post-commit error marker: the visible state changed, durability is uncertain.
pub const CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED: &str =
    "configuration committed but directory sync failed";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PermissionMode {
    #[default]
    Default,
    AcceptEdits,
    Auto,
    Bypass,
}

impl PermissionMode {
    /// Returns `(bypass, accept_edits, auto_approve)` boolean flags.
    pub const fn flags(self) -> (bool, bool, bool) {
        match self {
            Self::Default => (false, false, false),
            Self::AcceptEdits => (false, true, false),
            Self::Auto => (false, false, true),
            Self::Bypass => (true, false, false),
        }
    }

    /// Reconstructs a `PermissionMode` from `(bypass, accept_edits, auto_approve)` flags.
    pub const fn from_flags(bypass: bool, accept_edits: bool, auto_approve: bool) -> Self {
        if bypass {
            Self::Bypass
        } else if auto_approve {
            Self::Auto
        } else if accept_edits {
            Self::AcceptEdits
        } else {
            Self::Default
        }
    }

    /// Returns the effective mode when paired with workspace trust.
    pub const fn effective_for_trust(self, trust: crate::host::WorkspaceTrust) -> Self {
        if trust.is_trusted() {
            self
        } else {
            Self::Default
        }
    }

    /// Returns the canonical `/permissions <mode>` token for this mode.
    pub const fn as_slash_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "accept-edits",
            Self::Auto => "auto",
            Self::Bypass => "always-approve",
        }
    }

    /// Parses a canonical `/permissions <mode>` token into a `PermissionMode`.
    pub fn parse_slash(raw: &str) -> Option<Self> {
        match raw {
            "default" => Some(Self::Default),
            "accept-edits" => Some(Self::AcceptEdits),
            "auto" => Some(Self::Auto),
            "always-approve" => Some(Self::Bypass),
            _ => None,
        }
    }
}
#[derive(Clone, Debug)]
pub enum SessionConfigChange {
    Route {
        provider: String,
        model: String,
    },
    Effort(ThinkingLevel),
    EffortAuto(bool),
    PermissionMode(PermissionMode),
    AutoCompactThreshold(u8),
    /// Replace route rows for the providers in `routes` without changing the
    /// active selection. An empty list still commits so a disable can notify.
    Catalog {
        routes: Vec<super::RouteSnapshot>,
    },
}
#[derive(Clone, Debug)]
pub struct CommittedConfig {
    pub revision: u64,
    pub active_turn: Option<String>,
    pub route: RouteSnapshot,
    pub routes: Vec<RouteSnapshot>,
    pub effort: Option<ThinkingLevel>,
    pub effort_auto: bool,
    pub mode: PermissionMode,
    pub context_window: u64,
    pub context_window_known: bool,
    pub max_output: u32,
    pub compact_threshold: u8,
    pub unavailable_providers: std::collections::BTreeSet<String>,
}

impl CommittedConfig {
    pub fn known_context_window(&self) -> Option<u64> {
        (self.context_window_known && self.context_window > 0).then_some(self.context_window)
    }
}
pub(crate) struct PendingConfig {
    pub change: SessionConfigChange,
    pub cancel: CancellationToken,
    pub reply: oneshot::Sender<Result<CommittedConfig, String>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredConfig {
    pub mode: PermissionMode,
    pub compact_threshold: u8,
    #[serde(default)]
    pub effort_auto: bool,
}
pub(crate) fn sidecar(path: &std::path::Path) -> std::path::PathBuf {
    path.with_extension("config.json")
}
#[derive(Clone, Copy)]
pub(crate) enum SaveOutcome {
    Durable,
    CommittedDirectorySyncFailed,
}
pub(crate) async fn save(
    path: Option<std::path::PathBuf>,
    state: StoredConfig,
) -> Result<SaveOutcome, String> {
    let Some(path) = path else {
        return Ok(SaveOutcome::Durable);
    };
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let fault = take_save_fault(&path);
        let target = sidecar(&path);
        let tmp = target.with_extension(format!("{}.tmp", uuid::Uuid::now_v7()));
        let bytes =
            serde_json::to_vec(&state).map_err(|_| "configuration save failed".to_string())?;
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fault.wait_before_rename();
            std::fs::rename(&tmp, &target)?;
            let directory_sync = if fault.fail_directory_sync() {
                Err(std::io::Error::other("injected directory sync failure"))
            } else if let Some(parent) = target.parent() {
                std::fs::File::open(parent).and_then(|directory| directory.sync_all())
            } else {
                Ok(())
            };
            // Rename is the visibility commit point. A subsequent sync failure
            // cannot be reported as a rollback: reopening sees the new bytes.
            Ok::<SaveOutcome, std::io::Error>(if directory_sync.is_ok() {
                SaveOutcome::Durable
            } else {
                SaveOutcome::CommittedDirectorySyncFailed
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|_| "configuration save failed".to_string())
    })
    .await
    .map_err(|_| "configuration save failed".to_string())?
}

#[cfg(any(test, feature = "test-support"))]
fn take_save_fault(path: &std::path::Path) -> config_save_fault::Fault {
    config_save_fault::take(path)
}

#[cfg(not(any(test, feature = "test-support")))]
struct DisabledSaveFault;

#[cfg(not(any(test, feature = "test-support")))]
impl DisabledSaveFault {
    #[inline(always)]
    fn wait_before_rename(&self) {}

    #[inline(always)]
    fn fail_directory_sync(&self) -> bool {
        false
    }
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn take_save_fault(_path: &std::path::Path) -> DisabledSaveFault {
    DisabledSaveFault
}

/// Deterministic configuration persistence faults for lifecycle regression tests.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod config_save_fault {
    use std::{
        collections::HashMap,
        path::PathBuf,
        sync::{Arc, Condvar, Mutex, OnceLock},
    };
    #[derive(Clone)]
    pub struct Pause {
        pub(crate) started: Arc<tokio::sync::Notify>,
        pub(crate) gate: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Pause {
        pub async fn wait_entered(&self) {
            self.started.notified().await;
        }
        pub fn release(&self) {
            let (mutex, cv) = &*self.gate;
            *mutex.lock().unwrap() = true;
            cv.notify_all();
        }
    }
    #[derive(Default)]
    pub(crate) struct Fault {
        pub pause: Option<Pause>,
        pub fail_dir_sync: bool,
    }
    impl Fault {
        pub(crate) fn wait_before_rename(&self) {
            if let Some(pause) = &self.pause {
                pause.started.notify_one();
                let (mutex, cv) = &*pause.gate;
                let mut released = mutex.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            }
        }
        pub(crate) fn fail_directory_sync(&self) -> bool {
            self.fail_dir_sync
        }
    }
    fn faults() -> &'static Mutex<HashMap<PathBuf, Fault>> {
        static FAULTS: OnceLock<Mutex<HashMap<PathBuf, Fault>>> = OnceLock::new();
        FAULTS.get_or_init(Default::default)
    }
    pub fn pause_before_rename(path: PathBuf) -> Pause {
        let pause = Pause {
            started: Arc::new(tokio::sync::Notify::new()),
            gate: Arc::new((Mutex::new(false), Condvar::new())),
        };
        faults().lock().unwrap().entry(path).or_default().pause = Some(pause.clone());
        pause
    }
    pub fn fail_directory_sync(path: PathBuf) {
        faults()
            .lock()
            .unwrap()
            .entry(path)
            .or_default()
            .fail_dir_sync = true;
    }
    pub(crate) fn take(path: &std::path::Path) -> Fault {
        faults().lock().unwrap().remove(path).unwrap_or_default()
    }
}

/// Counts actual private endpoint fields without Debug redaction or allocating
/// a serialized copy. This bound pays the owned configuration notification.
pub(crate) fn endpoint_allocation_bound(endpoint: &sampler::EndpointUpdate, limit: usize) -> usize {
    std::mem::size_of::<sampler::EndpointUpdate>().saturating_add(
        chat::projection_allocation_bound(
            &(
                &endpoint.base_url,
                &endpoint.api_key,
                &endpoint.headers,
                &endpoint.query_params,
                &endpoint.model,
                &endpoint.models_url,
            ),
            limit,
        ),
    )
}
pub(crate) fn route_allocation_bound(route: &super::RouteSnapshot, limit: usize) -> usize {
    std::mem::size_of::<super::RouteSnapshot>()
        .saturating_add(endpoint_allocation_bound(&route.endpoint, limit))
        .saturating_add(chat::projection_allocation_bound(
            &(&route.route_name, &route.model_id, &route.thinking_map),
            limit,
        ))
}

#[cfg(test)]
mod tests {
    use super::PermissionMode;

    #[test]
    fn permission_mode_slash_roundtrip_and_strict_tokens() {
        for (mode, token) in [
            (PermissionMode::Default, "default"),
            (PermissionMode::AcceptEdits, "accept-edits"),
            (PermissionMode::Auto, "auto"),
            (PermissionMode::Bypass, "always-approve"),
        ] {
            assert_eq!(mode.as_slash_str(), token);
            assert_eq!(PermissionMode::parse_slash(token), Some(mode));
        }
        for invalid in [
            "",
            "bypass",
            "always-allow",
            "accept-edit",
            "AUTO",
            "Default",
            " default",
        ] {
            assert_eq!(PermissionMode::parse_slash(invalid), None, "{invalid}");
        }
    }
}
