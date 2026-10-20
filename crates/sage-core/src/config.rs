use std::path::PathBuf;

use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone)]
pub enum IpcEndpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
}

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub recovery_dir: PathBuf,
    pub ipc_endpoint: IpcEndpoint,
    pub maximum_replans: u32,
    /// Additional installed assets that agent file tools must never access.
    pub protected_paths: Vec<PathBuf>,
}

impl CoreConfig {
    /// Bind a helper to the exact existing profile selected by its installer.
    /// An invalid or absent profile never redirects it to the default app.
    pub fn existing_profile(root: &std::path::Path) -> CoreResult<Self> {
        if !root.is_absolute()
            || !root.is_dir()
            || root
                .to_str()
                .is_none_or(|path| path.chars().any(char::is_control))
            || root.canonicalize()? != root
            || root.join("sage-core.sock").as_os_str().len() >= 104
        {
            return Err(CoreError::InvalidAction(
                "Specify one existing canonical Sage profile directory".into(),
            ));
        }
        let mut configuration = Self::platform_default()?;
        configuration.data_dir = root.to_path_buf();
        configuration.database_path = root.join("local-state.db");
        configuration.recovery_dir = root.join("local-recovery");
        configuration.ipc_endpoint = IpcEndpoint::UnixSocket(root.join("sage-core.sock"));
        Ok(configuration)
    }

    pub fn platform_default() -> CoreResult<Self> {
        let base = directories::BaseDirs::new().ok_or_else(|| {
            CoreError::Storage("operating-system data directory is unavailable".into())
        })?;
        #[cfg(target_os = "macos")]
        let data_dir = base.home_dir().join("Library/Application Support/Sage");
        #[cfg(not(target_os = "macos"))]
        let data_dir = base.data_local_dir().join("sage");
        let database_path = data_dir.join("local-state.db");
        let recovery_dir = data_dir.join("local-recovery");

        #[cfg(unix)]
        let ipc_endpoint = IpcEndpoint::UnixSocket(data_dir.join("sage-core.sock"));

        Ok(Self {
            data_dir,
            database_path,
            recovery_dir,
            ipc_endpoint,
            maximum_replans: 0,
            protected_paths: Vec::new(),
        })
    }

    #[cfg(test)]
    pub fn for_test(root: &std::path::Path) -> Self {
        Self {
            data_dir: root.to_path_buf(),
            database_path: root.join("sage.db"),
            recovery_dir: root.join("recovery"),
            #[cfg(unix)]
            ipc_endpoint: IpcEndpoint::UnixSocket(root.join("sage-core.sock")),
            maximum_replans: 1,
            protected_paths: Vec::new(),
        }
    }
}
