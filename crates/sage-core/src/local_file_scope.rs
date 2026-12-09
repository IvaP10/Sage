//! Carry an offline task's volume policy into its filesystem workers.
use crate::{CoreError, CoreResult};
use std::{future::Future, path::Path};

#[cfg(target_os = "macos")]
tokio::task_local! { static VOLUMES: sage_local_files::LocalVolumes; }

pub(crate) async fn scope<T>(
    offline: bool,
    work: impl Future<Output = CoreResult<T>>,
) -> CoreResult<T> {
    if !offline {
        return work.await;
    }
    #[cfg(target_os = "macos")]
    {
        VOLUMES
            .scope(sage_local_files::LocalVolumes::capture()?, work)
            .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CoreError::PolicyDenied(
            "Offline file operations require macOS.".into(),
        ))
    }
}

pub(crate) fn active() -> bool {
    #[cfg(target_os = "macos")]
    {
        VOLUMES.try_with(|_| ()).is_ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub(crate) fn check(path: &Path) -> CoreResult<()> {
    #[cfg(target_os = "macos")]
    if let Ok(result) = VOLUMES.try_with(|volumes| volumes.check(path)) {
        result.map_err(|error| CoreError::PolicyDenied(error.to_string()))?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
    Ok(())
}

pub(crate) fn blocking<T>(offline: bool, work: impl FnOnce() -> CoreResult<T>) -> CoreResult<T> {
    if !offline {
        return work();
    }
    #[cfg(target_os = "macos")]
    {
        // Refresh after an approval wait and keep the policy installed for the whole
        // blocking closure, including kernel operations settling after cancellation.
        let current = sage_local_files::LocalVolumes::capture()?;
        sage_local_files::without_hydration(|| VOLUMES.sync_scope(current, work))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CoreError::PolicyDenied(
            "Offline file operations require macOS.".into(),
        ))
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn check_handle(handle: &impl std::os::fd::AsFd) -> CoreResult<()> {
    if active() {
        sage_local_files::check_handle(handle)
            .map_err(|error| CoreError::PolicyDenied(error.to_string()))?;
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn check_handle<T>(_: &T) -> CoreResult<()> {
    Ok(())
}
