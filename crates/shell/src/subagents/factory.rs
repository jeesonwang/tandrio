use std::path::PathBuf;
use std::sync::Arc;

use sampler::SamplerHandle;
use tools::{FileOpLock, PermissionHandle};

use super::ChildSessionConfig;
use crate::host::finish_child_session;
use crate::session::SessionHandle;
use crate::HostError;

pub struct ChildSessionFactory {
    permission: Arc<dyn PermissionHandle>,
    file_op_lock: FileOpLock,
    sessions_dir: PathBuf,
    sampler_factory: Option<Arc<dyn Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync>>,
}

impl ChildSessionFactory {
    pub fn new(
        permission: Arc<dyn PermissionHandle>,
        file_op_lock: FileOpLock,
        sessions_dir: PathBuf,
    ) -> Self {
        Self {
            permission,
            file_op_lock,
            sessions_dir,
            sampler_factory: None,
        }
    }

    pub fn with_sampler_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync + 'static,
    {
        self.sampler_factory = Some(Arc::new(factory));
        self
    }

    pub async fn create(&self, config: ChildSessionConfig) -> Result<SessionHandle, HostError> {
        chat::ensure_private_session_dir(&self.sessions_dir)?;
        let (_id, path) = chat::create_session_file(&self.sessions_dir)?;
        self.start(config, path, false).await
    }

    pub async fn reload(
        &self,
        config: ChildSessionConfig,
        session_path: PathBuf,
    ) -> Result<SessionHandle, HostError> {
        self.start(config, session_path, true).await
    }

    async fn start(
        &self,
        config: ChildSessionConfig,
        session_path: PathBuf,
        reload: bool,
    ) -> Result<SessionHandle, HostError> {
        let sampler = match &self.sampler_factory {
            Some(factory) => factory(&config),
            None => {
                let built = crate::session::sampler_config_from_route(
                    &config.route,
                    config.auto_compact_threshold_percent,
                )
                .map_err(HostError::Resume)?;
                SamplerHandle::spawn(built)
            }
        };
        finish_child_session(
            config,
            session_path,
            sampler,
            Arc::clone(&self.permission),
            self.file_op_lock.clone(),
            reload,
        )
        .await
    }
}
